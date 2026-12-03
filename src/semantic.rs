//! Acting on elements through UI Automation patterns: pressing, selecting,
//! checking, expanding, writing text, scrolling. Nothing here moves the cursor,
//! sends keys or takes the focus.
//!
//! Every action re-identifies its element, waits briefly for it to be enabled,
//! and reads the result back where the pattern has one. Errors say whether the
//! action can have reached the application, because a caller that repeats one
//! that did submits a form twice or undoes its own toggle.

use std::sync::mpsc::{RecvTimeoutError, channel};
use std::time::{Duration, Instant};

use rmcp::schemars;
use serde::{Deserialize, Serialize};
use windows::Win32::Foundation::POINT;
use windows::Win32::UI::Accessibility::*;
use windows::core::{BSTR, Interface, Result as WinResult};

use crate::foreground::FrontGuard;
use crate::native::{Control, Kind};
use crate::state::{self, ElementNode, SupportedAction};
use crate::tool_policy::wait_for_observers;
use crate::uia::{self, ComApartment};
use crate::window::{self, ProcessIdentity};

/// Ends an error for an action that cannot have reached the application.
pub(crate) const NOT_SENT: &str = "Nothing was sent.";
/// Ends an error for one that may have.
pub(crate) const MAYBE_SENT: &str =
    "It may have taken effect: look at the window before repeating the action.";
/// Ends one for an action the application got and did not carry out.
pub(crate) const WAS_SENT: &str = "The action was sent.";

/// Whether an action reached the application.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Delivery {
    No,
    Yes,
    Unknown,
}

impl Delivery {
    /// What an error from this module says about it.
    pub fn of_error(error: &str) -> Self {
        if error.ends_with(NOT_SENT) {
            Self::No
        } else if error.ends_with(WAS_SENT) {
            Self::Yes
        } else {
            Self::Unknown
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::No => "no",
            Self::Yes => "yes",
            Self::Unknown => "unknown",
        }
    }
}

/// What to do with an element.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ElementAction {
    /// The first of press, select, toggle, expand/collapse the element offers.
    #[default]
    Auto,
    /// Press.
    Invoke,
    /// Select, replacing the current selection.
    Select,
    /// Select, keeping what is already selected.
    AddToSelection,
    /// Flip a check box or switch.
    Toggle,
    /// Make sure it is on; leaves it alone when it is.
    Check,
    /// Make sure it is off; leaves it alone when it is.
    Uncheck,
    /// Make sure it is open; leaves it alone when it is.
    Expand,
    /// Make sure it is closed; leaves it alone when it is.
    Collapse,
}

/// What an action did.
#[derive(Debug, Default)]
pub struct Performed {
    /// The pattern used, as Snapshot names it.
    pub action: &'static str,
    /// The state read back afterwards, when the pattern has one.
    pub state: Option<&'static str>,
    /// The element was in the requested state already, so nothing was sent.
    pub already: bool,
    /// Titles of windows the application opened.
    pub opened: Vec<String>,
    /// The application is waiting for an answer to a dialog.
    pub blocked: bool,
}

impl Performed {
    /// The outcome as sentences to append to a tool's message.
    pub fn describe(&self) -> String {
        let mut text = String::new();
        if let Some(state) = self.state {
            text += &if self.already {
                format!(" It was already {state}; nothing was sent.")
            } else {
                format!(" It is now {state}.")
            };
        }
        if !self.opened.is_empty() {
            text += " ";
            text += &describe_opened(&self.opened);
        } else if self.blocked {
            text += " A dialog is now waiting for an answer.";
        }
        text
    }
}

/// Names windows that opened, for a tool's message.
pub(crate) fn describe_opened(titles: &[String]) -> String {
    let titles: Vec<String> = titles.iter().map(|title| format!("{title:?}")).collect();
    format!(
        "Opened window {}; Snapshot it with window=<title>.",
        titles.join(", ")
    )
}

/// How long to wait for a control to become enabled before refusing it.
const READY_TIMEOUT: Duration = Duration::from_secs(1);
/// How long to wait for a state change to show.
const VERIFY_TIMEOUT: Duration = Duration::from_millis(600);
const POLL_INTERVAL: Duration = Duration::from_millis(15);
/// How long a pattern call may run without returning or opening a window.
const CALL_TIMEOUT: Duration = Duration::from_secs(8);
const CALL_POLL: Duration = Duration::from_millis(30);
/// How long a posted click gets to open a window. The click itself gives no
/// sign of being done.
const POSTED_CLICK_SETTLE: Duration = Duration::from_millis(50);

fn poll_until(timeout: Duration, mut reached: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if reached() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(POLL_INTERVAL);
    }
}

fn client() -> Result<IUIAutomation, String> {
    uia::ensure_com_initialized()?;
    uia::create_automation().map_err(|error| format!("UI Automation is unavailable: {error}"))
}

fn pattern<T: Interface>(element: &IUIAutomationElement, id: UIA_PATTERN_ID) -> Option<T> {
    unsafe { element.GetCurrentPatternAs::<T>(id) }.ok()
}

/// Finds the element and waits for it to be usable: its window not blocked by a
/// dialog, itself enabled, and scrolled into view.
fn ready_element(
    automation: &IUIAutomation,
    identity: &ElementNode,
) -> Result<IUIAutomationElement, String> {
    let refuse = |error: String| format!("{}. {NOT_SENT}", error.trim_end_matches('.'));
    let id = identity.element_id;
    let name = &identity.name;
    let element = uia::find_matching_element(automation, identity).map_err(refuse)?;
    let root = window::root_window(identity.owner_handle);
    if !window::is_enabled(root) {
        return Err(refuse(format!(
            "Element {id} ({name:?}) is in a window a dialog is blocking; answer the dialog first"
        )));
    }
    let enabled = || unsafe { element.CurrentIsEnabled() }.is_ok_and(|value| value.as_bool());
    if !poll_until(READY_TIMEOUT, enabled) {
        return Err(refuse(format!("Element {id} ({name:?}) is disabled")));
    }
    let offscreen = || unsafe { element.CurrentIsOffscreen() }.is_ok_and(|value| value.as_bool());
    if !offscreen() {
        return Ok(element);
    }
    let Some(scroll_item) =
        pattern::<IUIAutomationScrollItemPattern>(&element, UIA_ScrollItemPatternId)
    else {
        // Patterns work on a minimized window, whose every element is
        // offscreen; only a control that cannot be shown is refused.
        if window::is_minimized(root) {
            return Ok(element);
        }
        return Err(refuse(format!(
            "Element {id} ({name:?}) is offscreen and does not support ScrollItemPattern"
        )));
    };
    unsafe { scroll_item.ScrollIntoView() }
        .map_err(|error| refuse(format!("Element could not be scrolled into view: {error}")))?;
    // A virtualized list may rebuild the row to show it.
    if poll_until(Duration::from_millis(300), || !offscreen()) {
        return Ok(element);
    }
    uia::find_matching_element(automation, identity).map_err(refuse)
}

/// What became of a pattern call.
#[derive(Debug, Default)]
struct Sent {
    opened: Vec<String>,
    blocked: bool,
}

impl Sent {
    /// Whether the application went on to something else, so that the control
    /// acted on can no longer be expected to show a result.
    fn moved_on(&self) -> bool {
        self.blocked || !self.opened.is_empty()
    }

    fn done(self, action: &'static str, state: Option<&'static str>) -> Performed {
        Performed {
            action,
            state,
            already: false,
            opened: self.opened,
            blocked: self.blocked,
        }
    }
}

fn already(action: &'static str, state: &'static str) -> Performed {
    Performed {
        action,
        state: Some(state),
        already: true,
        ..Default::default()
    }
}

/// Notices windows an application opens because of an action on `root`.
pub(crate) struct OpenedWindows {
    root: isize,
    pid: u32,
    before: Vec<isize>,
}

impl OpenedWindows {
    pub(crate) fn since_now(root: isize) -> Self {
        let pid = window::process_id(root);
        let before = window::titled_windows_of(pid);
        Self {
            root,
            pid,
            before: before.into_iter().map(|window| window.handle).collect(),
        }
    }

    fn look(&self) -> Sent {
        Sent {
            opened: self.titles(),
            // A window that closed is not blocked.
            blocked: window::exists(self.root) && !window::is_enabled(self.root),
        }
    }

    pub(crate) fn titles(&self) -> Vec<String> {
        window::titled_windows_of(self.pid)
            .into_iter()
            .filter(|now| !self.before.contains(&now.handle))
            .map(|window| window.title)
            .collect()
    }
}

/// A COM call handed to the worker thread that makes it.
///
/// Safety: every thread here is in the process's multithreaded apartment, whose
/// interface pointers any of its threads may use.
struct WorkerCall(Box<dyn FnOnce() -> WinResult<()>>);
unsafe impl Send for WorkerCall {}

/// Makes a pattern call without being held up by what it starts.
///
/// Many providers run the click handler inside the call, so a button that opens
/// a modal dialog keeps the call open until the dialog is answered — by the
/// very caller waiting here. The call goes out on a worker thread, and this
/// returns when it does or when the application shows a new window or disables
/// the one acted on.
fn send(owner: isize, call: impl FnOnce() -> WinResult<()> + 'static) -> Result<Sent, String> {
    let watch = OpenedWindows::since_now(window::root_window(owner));
    send_watched(&watch, call)
}

/// [`send`] with the windows open before it already known.
fn send_watched(
    watch: &OpenedWindows,
    call: impl FnOnce() -> WinResult<()> + 'static,
) -> Result<Sent, String> {
    let call = WorkerCall(Box::new(call));
    let (sender, receiver) = channel();
    std::thread::spawn(move || {
        let call = call;
        let result = match ComApartment::enter() {
            Ok(_com) => (call.0)().map_err(|error| error.message()),
            Err(error) => Err(error),
        };
        let _ = sender.send(result);
    });
    let deadline = Instant::now() + CALL_TIMEOUT;
    loop {
        match receiver.recv_timeout(CALL_POLL) {
            Ok(Ok(())) => {
                return Ok(watch.look());
            }
            // A call that failed can still have reached the application.
            Ok(Err(error)) => {
                return Err(format!("The application reported: {error}. {MAYBE_SENT}"));
            }
            Err(RecvTimeoutError::Disconnected) => {
                return Err(format!("The action ended without a result. {MAYBE_SENT}"));
            }
            Err(RecvTimeoutError::Timeout) => {
                let sent = watch.look();
                if sent.moved_on() {
                    return Ok(sent);
                }
                if Instant::now() >= deadline {
                    return Err(format!(
                        "The application has not finished the action after {}s. {MAYBE_SENT}",
                        CALL_TIMEOUT.as_secs()
                    ));
                }
            }
        }
    }
}

/// Gets the element's application ready to be acted on.
fn begin(identity: &ElementNode) {
    let process = window::process_id(identity.owner_handle);
    wait_for_observers(Some(process));
    FrontGuard::watch_process(process);
}

/// Performs `action` on a Snapshot element.
pub fn perform(identity: &ElementNode, action: ElementAction) -> Result<Performed, String> {
    begin(identity);
    let automation = client().map_err(|error| format!("{error}. {NOT_SENT}"))?;
    let element = &ready_element(&automation, identity)?;
    match action {
        ElementAction::Auto => {
            match SupportedAction::highest_priority(&identity.supported_actions) {
                Some(SupportedAction::Invoke) => invoke(element, identity),
                Some(SupportedAction::SelectionItem) => {
                    select(&automation, element, identity, false)
                }
                Some(SupportedAction::Toggle) => toggle(element, identity, None),
                Some(SupportedAction::ExpandCollapse) => expand(element, identity, None),
                None => default_action(element, identity),
            }
        }
        ElementAction::Invoke => invoke(element, identity),
        ElementAction::Select => select(&automation, element, identity, false),
        ElementAction::AddToSelection => select(&automation, element, identity, true),
        ElementAction::Toggle => toggle(element, identity, None),
        // A radio button is turned on by selecting it.
        ElementAction::Check
            if pattern::<IUIAutomationTogglePattern>(element, UIA_TogglePatternId).is_none() =>
        {
            select(&automation, element, identity, false)
        }
        ElementAction::Check => toggle(element, identity, Some(true)),
        ElementAction::Uncheck => toggle(element, identity, Some(false)),
        ElementAction::Expand => expand(element, identity, Some(true)),
        ElementAction::Collapse => expand(element, identity, Some(false)),
    }
}

fn unsupported(identity: &ElementNode, what: &str) -> String {
    let offers: Vec<&str> = identity
        .supported_actions
        .iter()
        .map(|action| action.name())
        .collect();
    format!(
        "Element {} ({:?}) does not support {what}. Its actions: {}. {NOT_SENT}",
        identity.element_id,
        identity.name,
        if offers.is_empty() {
            "none".to_string()
        } else {
            offers.join(", ")
        }
    )
}

/// Presses a Win32 `Button` control by posting its click message.
///
/// `Invoke` on one runs the click handler while the application is still
/// answering that call. If the handler opens a dialog, UI Automation can reach
/// nothing in the process until the dialog is answered, which then only a
/// person can do. A posted click is handled like any other.
///
/// `None` when the element is something else. Check boxes and radio buttons
/// are `Button` controls too.
fn click_native_button(
    element: &IUIAutomationElement,
    owner: isize,
) -> Option<Result<Sent, String>> {
    let button = Control::of(element).filter(|control| control.kind == Kind::Button)?;
    Some(click_and_watch(button, owner))
}

fn click_and_watch(button: Control, owner: isize) -> Result<Sent, String> {
    let watch = OpenedWindows::since_now(window::root_window(owner));
    button.click()?;
    let mut sent = Sent::default();
    poll_until(POSTED_CLICK_SETTLE, || {
        sent = watch.look();
        sent.moved_on()
    });
    Ok(sent)
}

fn invoke(element: &IUIAutomationElement, identity: &ElementNode) -> Result<Performed, String> {
    if let Some(sent) = click_native_button(element, identity.owner_handle) {
        return Ok(sent?.done("invoke", None));
    }
    let invoke = pattern::<IUIAutomationInvokePattern>(element, UIA_InvokePatternId)
        .ok_or_else(|| unsupported(identity, "invoke"))?;
    let sent = send(identity.owner_handle, move || unsafe { invoke.Invoke() })?;
    Ok(sent.done("invoke", None))
}

/// Presses a control that exposes no pattern of its own but names a default
/// action through the older accessibility interface, as custom toolbars do.
fn default_action(
    element: &IUIAutomationElement,
    identity: &ElementNode,
) -> Result<Performed, String> {
    // The default action of a field only puts the caret in it.
    let is_field = matches!(identity.control_type.as_str(), "edit" | "document");
    let legacy =
        pattern::<IUIAutomationLegacyIAccessiblePattern>(element, UIA_LegacyIAccessiblePatternId)
            .filter(|legacy| {
                !is_field
                    && unsafe { legacy.CurrentDefaultAction() }.is_ok_and(|name| !name.is_empty())
            })
            .ok_or_else(|| {
                format!(
                    "Element {} has no supported semantic UIA action. {NOT_SENT}",
                    identity.element_id
                )
            })?;
    let sent = send(identity.owner_handle, move || unsafe {
        legacy.DoDefaultAction()
    })?;
    Ok(sent.done("press", None))
}

fn select(
    automation: &IUIAutomation,
    element: &IUIAutomationElement,
    identity: &ElementNode,
    add: bool,
) -> Result<Performed, String> {
    let item = pattern::<IUIAutomationSelectionItemPattern>(element, UIA_SelectionItemPatternId)
        .ok_or_else(|| unsupported(identity, "select"))?;
    let selected = || unsafe { item.CurrentIsSelected() }.map(|selected| selected.as_bool());
    let is_radio = identity.control_type == "radiobutton";
    if (add || is_radio) && selected() == Ok(true) {
        return Ok(already("select", "selected"));
    }
    // UI Automation changes the selection of a Win32 list box, combo box or tab
    // control without the application hearing of it.
    let container = Control::around_item(automation, element);
    if let Some(combo) = container.filter(|control| control.offers_item_text())
        && let Some(changed) = combo.select_combo_item(&identity.name)?
    {
        return Ok(if changed {
            Sent::default().done("select", Some("selected"))
        } else {
            already("select", "selected")
        });
    }
    let tab_before = container.and_then(Control::current_tab);
    // Selecting a Win32 radio button through UI Automation does nothing.
    let clicked = is_radio
        .then(|| click_native_button(element, identity.owner_handle))
        .flatten();
    let sent = match clicked {
        Some(sent) => sent?,
        None => {
            let call = item.clone();
            send(identity.owner_handle, move || unsafe {
                if add {
                    call.AddToSelection()
                } else {
                    call.Select()
                }
            })?
        }
    };
    if let Some(list) = container.filter(|control| control.kind == Kind::ListBox) {
        list.notify_list_selection()?;
    }
    if let Some((tabs, before)) = container.zip(tab_before) {
        tabs.switch_tab(before)?;
    }
    if sent.moved_on() {
        return Ok(sent.done("select", None));
    }
    // A tab or menu can replace its own items, so an item that cannot be read
    // any more says nothing either way.
    let mut now = Ok(false);
    poll_until(VERIFY_TIMEOUT, || {
        now = selected();
        now != Ok(false)
    });
    match now {
        Ok(true) => Ok(sent.done("select", Some("selected"))),
        Ok(false) => Err(format!(
            "Element {} ({:?}) is still not selected: the control did not accept it. {WAS_SENT}",
            identity.element_id, identity.name
        )),
        Err(_) => Ok(sent.done("select", None)),
    }
}

pub(crate) fn toggle_state_name(state: ToggleState) -> &'static str {
    match state {
        s if s == ToggleState_On => "checked",
        s if s == ToggleState_Off => "unchecked",
        _ => "partly checked",
    }
}

/// Toggles once, or with `want` until the box is on or off.
fn toggle(
    element: &IUIAutomationElement,
    identity: &ElementNode,
    want: Option<bool>,
) -> Result<Performed, String> {
    let toggle = pattern::<IUIAutomationTogglePattern>(element, UIA_TogglePatternId)
        .ok_or_else(|| unsupported(identity, "toggle"))?;
    let read = || unsafe { toggle.CurrentToggleState() };
    let target = want.map(|on| if on { ToggleState_On } else { ToggleState_Off });
    let mut state = read()
        .map_err(|error| format!("The toggle state could not be read: {error}. {NOT_SENT}"))?;
    if target == Some(state) {
        return Ok(already("toggle", toggle_state_name(state)));
    }
    // A box with a third state can need two steps.
    let steps = if want.is_some() { 2 } else { 1 };
    let mut sent = Sent::default();
    for step in 0..steps {
        sent = match click_native_button(element, identity.owner_handle) {
            Some(sent) if step == 0 => sent?,
            Some(sent) => sent.map_err(|error| error.replace(NOT_SENT, MAYBE_SENT))?,
            None => {
                let call = toggle.clone();
                send(identity.owner_handle, move || unsafe { call.Toggle() })?
            }
        };
        if sent.moved_on() {
            return Ok(sent.done("toggle", None));
        }
        let before = state;
        let changed = poll_until(VERIFY_TIMEOUT, || {
            state = read().unwrap_or(state);
            state != before
        });
        if !changed || target.is_none_or(|target| state == target) {
            break;
        }
    }
    if target.is_some_and(|target| state != target) {
        return Err(format!(
            "Element {} ({:?}) was toggled but is {}. {WAS_SENT}",
            identity.element_id,
            identity.name,
            toggle_state_name(state)
        ));
    }
    Ok(sent.done("toggle", Some(toggle_state_name(state))))
}

pub(crate) fn expand_state_name(state: ExpandCollapseState) -> Option<&'static str> {
    match state {
        s if s == ExpandCollapseState_Expanded => Some("expanded"),
        s if s == ExpandCollapseState_Collapsed => Some("collapsed"),
        s if s == ExpandCollapseState_PartiallyExpanded => Some("partly expanded"),
        _ => None,
    }
}

/// How often an ignored expand or collapse is repeated, and how long each gets.
/// Repeating is safe: it is only done while the state shows nothing happened.
const DISCLOSURE_TRIES: usize = 3;
const DISCLOSURE_PATIENCE: Duration = Duration::from_millis(300);
/// How long a list has to stay open to count as open.
const LIST_STAYS: Duration = Duration::from_millis(80);

/// How often a list is opened to pick from it, how long its items get to show,
/// and the choice to take effect.
const PICK_TRIES: usize = 12;
const LIST_PATIENCE: Duration = Duration::from_millis(150);
const PICK_PATIENCE: Duration = Duration::from_millis(250);

/// Expands or collapses until the control says it is. Returns what the last
/// call did, whether the state was reached, and the state.
fn drive_disclosure(
    pattern: &IUIAutomationExpandCollapsePattern,
    owner: isize,
    open: bool,
) -> Result<(Sent, bool, ExpandCollapseState), String> {
    let target = if open {
        ExpandCollapseState_Expanded
    } else {
        ExpandCollapseState_Collapsed
    };
    let read = || unsafe { pattern.CurrentExpandCollapseState() };
    let before = read().unwrap_or(ExpandCollapseState_LeafNode);
    let mut now = before;
    let mut sent = Sent::default();
    for _ in 0..DISCLOSURE_TRIES {
        let call = pattern.clone();
        sent = send(owner, move || unsafe {
            if open { call.Expand() } else { call.Collapse() }
        })?;
        let reached = poll_until(DISCLOSURE_PATIENCE, || {
            now = read().unwrap_or(now);
            now == target
        });
        if reached || sent.moved_on() || now != before {
            return Ok((sent, reached, now));
        }
    }
    Ok((sent, false, now))
}

/// Expands or collapses; without `want`, whichever the control is not.
fn expand(
    element: &IUIAutomationElement,
    identity: &ElementNode,
    want: Option<bool>,
) -> Result<Performed, String> {
    const ACTION: &str = "expand_collapse";
    let combo = Control::of(element).filter(|control| control.kind == Kind::ComboBox);
    if let Some(combo) = combo {
        let name = |open| if open { "expanded" } else { "collapsed" };
        let now = combo.is_dropped_down()?;
        let open = want.unwrap_or(!now);
        if open == now {
            return Ok(already(ACTION, name(open)));
        }
        combo.drop_down(open)?;
        return Ok(Sent::default().done(ACTION, Some(name(combo.is_dropped_down()?))));
    }
    let expand =
        pattern::<IUIAutomationExpandCollapsePattern>(element, UIA_ExpandCollapsePatternId)
            .ok_or_else(|| unsupported(identity, ACTION))?;
    let read = || unsafe { expand.CurrentExpandCollapseState() };
    let state = read()
        .map_err(|error| format!("The expanded state could not be read: {error}. {NOT_SENT}"))?;
    if state == ExpandCollapseState_LeafNode {
        return Err(format!(
            "Element {} ({:?}) has nothing inside to show. {NOT_SENT}",
            identity.element_id, identity.name
        ));
    }
    let open = want.unwrap_or(state != ExpandCollapseState_Expanded);
    let target = if open {
        ExpandCollapseState_Expanded
    } else {
        ExpandCollapseState_Collapsed
    };
    if state == target {
        return Ok(already(ACTION, if open { "expanded" } else { "collapsed" }));
    }
    let (sent, reached, now) = drive_disclosure(&expand, identity.owner_handle, open)?;
    let stays = || !poll_until(LIST_STAYS, || read() != Ok(ExpandCollapseState_Expanded));
    if open && identity.control_type == "combobox" && !sent.moved_on() && !(reached && stays()) {
        return Err(format!(
            "The list of element {} ({:?}) did not stay open, as in a browser in the \
             background. Choose an item by its text with Type instead. {WAS_SENT}",
            identity.element_id, identity.name
        ));
    }
    if !reached && want.is_some() && !sent.moved_on() {
        return Err(format!(
            "Element {} ({:?}) is still {}. {MAYBE_SENT}",
            identity.element_id,
            identity.name,
            expand_state_name(now).unwrap_or("in its earlier state")
        ));
    }
    Ok(sent.done(ACTION, expand_state_name(now)))
}

/// How [`set_value`] combines new text with what a field holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ValueEdit {
    Replace,
    Append,
    Prepend,
}

/// What a field holds after [`set_value`].
#[derive(Debug, PartialEq, Eq)]
pub enum WrittenValue {
    /// The text that was asked for.
    Confirmed(String),
    /// Something else: the field rejected or reformatted the text.
    Different(String),
    /// A password field, whose value is never read.
    Hidden,
}

/// Writes text into a Snapshot element without focusing it or sending keys, and
/// reads the result back.
///
/// Appending and prepending to anything but a native edit control read the
/// current value and write the whole result, so they replace the field's
/// content in one step (and its undo history).
pub fn set_value(
    identity: &ElementNode,
    text: &str,
    edit: ValueEdit,
) -> Result<WrittenValue, String> {
    begin(identity);
    let automation = client()?;
    let element = ready_element(&automation, identity)?;
    let native = Control::of(&element);
    if let Some(combo) = native.filter(|control| control.offers_item_text())
        && (edit == ValueEdit::Replace || combo.is_fixed_list())
    {
        if combo.select_combo_item(text)?.is_some() {
            return Ok(WrittenValue::Confirmed(text.to_string()));
        }
        if combo.is_fixed_list() {
            return Err(format!(
                "Combo box {} ({:?}) has no item {text:?}. {NOT_SENT}",
                identity.element_id, identity.name
            ));
        }
    }
    if identity.control_type == "combobox"
        && edit == ValueEdit::Replace
        && let Some(picked) = pick_from_combo_box(&automation, &element, identity, text)?
    {
        return Ok(picked);
    }
    let value =
        pattern::<IUIAutomationValuePattern>(&element, UIA_ValuePatternId).ok_or_else(|| {
            format!(
                "Element {} ({:?}) has no ValuePattern, so its text cannot be set without \
                 keyboard input. {NOT_SENT}",
                identity.element_id, identity.name
            )
        })?;
    if unsafe { value.CurrentIsReadOnly() }.map_or(true, |read_only| read_only.as_bool()) {
        return Err(format!(
            "Element {} ({:?}) is read-only. {NOT_SENT}",
            identity.element_id, identity.name
        ));
    }
    // An unreadable flag counts as a password: that costs one confirmation,
    // where the opposite prints a secret.
    let secret = unsafe { element.CurrentIsPassword() }.map_or(true, |secret| secret.as_bool());
    let read = || unsafe { value.CurrentValue() }.map(|value| value.to_string());
    let native = native.filter(|control| control.kind == Kind::Edit);
    let wanted = if edit == ValueEdit::Replace {
        Some(text.to_string())
    } else if secret {
        None
    } else {
        let before = read().map_err(|error| {
            format!("The field's current text could not be read: {error}. {NOT_SENT}")
        })?;
        Some(if edit == ValueEdit::Append {
            format!("{before}{text}")
        } else {
            format!("{text}{before}")
        })
    };
    match (native, &wanted) {
        (Some(field), _) => field.edit_text(text, edit)?,
        (None, Some(wanted)) => unsafe { value.SetValue(&BSTR::from(wanted.as_str())) }
            .map_err(|error| format!("SetValue failed: {}. {MAYBE_SENT}", error.message()))?,
        (None, None) => {
            return Err(format!(
                "A password field can only be replaced; pass clear=true. {NOT_SENT}"
            ));
        }
    }
    let Some(wanted) = wanted.filter(|_| !secret) else {
        return Ok(WrittenValue::Hidden);
    };
    let mut now = String::new();
    let confirmed = poll_until(VERIFY_TIMEOUT, || {
        read().is_ok_and(|read| {
            now = read;
            same_text(&now, &wanted)
        })
    });
    Ok(if confirmed {
        WrittenValue::Confirmed(now)
    } else {
        WrittenValue::Different(now)
    })
}

/// Picks the item named `text` from a combo box without a text field of its
/// own: a web page's `select` takes a value and ignores it. `None` when the
/// combo box is to be written into instead.
fn pick_from_combo_box(
    automation: &IUIAutomation,
    element: &IUIAutomationElement,
    identity: &ElementNode,
    text: &str,
) -> Result<Option<WrittenValue>, String> {
    let Some(list) =
        pattern::<IUIAutomationExpandCollapsePattern>(element, UIA_ExpandCollapsePatternId)
    else {
        return Ok(None);
    };
    if !uia::find_by_type(automation, element, UIA_EditControlTypeId).is_empty() {
        return Ok(None);
    }
    let value = || {
        pattern::<IUIAutomationValuePattern>(element, UIA_ValuePatternId)
            .and_then(|value| unsafe { value.CurrentValue() }.ok())
            .map(|value| value.to_string().trim().to_string())
    };
    let wanted = text.trim().to_lowercase();
    if let Some(now) = value().filter(|now| !now.is_empty() && now.to_lowercase() == wanted) {
        return Ok(Some(WrittenValue::Confirmed(now)));
    }
    let is_open =
        || unsafe { list.CurrentExpandCollapseState() } == Ok(ExpandCollapseState_Expanded);
    let close = || {
        if is_open() {
            let call = list.clone();
            let _ = send(identity.owner_handle, move || unsafe { call.Collapse() });
            // An action that comes while it is closing is lost.
            poll_until(VERIFY_TIMEOUT, || !is_open());
        }
    };
    let items = ListItems::of(automation, element)
        .map_err(|error| format!("The list could not be read: {error}. {NOT_SENT}"))?;
    let mut unchanged = None;
    for _ in 0..PICK_TRIES {
        // Made ready before the list opens, so that nothing is left to do
        // between seeing the item and selecting it.
        let watch = OpenedWindows::since_now(window::root_window(identity.owner_handle));
        if !is_open() {
            let call = list.clone();
            send(identity.owner_handle, move || unsafe { call.Expand() })?;
        }
        let deadline = Instant::now() + LIST_PATIENCE;
        let offered = loop {
            let offered = items.read();
            if !offered.is_empty() || Instant::now() >= deadline {
                break offered;
            }
            std::thread::sleep(Duration::from_millis(1));
        };
        if offered.is_empty() {
            if is_open() {
                // Opened without items, it may still take a value.
                close();
                return Ok(None);
            }
            continue;
        }
        let matches: Vec<_> = offered
            .iter()
            .filter(|(name, _)| name.to_lowercase() == wanted)
            .collect();
        let [(chosen, choice)] = matches.as_slice() else {
            let found = if matches.is_empty() {
                "no"
            } else {
                "more than one"
            };
            close();
            let names: Vec<String> = offered
                .iter()
                .take(20)
                .map(|(name, _)| format!("{name:?}"))
                .collect();
            return Err(format!(
                "Combo box {} ({:?}) has {found} item {text:?}. It offers {}. The choice was \
                 not changed.",
                identity.element_id,
                identity.name,
                names.join(", ")
            ));
        };
        let Some(call) = choice.clone() else {
            close();
            return Ok(None);
        };
        let sent = send_watched(&watch, move || unsafe { call.Select() });
        let mut now = None;
        let confirmed = poll_until(PICK_PATIENCE, || {
            now = value();
            now.as_ref().is_none_or(|now| now == chosen)
        });
        close();
        if confirmed {
            // Without a value to read, the call's own answer has to do.
            if now.is_none() {
                sent?;
            }
            return Ok(Some(WrittenValue::Confirmed(chosen.clone())));
        }
        unchanged = now;
    }
    if let Some(now) = unchanged {
        return Ok(Some(WrittenValue::Different(now)));
    }
    // One that can open and did not is a web page's `select`, which ignores
    // values.
    if unsafe { list.CurrentExpandCollapseState() } != Ok(ExpandCollapseState_Collapsed) {
        return Ok(None);
    }
    Err(format!(
        "Combo box {} ({:?}) did not open its list. The choice was not changed; try again.",
        identity.element_id, identity.name
    ))
}

/// Reads a combo box's items in one call.
///
/// A browser in the background closes the list of a web page's `select` some
/// ten milliseconds after opening it, so the item has to be found and selected
/// within that time.
struct ListItems<'a> {
    element: &'a IUIAutomationElement,
    condition: IUIAutomationCondition,
    cache: IUIAutomationCacheRequest,
}

impl<'a> ListItems<'a> {
    fn of(automation: &IUIAutomation, element: &'a IUIAutomationElement) -> WinResult<Self> {
        unsafe {
            let cache = automation.CreateCacheRequest()?;
            cache.AddProperty(UIA_NamePropertyId)?;
            cache.AddPattern(UIA_SelectionItemPatternId)?;
            Ok(Self {
                element,
                condition: uia::control_type_condition(automation, UIA_ListItemControlTypeId)?,
                cache,
            })
        }
    }

    /// The items' names and how to select them; empty while the list is closed.
    fn read(&self) -> Vec<(String, Option<IUIAutomationSelectionItemPattern>)> {
        let read = || -> WinResult<Vec<_>> {
            unsafe {
                let found = self.element.FindAllBuildCache(
                    TreeScope_Descendants,
                    &self.condition,
                    &self.cache,
                )?;
                (0..found.Length()?)
                    .map(|index| {
                        let item = found.GetElement(index)?;
                        let name = item.CachedName()?.to_string().trim().to_string();
                        let choice = item.GetCachedPatternAs(UIA_SelectionItemPatternId).ok();
                        Ok((name, choice))
                    })
                    .collect()
            }
        };
        read().unwrap_or_default()
    }
}

/// Whether two texts differ at most in how they write line ends. Edit controls
/// store `\r\n`, RichEdit `\r`, and RichEdit adds one at the very end.
fn same_text(now: &str, wanted: &str) -> bool {
    let normal = |text: &str| text.replace("\r\n", "\n").replace('\r', "\n");
    let (now, wanted) = (normal(now), normal(wanted));
    now == wanted || now.strip_suffix('\n') == Some(wanted.as_str())
}

/// What [`scroll`] did.
#[derive(Debug)]
pub struct Scrolled {
    /// Position afterwards, 0 to 100, when the container reports one.
    pub percent: Option<f64>,
    pub moved: bool,
}

/// Scrolls the nearest scrollable element at or above a Snapshot element
/// through `ScrollPattern`, without moving the cursor or sending wheel input.
/// Each step is one `SmallIncrement`/`SmallDecrement`; scrolling stops at the
/// end of the range.
pub fn scroll(
    identity: &ElementNode,
    horizontal: bool,
    forward: bool,
    steps: u32,
) -> Result<Scrolled, String> {
    begin(identity);
    let automation = client()?;
    let mut element = uia::find_matching_element(&automation, identity)
        .map_err(|error| format!("{error}. {NOT_SENT}"))?;
    let scroller = unsafe {
        let walker = automation
            .ControlViewWalker()
            .map_err(|error| error.to_string())?;
        loop {
            if let Some(scroller) =
                pattern::<IUIAutomationScrollPattern>(&element, UIA_ScrollPatternId)
            {
                let scrollable = if horizontal {
                    scroller.CurrentHorizontallyScrollable()
                } else {
                    scroller.CurrentVerticallyScrollable()
                };
                if scrollable.is_ok_and(|value| value.as_bool()) {
                    break scroller;
                }
            }
            element = walker.GetParentElement(&element).map_err(|_| {
                format!(
                    "Neither element {} ({:?}) nor any container around it can scroll {}",
                    identity.element_id,
                    identity.name,
                    if horizontal {
                        "horizontally"
                    } else {
                        "vertically"
                    }
                )
            })?;
        }
    };
    let position = || {
        unsafe {
            if horizontal {
                scroller.CurrentHorizontalScrollPercent()
            } else {
                scroller.CurrentVerticalScrollPercent()
            }
        }
        .ok()
        .filter(|percent| percent.is_finite() && *percent >= 0.0)
    };
    let amount = if forward {
        ScrollAmount_SmallIncrement
    } else {
        ScrollAmount_SmallDecrement
    };
    let (horizontal_amount, vertical_amount) = if horizontal {
        (amount, ScrollAmount_NoAmount)
    } else {
        (ScrollAmount_NoAmount, amount)
    };
    let end = Some(if forward { 100.0 } else { 0.0 });
    let start = position();
    for step in 0..steps {
        if position() == end {
            break;
        }
        match unsafe { scroller.Scroll(horizontal_amount, vertical_amount) } {
            Ok(()) => {}
            Err(error) if step == 0 => return Err(format!("Scroll failed: {error}")),
            // Providers refuse a step past the end.
            Err(_) => break,
        }
    }
    // Smooth scrolling still reports the old position at first.
    let moved = steps > 0 && start != end && poll_until(VERIFY_TIMEOUT, || position() != start);
    Ok(Scrolled {
        percent: position(),
        moved,
    })
}

/// What [`node_at_point`] looks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PointTarget {
    /// Something to press, select, toggle or expand.
    Action,
    /// A field to write into.
    Text,
    /// Whatever is there.
    Any,
}

/// How many ancestors of the element at a point are considered: enough for the
/// text and icons inside a button or a list row.
const POINT_ANCESTORS: usize = 6;

/// The element meant by screen point `(x, y)`, so coordinates read off a
/// Snapshot work without the mouse.
///
/// A background window is captured while others cover it, so what is on screen
/// at the point need not be what the caller saw there — it can be the user's
/// own window. Only a window the last Snapshot captured is acted on: directly
/// when it is the one at the point, otherwise through the element recorded
/// there.
pub fn node_at_point(x: i32, y: i32, target: PointTarget) -> Result<ElementNode, String> {
    let captured = state::current_state()
        .ok_or_else(|| format!("Coordinates need a Snapshot to refer to. {NOT_SENT}"))?;
    let root = window::root_window_at(x, y);
    let visible = root.filter(|root| {
        captured
            .nodes()
            .any(|node| window::root_window(node.owner_handle) == *root)
    });
    let Some(root) = visible else {
        return recorded_node_at(&captured, x, y, target);
    };
    // Some providers answer a point with the container around the control. The
    // Snapshot's element there is as good, if it has not moved.
    live_node_at(x, y, root, target).or_else(|error| {
        recorded_node_at(&captured, x, y, target)
            .ok()
            .filter(|node| window::root_window(node.owner_handle) == root && is_at(node, x, y))
            .ok_or(error)
    })
}

/// Whether a recorded element still covers the point.
fn is_at(node: &ElementNode, x: i32, y: i32) -> bool {
    client()
        .and_then(|automation| uia::find_matching_element(&automation, node))
        .and_then(|element| {
            unsafe { element.CurrentBoundingRectangle() }.map_err(|error| error.to_string())
        })
        .is_ok_and(|rect| {
            (rect.left..rect.right).contains(&x) && (rect.top..rect.bottom).contains(&y)
        })
}

/// A document is one too, but in a browser it is also around everything else.
fn is_field(node: &ElementNode) -> bool {
    node.control_type == "edit"
}

fn field_not_pressable(node: &ElementNode, x: i32, y: i32) -> String {
    format!(
        "({x},{y}) is the text field {:?}; write into it with Type. {NOT_SENT}",
        node.name
    )
}

/// The smallest element the Snapshot recorded at the point, when only one
/// window has any there.
fn recorded_node_at(
    captured: &state::DesktopState,
    x: i32,
    y: i32,
    target: PointTarget,
) -> Result<ElementNode, String> {
    let area = |node: &ElementNode| {
        let (left, top, right, bottom) = node.bounding_box;
        (right - left) as i64 * (bottom - top) as i64
    };
    let mut hits: Vec<&ElementNode> = captured
        .nodes()
        .filter(|node| {
            let (left, top, right, bottom) = node.bounding_box;
            (left..right).contains(&x) && (top..bottom).contains(&y)
        })
        .collect();
    hits.sort_by_key(|node| area(node));
    let Some(first) = hits.first() else {
        return Err(format!(
            "The last Snapshot recorded no control at ({x},{y}). Use a label from it. {NOT_SENT}"
        ));
    };
    if hits
        .iter()
        .any(|node| node.owner_handle != first.owner_handle)
    {
        return Err(format!(
            "Several captured windows have a control at ({x},{y}) and neither is in front. Use \
             a label. {NOT_SENT}"
        ));
    }
    let found = match target {
        PointTarget::Any => Some(first),
        PointTarget::Text => hits
            .iter()
            .find(|node| is_field(node) || node.control_type == "document"),
        PointTarget::Action if is_field(first) => return Err(field_not_pressable(first, x, y)),
        PointTarget::Action => hits.iter().find(|node| !node.supported_actions.is_empty()),
    };
    found
        .map(|node| (*node).clone())
        .ok_or_else(|| nothing_at(x, y, target))
}

fn nothing_at(x: i32, y: i32, target: PointTarget) -> String {
    format!(
        "The control at ({x},{y}) offers no {} through UI Automation. {NOT_SENT}",
        if target == PointTarget::Text {
            "writable text"
        } else {
            "action"
        }
    )
}

fn live_node_at(x: i32, y: i32, root: isize, target: PointTarget) -> Result<ElementNode, String> {
    if !window::is_responding(root, Duration::from_secs(2)) {
        return Err(format!(
            "The window at ({x},{y}) is not responding. {NOT_SENT}"
        ));
    }
    let automation = client()?;
    unsafe {
        let mut element = automation
            .ElementFromPoint(POINT { x, y })
            .map_err(|error| format!("Nothing could be read at ({x},{y}): {error}. {NOT_SENT}"))?;
        let walker = automation
            .ControlViewWalker()
            .map_err(|error| error.to_string())?;
        for _ in 0..POINT_ANCESTORS {
            let node = describe(&element, root, (x, y));
            if node.control_type == "window" && target != PointTarget::Any {
                break;
            }
            let found = match target {
                PointTarget::Any => true,
                PointTarget::Action if is_field(&node) => {
                    return Err(field_not_pressable(&node, x, y));
                }
                PointTarget::Action => !node.supported_actions.is_empty(),
                PointTarget::Text => {
                    pattern::<IUIAutomationValuePattern>(&element, UIA_ValuePatternId).is_some_and(
                        |value| {
                            value
                                .CurrentIsReadOnly()
                                .is_ok_and(|read_only| !read_only.as_bool())
                        },
                    )
                }
            };
            if found && !node.runtime_id.is_empty() {
                return Ok(node);
            }
            let Ok(parent) = walker.GetParentElement(&element) else {
                break;
            };
            element = parent;
        }
    }
    Err(nothing_at(x, y, target))
}

/// Reads a live element into the form Snapshot records. It is not marked
/// unique: it is acted on right away, through its runtime id.
unsafe fn describe(
    element: &IUIAutomationElement,
    owner: isize,
    center: (i32, i32),
) -> ElementNode {
    unsafe {
        let supported_actions = [
            (UIA_InvokePatternId, SupportedAction::Invoke),
            (UIA_SelectionItemPatternId, SupportedAction::SelectionItem),
            (UIA_TogglePatternId, SupportedAction::Toggle),
            (UIA_ExpandCollapsePatternId, SupportedAction::ExpandCollapse),
        ]
        .into_iter()
        .filter(|(id, _)| element.GetCurrentPattern(*id).is_ok())
        .map(|(_, action)| action)
        .collect();
        ElementNode {
            owner_handle: owner,
            runtime_id: element
                .GetRuntimeId()
                .and_then(|array| uia::runtime_id_from_safe_array(array))
                .unwrap_or_default(),
            automation_id: element
                .CurrentAutomationId()
                .unwrap_or_default()
                .to_string(),
            supported_actions,
            name: element.CurrentName().unwrap_or_default().to_string(),
            control_type: uia::control_type_name(
                element.CurrentControlType().unwrap_or_default().0,
            ),
            center,
            owner_process: Some(ProcessIdentity::of_window(owner)),
            ..Default::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn line_ends_do_not_make_a_written_value_different() {
        assert!(same_text("a\r\nb", "a\nb"));
        assert!(same_text("abc\r", "abc"));
        assert!(!same_text("abc", "abcd"));
        assert!(!same_text("", "a"));
    }

    #[test]
    fn an_outcome_names_the_state_and_the_window_that_opened() {
        let opened = Sent {
            opened: vec!["Save As".to_string()],
            blocked: true,
        };
        assert!(
            opened
                .done("invoke", None)
                .describe()
                .contains("Opened window \"Save As\"")
        );
        assert_eq!(
            already("toggle", "checked").describe(),
            " It was already checked; nothing was sent."
        );
    }

    fn recorded(owner: isize, kind: &str, bounds: (i32, i32, i32, i32)) -> ElementNode {
        ElementNode {
            owner_handle: owner,
            control_type: kind.to_string(),
            bounding_box: bounds,
            supported_actions: vec![SupportedAction::Invoke],
            ..Default::default()
        }
    }

    #[test]
    fn a_covered_point_means_the_smallest_recorded_control_there() {
        let mut captured = state::DesktopState {
            interactive_nodes: vec![
                recorded(1, "listitem", (0, 0, 200, 50)),
                recorded(1, "button", (150, 10, 180, 40)),
                recorded(1, "edit", (0, 60, 200, 90)),
            ],
            ..Default::default()
        };
        let at = |captured: &state::DesktopState, x, y, target| {
            recorded_node_at(captured, x, y, target).map(|node| node.control_type)
        };
        assert_eq!(
            at(&captured, 160, 20, PointTarget::Action).unwrap(),
            "button"
        );
        assert_eq!(
            at(&captured, 20, 20, PointTarget::Action).unwrap(),
            "listitem"
        );
        assert!(
            at(&captured, 20, 70, PointTarget::Action)
                .unwrap_err()
                .contains("Type")
        );
        assert_eq!(at(&captured, 20, 70, PointTarget::Text).unwrap(), "edit");
        assert!(at(&captured, 500, 500, PointTarget::Any).is_err());

        captured
            .interactive_nodes
            .push(recorded(2, "button", (0, 0, 300, 300)));
        assert!(
            at(&captured, 160, 20, PointTarget::Action)
                .unwrap_err()
                .contains("Several captured windows")
        );
    }
}

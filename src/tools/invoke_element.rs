use std::time::{Duration, Instant};

use rmcp::schemars;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::params::{BoolOrString, ListOrString, opt_bool};
use crate::semantic::{self, Delivery, ElementAction, NOT_SENT, OpenedWindows};
use crate::state::{self, ElementNode, SupportedAction};
use crate::tool_policy::Observation;
use crate::tools::click::{self, ClickButton, ClickParams};
use crate::tools::snapshot;
use crate::tools::support;
use crate::tools::wait_for;
use crate::window;

#[derive(Debug, Default, Deserialize, schemars::JsonSchema)]
pub struct InvokeElementParams {
    /// Generation-scoped element id from the most recent Snapshot.
    pub element_id: Option<u64>,
    /// Several element ids from the most recent Snapshot, invoked in order
    /// (after `element_id`, when both are given) — e.g. the buttons 8, ×, 9, =.
    pub element_ids: Option<ListOrString<u64>>,
    /// What to do with the elements. Defaults to `auto`: the first of press,
    /// select, toggle and expand/collapse they offer. `check`, `uncheck`,
    /// `expand` and `collapse` leave an element alone that is already so, which
    /// makes them safe to repeat.
    pub action: Option<ElementAction>,
    /// Click the last validated center when no semantic UIA action exists.
    /// Needs headed=true.
    pub fallback_to_click: Option<BoolOrString>,
    /// Report the text the element's window shows afterwards that it did not
    /// show at the last Snapshot. Defaults to true.
    pub report_text: Option<BoolOrString>,
    /// After acting, wait until the application shows this text (substring,
    /// case-insensitive).
    pub wait_for: Option<String>,
    /// After acting, wait until the application no longer shows this text, such
    /// as "Loading".
    pub wait_for_gone: Option<String>,
    /// Longest to wait for `wait_for` and `wait_for_gone`, in seconds (up to
    /// 120). Defaults to 10.
    pub wait_timeout: Option<f64>,
}

/// Checks the saved center still sits inside the element's own saved bounds.
///
/// This is the part specific to the fallback: the element's geometry has to be
/// self-consistent before its center is worth clicking. Whether the *window*
/// can receive that click — minimized, moved, occluded — is
/// [`support::validate_element_point`]'s job, which the caller runs next.
fn validate_fallback(
    element: &ElementNode,
    owner_bounds: (i32, i32, i32, i32),
) -> Result<(), String> {
    let (left, top, right, bottom) = element.bounding_box;
    let (x, y) = element.center;
    if x < left || x >= right || y < top || y >= bottom {
        return Err("Element center is outside its saved bounds".to_string());
    }
    let (owner_x, owner_y, owner_width, owner_height) = owner_bounds;
    if x < owner_x || x >= owner_x + owner_width || y < owner_y || y >= owner_y + owner_height {
        return Err("Element center is outside the current owner window".to_string());
    }
    Ok(())
}

/// The answer to an InvokeElement call: a text, and the same as data, so that
/// nobody has to tell from the wording whether repeating an action is safe.
#[derive(Debug)]
pub struct Outcome {
    pub ok: bool,
    pub message: String,
    pub data: serde_json::Value,
}

impl Outcome {
    /// Nothing was done.
    fn refused(message: String) -> Self {
        Self {
            ok: false,
            data: json!({"outcome": "refused", "message": message, "elements": []}),
            message,
        }
    }
}

/// What became of one requested element.
#[derive(Debug, Serialize)]
struct Step {
    element_id: u64,
    sent: Delivery,
    /// Whether the result was seen, rather than assumed from sending.
    confirmed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    action: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    state: Option<&'static str>,
}

impl Step {
    fn not_sent(element: &ElementNode) -> Self {
        Self {
            element_id: element.element_id,
            sent: Delivery::No,
            confirmed: false,
            action: None,
            state: None,
        }
    }
}

/// A text to wait for, or with `gone` to wait for the end of.
#[derive(Debug, Serialize)]
struct Wait {
    text: String,
    gone: bool,
    met: bool,
}

/// Invokes every requested element in order, then reports what text changed
/// in their windows.
///
/// Taking several ids and reporting the result saves the caller a round trip
/// per button and another for the Snapshot that would only confirm it: a
/// calculator's "8 × 9 =" is one call that answers with "72".
pub fn invoke_element(params: InvokeElementParams) -> Result<String, String> {
    let outcome = match act(params) {
        Ok(acted) => acted.observe(),
        Err(refused) => refused,
    };
    if outcome.ok {
        Ok(outcome.message)
    } else {
        Err(outcome.message)
    }
}

/// Actions that were carried out, and what is needed to see their effect.
pub struct Acted {
    messages: Vec<String>,
    steps: Vec<Step>,
    /// Why not every element was acted on.
    stopped: Option<String>,
    /// The windows acted on, the last one last.
    owners: Vec<(isize, u32)>,
    watches: Vec<OpenedWindows>,
    before: Option<state::DesktopState>,
    titles_before: Vec<String>,
    waits: Vec<Wait>,
    wait_timeout: Duration,
    report_text: bool,
    _observation: Observation,
}

/// Carries the actions out. The caller holds the input lock for this, and need
/// not for [`Acted::observe`].
pub fn act(params: InvokeElementParams) -> Result<Acted, Outcome> {
    carry_out(params).map_err(Outcome::refused)
}

fn carry_out(params: InvokeElementParams) -> Result<Acted, String> {
    let mut ids: Vec<u64> = params.element_id.into_iter().collect();
    if let Some(more) = params.element_ids {
        ids.extend(more.into_list()?);
    }
    if ids.is_empty() {
        return Err("Provide element_id or element_ids".to_string());
    }
    let fallback_to_click = opt_bool(&params.fallback_to_click, false)?;
    let report_text = opt_bool(&params.report_text, true)?;
    let action = params.action.unwrap_or_default();
    let waits = [(params.wait_for, false), (params.wait_for_gone, true)]
        .into_iter()
        .filter_map(|(text, gone)| {
            text.filter(|text| !text.is_empty()).map(|text| Wait {
                text,
                gone,
                met: false,
            })
        })
        .collect();
    let wait_timeout = wait_for::validate_timeout(params.wait_timeout)?;
    // Read before acting: the last Snapshot's text is what "changed" is
    // measured against.
    let before = state::current_state();

    // Resolved up front, so a stale id stops the whole batch before it starts.
    let elements = ids
        .iter()
        .map(|id| state::resolve_element(*id))
        .collect::<Result<Vec<_>, _>>()?;
    let mut messages = Vec::with_capacity(elements.len());
    let mut steps: Vec<Step> = Vec::with_capacity(elements.len());
    let mut owners: Vec<(isize, u32)> = Vec::new();
    let mut watches: Vec<OpenedWindows> = Vec::new();
    let mut titles_before = Vec::new();
    let mut stopped = None;
    for element in &elements {
        if stopped.is_some() {
            steps.push(Step::not_sent(element));
            continue;
        }
        let owner = window::root_window(element.owner_handle);
        match owners.iter().position(|(known, _)| *known == owner) {
            Some(index) => {
                let last = owners.remove(index);
                owners.push(last);
            }
            None => {
                let process = window::process_id(owner);
                owners.push((owner, process));
                let windows = window::titled_windows_of(process);
                titles_before.extend(windows.into_iter().map(|window| window.title));
                watches.push(OpenedWindows::since_now(owner));
            }
        }
        match invoke_one(element, action, fallback_to_click) {
            Ok((message, step)) => {
                messages.push(message);
                steps.push(step);
            }
            Err(error) => {
                steps.push(Step {
                    sent: Delivery::of_error(&error),
                    ..Step::not_sent(element)
                });
                stopped = Some(if messages.is_empty() {
                    error
                } else {
                    format!("Stopped at element {}: {error}", element.element_id)
                });
            }
        }
    }
    let mut processes: Vec<u32> = owners.iter().map(|(_, pid)| *pid).collect();
    processes.dedup();
    Ok(Acted {
        messages,
        steps,
        stopped,
        owners,
        watches,
        before,
        titles_before,
        waits,
        wait_timeout,
        report_text,
        _observation: Observation::begin(processes),
    })
}

impl Acted {
    /// Waits for what was asked for and reports what the windows show.
    pub fn observe(mut self) -> Outcome {
        if let Some(error) = self.stopped.take() {
            self.messages.push(error);
            return self.failed("stopped");
        }
        let deadline = Instant::now() + self.wait_timeout;
        let (owner, pid) = self.owners.last().copied().unwrap_or_default();
        // What the last wait read, when that is all there is to read.
        let mut read = None;
        for index in 0..self.waits.len() {
            let Wait { text, gone, .. } = &self.waits[index];
            let (text, gone) = (text.clone(), *gone);
            match wait_for::application_text(owner, pid, &text, gone, deadline) {
                Ok(met) => {
                    read = met.read;
                    self.waits[index].met = true;
                    // Text that was there before, or never was, shows nothing.
                    if self.showed_before(owner, &text) == gone {
                        if let Some(last) = self.steps.last_mut() {
                            last.confirmed = true;
                        }
                        self.messages.push(met.message);
                    } else {
                        self.messages.push(format!(
                            "{} The last Snapshot {} it already, so this does not prove the \
                             action worked.",
                            met.message,
                            if gone { "did not show" } else { "showed" }
                        ));
                    }
                }
                Err(error) => {
                    self.messages.push(format!(
                        "{error} The action above was carried out; do not repeat it, look at the \
                         window with Snapshot."
                    ));
                    return self.failed("wait_timed_out");
                }
            }
        }

        if self.report_text {
            let settled = !self.waits.is_empty() || self.steps.iter().all(|step| step.confirmed);
            let patience = if settled {
                VERIFIED_TEXT_TIMEOUT
            } else {
                TEXT_CHANGE_TIMEOUT
            };
            for (window, _) in &self.owners {
                let read = read.take_if(|_| *window == owner);
                let report = text_change_report(*window, self.before.as_ref(), patience, read);
                self.messages.push(report);
            }
        }
        // Many applications open a window after the action returned.
        let opened = self.opened();
        let unnamed: Vec<String> = opened
            .iter()
            .filter(|title| {
                let named = format!("{title:?}");
                !self.messages.iter().any(|message| message.contains(&named))
            })
            .cloned()
            .collect();
        if !unnamed.is_empty() {
            self.messages.push(semantic::describe_opened(&unnamed));
        }
        self.finish("completed", &opened)
    }

    fn opened(&self) -> Vec<String> {
        let mut opened: Vec<String> = self
            .watches
            .iter()
            .flat_map(OpenedWindows::titles)
            .collect();
        opened.sort();
        opened.dedup();
        opened
    }

    /// Whether a wait for `text` would have found it before the action.
    fn showed_before(&self, owner: isize, text: &str) -> bool {
        let text = text.to_lowercase();
        let has = |shown: &String| shown.to_lowercase().contains(&text);
        self.titles_before.iter().any(has)
            || self.before.as_ref().is_some_and(|state| {
                let nodes = state.nodes().chain(&state.informative_nodes);
                window_text(nodes, &state.value_text, owner).iter().any(has)
            })
    }

    /// Many clients pass on only the text of an error, so it says as well which
    /// elements were acted on.
    fn failed(mut self, outcome: &str) -> Outcome {
        let steps: Vec<String> = self
            .steps
            .iter()
            .map(|step| {
                format!(
                    "{} sent={} confirmed={}",
                    step.element_id,
                    step.sent.name(),
                    step.confirmed
                )
            })
            .collect();
        self.messages
            .push(format!("Elements: {}", steps.join("; ")));
        let opened = self.opened();
        self.finish(outcome, &opened)
    }

    fn finish(self, outcome: &str, opened: &[String]) -> Outcome {
        let message = self.messages.join("\n");
        Outcome {
            ok: outcome == "completed",
            data: json!({
                "outcome": outcome,
                "message": message,
                "elements": self.steps,
                "waits": self.waits,
                "opened_windows": opened,
            }),
            message,
        }
    }
}

fn state_nodes(state: &state::DesktopState) -> impl Iterator<Item = &ElementNode> {
    state
        .informative_nodes
        .iter()
        .chain(&state.scrollable_nodes)
}

/// The readable text the top-level window `owner` shows — element names, then
/// field values — in document order, without repeats. Entries are matched by
/// their window's current root, since the window a Snapshot recorded may have
/// been reparented since.
fn window_text<'a>(
    nodes: impl Iterator<Item = &'a ElementNode>,
    values: &[(isize, String)],
    owner: isize,
) -> Vec<String> {
    let names = nodes
        .filter(|node| window::root_window(node.owner_handle) == owner)
        .map(|node| node.name.as_str());
    let values = values
        .iter()
        .filter(|(handle, _)| window::root_window(*handle) == owner)
        .map(|(_, value)| value.as_str());
    let mut text: Vec<String> = Vec::new();
    for name in names.chain(values) {
        let name = name.trim();
        // Icon fonts label buttons with private-use code points, which read
        // as nothing to the caller.
        let is_glyph = name.chars().all(|c| ('\u{E000}'..='\u{F8FF}').contains(&c));
        if !name.is_empty() && !is_glyph && !text.iter().any(|seen| seen == name) {
            text.push(name.to_string());
        }
    }
    text
}

/// How long to keep re-reading a window for its text to change after the
/// action. Providers update asynchronously, so the first read can come too
/// early; most settle within a frame or two.
const TEXT_CHANGE_TIMEOUT: Duration = Duration::from_millis(400);
/// The same when the action's own result is already known, so there may well be
/// no text to wait for.
const VERIFIED_TEXT_TIMEOUT: Duration = Duration::from_millis(80);
const TEXT_CHANGE_INTERVAL: Duration = Duration::from_millis(60);
/// Most changed lines to report; a window that redrew wholesale needs a
/// Snapshot, not a list.
const MAX_REPORTED_TEXT: usize = 15;

/// Whether a control that could be used at the last Snapshot is now listed for
/// its text, because it was disabled. Its name is nothing new.
fn was_usable(before: &state::DesktopState, node: &ElementNode) -> bool {
    node.control_type != "text"
        && before
            .interactive_nodes
            .iter()
            .any(|known| known.control_type == node.control_type && known.name == node.name)
}

/// Describes the text `owner` shows now that it did not show `before`. `read` is a
/// capture of it from after the action, which saves the first one here.
fn text_change_report(
    owner: isize,
    before: Option<&state::DesktopState>,
    patience: Duration,
    mut read: Option<snapshot::SnapshotResult>,
) -> String {
    let deadline = Instant::now() + patience;
    let seen = before
        .map(|state| window_text(state_nodes(state), &state.value_text, owner))
        .unwrap_or_default();
    let blocked = || !window::is_enabled(owner);
    const BLOCKED: &str = "The window is waiting for a dialog to be answered.";
    let new_text = loop {
        if !window::exists(owner) {
            return "The window closed.".to_string();
        }
        if blocked() {
            return BLOCKED.to_string();
        }
        let capture = read
            .take()
            .map_or_else(|| snapshot::capture_window_for_polling(owner), Ok);
        let result = match capture {
            Ok(result) => result,
            Err(error) => {
                return format!("Window text: could not be read after the action: {error}");
            }
        };
        // The dialog can have opened during the capture.
        if window::exists(owner) && blocked() {
            return BLOCKED.to_string();
        }
        let now = window_text(
            result
                .informative_nodes
                .iter()
                .chain(&result.scrollable_nodes)
                .filter(|node| !before.is_some_and(|before| was_usable(before, node))),
            &result.value_text,
            owner,
        );
        let new_text: Vec<String> = now
            .into_iter()
            .filter(|text| !seen.contains(text))
            .collect();
        if !new_text.is_empty() || Instant::now() >= deadline {
            break new_text;
        }
        std::thread::sleep(
            TEXT_CHANGE_INTERVAL.min(deadline.saturating_duration_since(Instant::now())),
        );
    };
    if new_text.is_empty() {
        return "Window text: no change since the last Snapshot.".to_string();
    }
    let shown: Vec<String> = new_text
        .iter()
        .take(MAX_REPORTED_TEXT)
        .map(|text| format!("{:?}", text.chars().take(120).collect::<String>()))
        .collect();
    let more = new_text.len().saturating_sub(MAX_REPORTED_TEXT);
    let mut report = format!("Window text now showing: {}", shown.join(", "));
    if more > 0 {
        report += &format!(" (and {more} more; call Snapshot for the rest)");
    }
    report
}

/// Acts on one element.
fn invoke_one(
    element: &ElementNode,
    action: ElementAction,
    fallback_to_click: bool,
) -> Result<(String, Step), String> {
    let has_action = SupportedAction::highest_priority(&element.supported_actions).is_some();
    if has_action || action != ElementAction::Auto || !fallback_to_click {
        let performed = semantic::perform(element, action)?;
        return Ok((
            format!(
                "{} element {} ({:?}).{}",
                performed.action,
                element.element_id,
                element.name,
                performed.describe()
            ),
            Step {
                element_id: element.element_id,
                sent: if performed.already {
                    Delivery::No
                } else {
                    Delivery::Yes
                },
                // A window or dialog that opened is an answer, too.
                confirmed: performed.state.is_some()
                    || performed.blocked
                    || !performed.opened.is_empty(),
                action: Some(performed.action),
                state: performed.state,
            },
        ));
    }
    let refuse = |error: String| format!("{}. {NOT_SENT}", error.trim_end_matches('.'));
    let owner_bounds = window::get_window_rect(element.owner_handle)
        .ok_or_else(|| refuse("Element owner window is closed".to_string()))?;
    validate_fallback(element, owner_bounds).map_err(refuse)?;
    // Run the same window-state and occlusion checks a `label` click gets.
    // Passing `loc` below bypasses them, so they have to happen here.
    let (x, y) = support::validate_element_point(element).map_err(refuse)?;
    crate::background::ensure_input_allowed("The click fallback").map_err(refuse)?;
    click::click(ClickParams {
        loc: Some(ListOrString::List(vec![x, y])),
        label: None,
        button: Some(ClickButton::Left),
        clicks: Some(1),
        modifier: None,
    })?;
    Ok((
        format!("Clicked element {} fallback.", element.element_id),
        Step {
            sent: Delivery::Yes,
            action: Some("click"),
            ..Step::not_sent(element)
        },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{ElementNode, SupportedAction};

    fn element(bounds: (i32, i32, i32, i32), center: (i32, i32)) -> ElementNode {
        ElementNode {
            element_id: 1,
            parent_id: None,
            owner_handle: 10,
            runtime_id: vec![42, 7],
            automation_id: "settings".to_string(),
            supported_actions: Vec::new(),
            name: "Settings".to_string(),
            control_type: "menuitem".to_string(),
            center,
            bounding_box: bounds,
            has_focus: false,
            ..Default::default()
        }
    }

    #[test]
    fn semantic_action_uses_documented_priority() {
        assert_eq!(
            SupportedAction::highest_priority(&[
                SupportedAction::ExpandCollapse,
                SupportedAction::SelectionItem,
                SupportedAction::Invoke,
            ]),
            Some(SupportedAction::Invoke)
        );
    }

    #[test]
    fn window_text_keeps_one_windows_readable_names_once() {
        let mut result = element((0, 0, 10, 10), (5, 5));
        result.name = "72".to_string();
        let repeated = result.clone();
        let mut glyph = result.clone();
        glyph.name = "\u{e0e3}".to_string();
        let mut other_window = result.clone();
        other_window.owner_handle = 11;
        other_window.name = "elsewhere".to_string();
        let nodes = [result, repeated, glyph, other_window];
        let values = [(10, "typed".to_string()), (11, "not ours".to_string())];
        assert_eq!(
            window_text(nodes.iter(), &values, 10),
            vec!["72".to_string(), "typed".to_string()]
        );
    }

    #[test]
    fn fallback_requires_center_inside_element_and_owner() {
        let node = element((10, 10, 30, 30), (20, 20));
        assert!(validate_fallback(&node, (0, 0, 100, 100)).is_ok());
        assert_eq!(
            validate_fallback(&node, (21, 21, 100, 100)).unwrap_err(),
            "Element center is outside the current owner window"
        );
    }
}

//! `Type` tool: types text at coordinates or a UI element label.
//!
//! Named `typing` (not `type`) because `type` is a Rust keyword.

use std::time::Duration;

use rmcp::schemars;
use serde::Deserialize;

use windows::Win32::UI::Input::KeyboardAndMouse::{
    VK_BACK, VK_CONTROL, VK_END, VK_HOME, VK_RETURN,
};

use crate::input_sim::{self, MouseButton};
use crate::params::{BoolOrString, ListOrString, opt_bool};
use crate::semantic::{self, PointTarget, WrittenValue};
use crate::tools::support::{describe_node, resolve_node_required, resolve_point_required};
use crate::window;

/// Strings at least this long, with no control characters, are typed via a
/// clipboard paste instead of per-character `SendInput` calls — bypasses the
/// keyboard event queue, which can drop keystrokes under load for long text.
///
/// Measured in UTF-8 bytes rather than characters. Counting characters made
/// the threshold miss non-Latin text: 19 Japanese characters fell under it and
/// went out one `SendInput` at a time at `TYPE_INTERVAL` each, ~760ms for a
/// string a paste delivers at once. Bytes put CJK text (3 bytes per character)
/// on the paste path at around 7 characters, which is where the per-character
/// route stops being the cheaper option.
const LONG_TEXT_PASTE_THRESHOLD: usize = 20;

/// Whether `text` should go out as a clipboard paste rather than character by
/// character.
///
/// Newlines and tabs are sent as Enter/Tab key taps so form navigation still
/// works, which a paste cannot reproduce — those keep the per-character route.
/// Braces do not: `{` and `}` need escaping in `SendKeys`-style APIs, but this
/// code uses `KEYEVENTF_UNICODE` and `Ctrl+V`, where they are ordinary
/// characters. Excluding them only pushed JSON and code onto the slow path.
fn should_paste(text: &str) -> bool {
    text.len() >= LONG_TEXT_PASTE_THRESHOLD && !text.contains(['\n', '\t', '\r'])
}

const KEY_WAIT: Duration = Duration::from_millis(50);
/// Gap between characters on the per-character route. `KEYEVENTF_UNICODE`
/// events queue in order and nothing is lost by sending them close together;
/// the old 40ms cost ~450ms on an 11-character string.
const TYPE_INTERVAL: Duration = Duration::from_millis(5);
const PASTE_SETTLE_WAIT: Duration = Duration::from_millis(50);

#[derive(Debug, Deserialize, schemars::JsonSchema, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum CaretPosition {
    Start,
    Idle,
    End,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct TypeParams {
    /// The text to type.
    pub text: String,
    /// Target coordinates `[x, y]`. Provide either `loc` or `label`.
    pub loc: Option<ListOrString<i32>>,
    /// UI element id from the most recent Snapshot. Provide either
    /// `loc` or `label`.
    pub label: Option<i64>,
    /// Clear existing text (Ctrl+A, Backspace) before typing. Defaults to
    /// false.
    pub clear: Option<BoolOrString>,
    /// Where to place the caret before typing: `start`, `idle` (default), or
    /// `end`.
    pub caret_position: Option<CaretPosition>,
    /// Press Enter after typing. Defaults to false.
    pub press_enter: Option<BoolOrString>,
}

/// Types `text` at the resolved location and returns the confirmation
/// message.
pub fn type_text(params: TypeParams) -> Result<String, String> {
    if crate::background::reason().is_some() {
        return type_in_background(params);
    }
    // Tell the human the desktop is being driven; concurrent manual input
    // steals focus and breaks the capture path.
    let _overlay = crate::overlay::InputOverlay::show();
    let (x, y) = resolve_point_required(params.loc, params.label)?;
    let clear = opt_bool(&params.clear, false)?;
    let press_enter = opt_bool(&params.press_enter, false)?;
    let caret_position = params.caret_position.unwrap_or(CaretPosition::Idle);

    let warning = type_at_report(x, y, &params.text, caret_position, clear, press_enter)?;
    let warning = warning
        .map(|warning| format!("\n{warning}"))
        .unwrap_or_default();
    Ok(format!("Typed {} at ({x},{y}).{warning}", params.text))
}

/// Background-mode `Type`: sets the field's value through UI Automation
/// instead of clicking and sending keys.
fn type_in_background(params: TypeParams) -> Result<String, String> {
    if opt_bool(&params.press_enter, false)? {
        crate::background::ensure_input_allowed("press_enter").map_err(|error| {
            format!("{error} To submit, press the form's button. Nothing was sent.")
        })?;
    }
    let clear = opt_bool(&params.clear, false)?;
    let edit = background_edit(clear, params.caret_position.unwrap_or(CaretPosition::Idle));
    let node = resolve_node_required(params.loc, params.label, PointTarget::Text)?;
    let value = set_value_report(&node, &params.text, edit)?;
    Ok(format!(
        "Typed into {} (background mode). {value}",
        describe_node(&node)
    ))
}

/// How background mode applies `clear` and `caret_position`: there is no caret
/// to place, so `idle` appends like `end`.
pub(crate) fn background_edit(clear: bool, caret: CaretPosition) -> crate::semantic::ValueEdit {
    use crate::semantic::ValueEdit;
    match (clear, caret) {
        (true, _) => ValueEdit::Replace,
        (false, CaretPosition::Start) => ValueEdit::Prepend,
        (false, _) => ValueEdit::Append,
    }
}

/// Sets the value and describes what the field holds afterwards.
pub(crate) fn set_value_report(
    node: &crate::state::ElementNode,
    text: &str,
    edit: crate::semantic::ValueEdit,
) -> Result<String, String> {
    let shown = |value: &str| -> String { value.chars().take(120).collect() };
    Ok(match semantic::set_value(node, text, edit)? {
        WrittenValue::Confirmed(value) => format!("Field now holds {:?}.", shown(&value)),
        WrittenValue::Different(value) => format!(
            "Input warning: the field reports {:?}, which is not the text that was set.",
            shown(&value)
        ),
        WrittenValue::Hidden => {
            "It is a password field, so the result was not read back.".to_string()
        }
    })
}

/// Core typing sequence shared by the `Type` tool and `MultiEdit`: focus via
/// click, position the caret, optionally clear, then send `text`.
pub fn type_at(
    x: i32,
    y: i32,
    text: &str,
    caret_position: CaretPosition,
    clear: bool,
    press_enter: bool,
) -> Result<(), String> {
    type_at_report(x, y, text, caret_position, clear, press_enter).map(|_| ())
}

pub(crate) fn type_at_report(
    x: i32,
    y: i32,
    text: &str,
    caret_position: CaretPosition,
    clear: bool,
    press_enter: bool,
) -> Result<Option<&'static str>, String> {
    click_to_focus(x, y)?;

    match caret_position {
        CaretPosition::Start => input_sim::key_tap(VK_HOME.0, KEY_WAIT)?,
        CaretPosition::End => input_sim::key_tap(VK_END.0, KEY_WAIT)?,
        CaretPosition::Idle => {}
    }

    if clear {
        clear_focused_text()?;
    }

    let outcome = if should_paste(text) {
        paste_text(text)?
    } else {
        PasteOutcome::NotLanded
    };
    let warning = match outcome {
        PasteOutcome::Landed => None,
        PasteOutcome::NotLanded => {
            input_sim::type_text_char_by_char(text, TYPE_INTERVAL, KEY_WAIT)?;
            None
        }
        PasteOutcome::Partial => {
            return Err(
                "Paste was only partially confirmed; text was not resent to avoid duplication."
                    .to_string(),
            );
        }
        PasteOutcome::Unverified => {
            Some("Input warning: paste delivery could not be verified; text was not resent.")
        }
    };

    if press_enter {
        input_sim::key_tap(VK_RETURN.0, KEY_WAIT)?;
    }
    Ok(warning)
}

/// How long the clicked window may take to become the active one.
const ACTIVATION_TIMEOUT: Duration = Duration::from_secs(1);

/// Clicks the field and makes sure the keys will reach the window that was
/// clicked.
///
/// A floating button of another program can lie over the field. It takes the
/// click without becoming active, and the text would go to whatever was active
/// before.
fn click_to_focus(x: i32, y: i32) -> Result<(), String> {
    let clicked = window::root_window_at(x, y);
    let before = window::foreground_handle();
    input_sim::click_once(x, y, MouseButton::Left, input_sim::input_settle_delay())?;
    let Some(clicked) = clicked else {
        return Ok(());
    };
    let deadline = std::time::Instant::now() + ACTIVATION_TIMEOUT;
    // Another window becoming active is an answer to the click: the taskbar's
    // search box opens the search window.
    while window::foreground_handle() == before && !window::has_keyboard(clicked) {
        if std::time::Instant::now() >= deadline {
            return Err(format!(
                "The window at ({x},{y}) took the click but not the keyboard, so no text was \
                 typed. Another program's window may cover the field; call Snapshot and use the \
                 field's id."
            ));
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    Ok(())
}

/// Empties the focused control before new text is typed into it.
///
/// Prefers the UIA `ValuePattern`, which asks the provider to set an empty
/// value. The keyboard route below only works when the control implements
/// select-all itself: a bare Win32 `EDIT` does not, so Ctrl+A selects nothing
/// and the Backspace removes one character, splicing the new text onto the
/// remains of the old. The chord stays as the fallback for controls that
/// expose no writable `ValuePattern`.
fn clear_focused_text() -> Result<(), String> {
    if crate::uia::clear_focused_element_value()? {
        return Ok(());
    }
    input_sim::chord(&[VK_CONTROL.0, b'A' as u16], KEY_WAIT)?;
    input_sim::key_tap(VK_BACK.0, KEY_WAIT)?;
    Ok(())
}

/// How long to keep checking for the pasted text to appear before giving up
/// and letting the caller type it instead.
const PASTE_CONFIRM_TIMEOUT: Duration = Duration::from_millis(400);
const PASTE_CONFIRM_INTERVAL: Duration = Duration::from_millis(25);

#[derive(Debug, PartialEq, Eq)]
enum PasteOutcome {
    Landed,
    NotLanded,
    Partial,
    Unverified,
}

fn paste_text(text: &str) -> Result<PasteOutcome, String> {
    let before = crate::uia::focused_element_value();
    let Some(clipboard) = input_sim::PasteClipboard::prepare(text)? else {
        return Ok(PasteOutcome::NotLanded);
    };
    std::thread::sleep(PASTE_SETTLE_WAIT);
    let paste_result = input_sim::chord(&[VK_CONTROL.0, b'V' as u16], KEY_WAIT);
    let outcome = if paste_result.is_ok() {
        wait_for_pasted_text(
            text,
            before.as_deref(),
            PASTE_CONFIRM_TIMEOUT,
            crate::uia::focused_element_value,
        )
    } else {
        PasteOutcome::Unverified
    };
    let restored = clipboard.finish();
    paste_result?;
    restored?;
    Ok(outcome)
}

fn wait_for_pasted_text(
    text: &str,
    before: Option<&str>,
    timeout: Duration,
    mut read_value: impl FnMut() -> Option<String>,
) -> PasteOutcome {
    let deadline = std::time::Instant::now() + timeout;
    let previous_count = before.map_or(0, |value| value.matches(text).count());
    let mut changed = false;
    loop {
        let Some(value) = read_value() else {
            return PasteOutcome::Unverified;
        };
        if value.matches(text).count() > previous_count {
            return PasteOutcome::Landed;
        }
        changed |= Some(value.as_str()) != before;
        if std::time::Instant::now() >= deadline {
            return if changed {
                PasteOutcome::Partial
            } else if previous_count > 0 || before.is_none() {
                PasteOutcome::Unverified
            } else {
                PasteOutcome::NotLanded
            };
        }
        std::thread::sleep(
            PASTE_CONFIRM_INTERVAL
                .min(deadline.saturating_duration_since(std::time::Instant::now())),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paste_confirmation_does_not_trust_existing_or_partial_text() {
        let poll = |before, value: Option<&str>| {
            wait_for_pasted_text("hello", before, Duration::ZERO, || {
                value.map(str::to_string)
            })
        };
        assert_eq!(poll(Some("hello"), Some("hello")), PasteOutcome::Unverified);
        assert_eq!(
            poll(Some("hello"), Some("hellohello")),
            PasteOutcome::Landed
        );
        assert_eq!(poll(Some(""), Some("he")), PasteOutcome::Partial);
        assert_eq!(poll(Some(""), Some("")), PasteOutcome::NotLanded);
        assert_eq!(poll(Some(""), None), PasteOutcome::Unverified);
    }

    #[test]
    fn japanese_text_reaches_the_paste_path() {
        // 7 characters, 21 bytes. Counting characters kept strings like this
        // on the per-character route, where each character costs TYPE_INTERVAL.
        let text = "こんにちは世界";
        assert_eq!(text.chars().count(), 7);
        assert!(should_paste(text));
    }

    #[test]
    fn braces_do_not_force_the_slow_path() {
        // Brace escaping is a SendKeys constraint; this code pastes via
        // Ctrl+V and types via KEYEVENTF_UNICODE, where braces are ordinary.
        assert!(should_paste(r#"{"key": "value", "n": 1}"#));
    }

    #[test]
    fn newlines_and_tabs_keep_the_per_character_route() {
        // These go out as Enter/Tab key taps so form navigation still works,
        // which a clipboard paste cannot reproduce.
        assert!(!should_paste("a line that is plenty long\nand another"));
        assert!(!should_paste("a value that is plenty long\tnext field"));
    }

    #[test]
    fn background_edit_follows_clear_then_caret() {
        use crate::semantic::ValueEdit;
        assert_eq!(
            background_edit(true, CaretPosition::Start),
            ValueEdit::Replace
        );
        assert_eq!(
            background_edit(false, CaretPosition::Start),
            ValueEdit::Prepend
        );
        assert_eq!(
            background_edit(false, CaretPosition::Idle),
            ValueEdit::Append
        );
        assert_eq!(
            background_edit(false, CaretPosition::End),
            ValueEdit::Append
        );
    }

    #[test]
    fn short_text_is_typed_directly() {
        assert!(!should_paste("ok"));
        assert!(!should_paste("short"));
    }
}

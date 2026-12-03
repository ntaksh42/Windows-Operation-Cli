//! `Type`'s caret placement, Enter, and the inputs at the edges of what it
//! accepts.
//!
//! The existing tests cover what arrives for ordinary text. These cover where
//! it arrives — appending against inserting at the start — and the inputs a
//! caller will eventually send that nothing had exercised: an empty string,
//! text long enough to matter, and one that is only whitespace.

#![cfg(target_os = "windows")]

mod harness;

use std::time::Duration;

use harness::{TestApp, desktop_lock, layout};

use windows_operation_cli::params::BoolOrString;
use windows_operation_cli::tools::snapshot::{SnapshotParams, snapshot};
use windows_operation_cli::tools::typing::{CaretPosition, TypeParams, type_at, type_text};
use windows_operation_cli::{state, window};

const SETTLE: Duration = Duration::from_secs(8);

fn app(title: &str) -> Option<TestApp> {
    let app = TestApp::launch(title)?;
    app.wait_until_on_top(Duration::from_secs(3))?;
    Some(app)
}

/// Types `text` into the edit field, optionally clearing first.
fn type_into(app: &TestApp, text: &str, caret: CaretPosition, clear: bool) {
    let (x, y) = app.center_of(layout::EDIT);
    type_at(x, y, text, caret, clear, false).expect("typing failed");
}

/// `caret_position: end` appends; `start` inserts before what is there.
#[test]
#[ignore = "requires an interactive Windows desktop session; run with --ignored"]
fn the_caret_position_decides_where_text_lands() {
    let _desktop = desktop_lock();
    let Some(app) = app("Caret Placement") else {
        return;
    };

    type_into(&app, "middle", CaretPosition::Idle, true);
    assert!(app.wait_until(SETTLE, || app.edit_text() == "middle"));

    type_into(&app, "END", CaretPosition::End, false);
    assert!(
        app.wait_until(SETTLE, || app.edit_text() == "middleEND"),
        "end-caret typing produced {:?}",
        app.edit_text()
    );

    type_into(&app, "START", CaretPosition::Start, false);
    assert!(
        app.wait_until(SETTLE, || app.edit_text() == "STARTmiddleEND"),
        "start-caret typing produced {:?}",
        app.edit_text()
    );
}

/// `press_enter` has to submit after the text, not instead of it.
#[test]
#[ignore = "requires an interactive Windows desktop session; run with --ignored"]
fn press_enter_follows_the_text() {
    let _desktop = desktop_lock();
    let Some(app) = app("Type Enter") else {
        return;
    };
    let (x, y) = app.center_of(layout::EDIT);

    // A single-line EDIT swallows the Enter rather than adding a newline, so
    // what this checks is that the text still arrived intact around it.
    type_at(x, y, "submitted text", CaretPosition::Idle, true, true).expect("typing failed");
    assert!(
        app.wait_until(SETTLE, || app.edit_text() == "submitted text"),
        "the field holds {:?}",
        app.edit_text()
    );
}

/// An empty string is a no-op, not an error and not a clear.
#[test]
#[ignore = "requires an interactive Windows desktop session; run with --ignored"]
fn typing_nothing_leaves_the_field_alone() {
    let _desktop = desktop_lock();
    let Some(app) = app("Type Empty") else {
        return;
    };

    type_into(&app, "existing", CaretPosition::Idle, true);
    assert!(app.wait_until(SETTLE, || app.edit_text() == "existing"));

    // Without `clear`, an empty string has nothing to do.
    type_into(&app, "", CaretPosition::End, false);
    std::thread::sleep(Duration::from_millis(400));
    assert_eq!(
        app.edit_text(),
        "existing",
        "typing an empty string changed the field"
    );
}

/// `clear` with an empty string is how a caller empties a field.
#[test]
#[ignore = "requires an interactive Windows desktop session; run with --ignored"]
fn clearing_with_no_text_empties_the_field() {
    let _desktop = desktop_lock();
    let Some(app) = app("Type Clear") else {
        return;
    };

    type_into(&app, "to be removed", CaretPosition::Idle, true);
    assert!(app.wait_until(SETTLE, || app.edit_text() == "to be removed"));

    type_into(&app, "", CaretPosition::Idle, true);
    assert!(
        app.wait_until(SETTLE, || app.edit_text().is_empty()),
        "the field still holds {:?}",
        app.edit_text()
    );
}

/// Text long enough to take the clipboard path has to arrive whole.
///
/// This used to assert on twenty characters, because a longer paste against
/// the harness was cut short and that was read as a limit of the control.
/// It was not: the field was created without `ES_AUTOHSCROLL`, so it took
/// only what fit its visible width. With the style set it holds the whole
/// string, and the test can measure what it was written to measure.
#[test]
#[ignore = "requires an interactive Windows desktop session; run with --ignored"]
fn text_over_the_paste_threshold_arrives_whole() {
    let _desktop = desktop_lock();
    let Some(app) = app("Type Long") else {
        return;
    };

    // Far enough over the threshold that a truncation would be unmistakable.
    let text = "START-".to_string() + &"0123456789".repeat(60) + "-END";
    let text = text.as_str();
    assert_eq!(text.len(), 610);
    assert!(text.len() >= 20, "the text must take the clipboard path");

    type_into(&app, text, CaretPosition::Idle, true);
    assert!(
        app.wait_until(SETTLE, || app.edit_text() == text),
        "the field holds {:?}",
        app.edit_text()
    );
}

/// Whitespace is text: a caller indenting or padding a field means it.
#[test]
#[ignore = "requires an interactive Windows desktop session; run with --ignored"]
fn whitespace_is_typed_as_given() {
    let _desktop = desktop_lock();
    let Some(app) = app("Type Whitespace") else {
        return;
    };

    let text = "  spaced  out  ";
    type_into(&app, text, CaretPosition::Idle, true);
    assert!(
        app.wait_until(SETTLE, || app.edit_text() == text),
        "the field holds {:?}, not the spacing it was given",
        app.edit_text()
    );
}

/// Characters that mean something to other input APIs must not be treated
/// specially here.
#[test]
#[ignore = "requires an interactive Windows desktop session; run with --ignored"]
fn characters_special_to_sendkeys_are_literal() {
    let _desktop = desktop_lock();
    let Some(app) = app("Type Special") else {
        return;
    };

    // `SendKeys` reads these as syntax; `KEYEVENTF_UNICODE` and `Ctrl+V` do
    // not, and neither should this tool.
    let text = "{braces} +^%~ (parens) [brackets]";
    type_into(&app, text, CaretPosition::Idle, true);
    assert!(
        app.wait_until(SETTLE, || app.edit_text() == text),
        "the field holds {:?}",
        app.edit_text()
    );
}

/// Another process's window over the middle of the edit field, closed on drop.
struct FloatingButton(std::process::Child);

impl FloatingButton {
    const SIZE: i32 = 34;

    fn over(app: &TestApp) -> Self {
        use std::io::BufRead;
        use std::process::{Command, Stdio};

        let (x, y) = app.center_of(layout::EDIT);
        let mut child = Command::new("powershell")
            .args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-File"])
            .arg(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/tests/fixtures/floating_button.ps1"
            ))
            .args([x - Self::SIZE / 2, y - Self::SIZE / 2, Self::SIZE].map(|n| n.to_string()))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("failed to start the floating button");
        let mut line = String::new();
        std::io::BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut line)
            .expect("the floating button did not answer");
        let button = Self(child);
        assert!(
            app.wait_until(SETTLE, || window::is_point_occluded(x, y, app.hwnd())),
            "the floating button does not cover the field: {line:?}"
        );
        button
    }
}

impl Drop for FloatingButton {
    fn drop(&mut self) {
        drop(self.0.stdin.take());
        let _ = self.0.wait();
    }
}

/// The click reaches the floating button, which leaves the keyboard where it
/// was. Typing on would put the text into another window and report success.
#[test]
#[ignore = "requires an interactive Windows desktop session; run with --ignored"]
fn a_click_that_another_program_takes_stops_the_typing() {
    let _desktop = desktop_lock();
    let Some(app) = app("Typing Covered Point") else {
        return;
    };
    let _button = FloatingButton::over(&app);

    let (x, y) = app.center_of(layout::EDIT);
    let error = type_at(x, y, "lost", CaretPosition::Idle, true, false)
        .expect_err("typing into a covered field must not report success");
    assert!(error.contains("no text was typed"), "{error}");
    assert_eq!(app.edit_text(), "");
}

/// With an id the field's extent is known, so a part that is not covered is
/// clicked instead.
#[test]
#[ignore = "requires an interactive Windows desktop session; run with --ignored"]
fn a_field_with_its_middle_covered_is_typed_into_by_id() {
    let _desktop = desktop_lock();
    let Some(app) = app("Typing Covered Field") else {
        return;
    };
    let _button = FloatingButton::over(&app);
    snapshot(&SnapshotParams::default()).expect("Snapshot failed");
    let (_, y) = app.center_of(layout::EDIT);
    let field = state::current_state()
        .expect("Snapshot did not publish desktop state")
        .interactive_nodes
        .iter()
        .find(|node| node.control_type == "edit" && (node.center.1 - y).abs() < 5)
        .expect("the field was not captured")
        .element_id;

    type_text(TypeParams {
        text: "typed beside it".to_string(),
        loc: None,
        label: Some(field as i64),
        clear: Some(BoolOrString::Bool(true)),
        caret_position: None,
        press_enter: None,
    })
    .expect("typing failed");
    assert!(
        app.wait_until(SETTLE, || app.edit_text() == "typed beside it"),
        "the field holds {:?}",
        app.edit_text()
    );
}

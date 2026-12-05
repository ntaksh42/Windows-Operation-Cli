//! How a test says that it could not check anything on this PC.

use std::io::Write;

/// Reports that the running test checks nothing because the PC lacks what it
/// needs. libtest cannot skip at run time, so the test still counts as passed;
/// the line goes past its output capture to be seen next to that.
///
/// Fails in a locked session, where nothing can be opened and the reason would
/// be wrong.
#[track_caller]
pub fn not_checked(reason: &str) {
    assert!(
        !windows_operation_cli::background::session_locked(),
        "the session is locked: {reason}"
    );
    let thread = std::thread::current();
    let test = thread.name().unwrap_or("a test");
    let _ = writeln!(std::io::stderr(), "NOT CHECKED {test}: {reason}");
}

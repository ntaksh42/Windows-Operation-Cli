//! Background mode: drive windows without the mouse, the keyboard, or focus.
//!
//! The server runs in it by default, so it never competes with a person
//! working on the same desktop; a call that passes `headed=true` leaves it for
//! that one call. `WINDOWS_MCP_BACKGROUND=1` refuses `headed` as well, and
//! `WINDOWS_MCP_BACKGROUND=0` turns the mode off. A locked session forces it:
//! right after locking, injected keys and clicks land on the lock screen, and
//! seconds later Windows rejects them outright. UI Automation patterns and
//! `PrintWindow` keep reaching the user's windows in all these cases (checked
//! on Windows 11 against Notepad), so the tools that can switch to those
//! routes do, and the rest refuse instead of sending input.

use std::cell::Cell;
use std::sync::atomic::{AtomicBool, Ordering};

use windows::Win32::System::RemoteDesktop::{
    WTS_CURRENT_SERVER_HANDLE, WTS_CURRENT_SESSION, WTS_SESSIONSTATE_LOCK, WTSFreeMemory,
    WTSINFOEXW, WTSQuerySessionInformationW, WTSSessionInfoEx,
};
use windows::Win32::System::StationsAndDesktops::{
    CloseDesktop, DESKTOP_CONTROL_FLAGS, DESKTOP_READOBJECTS, OpenInputDesktop,
};
use windows::core::PWSTR;

/// Why background mode is on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reason {
    /// The server's default, which a call overrides with `headed=true`.
    Default,
    /// `WINDOWS_MCP_BACKGROUND=1` asked for it, for every call.
    Requested,
    /// The session is locked, or a secure desktop (UAC) holds the input.
    Locked,
}

impl Reason {
    fn describe(self) -> &'static str {
        match self {
            Reason::Default => {
                "this is the default; pass headed=true only when the user agreed to the mouse, \
                 keyboard and focus being taken"
            }
            Reason::Requested => "WINDOWS_MCP_BACKGROUND=1 is set, which also refuses headed=true",
            Reason::Locked => "the session is locked",
        }
    }
}

/// Whether background mode applies when `WINDOWS_MCP_BACKGROUND` says nothing.
/// The server turns this on at start-up; code using the crate as a library
/// starts with input allowed.
static ON_BY_DEFAULT: AtomicBool = AtomicBool::new(false);

thread_local! {
    static HEADED: Cell<bool> = const { Cell::new(false) };
}

/// Makes background mode the default, as the MCP server does.
pub fn set_default(on: bool) {
    ON_BY_DEFAULT.store(on, Ordering::Relaxed);
}

/// Runs `operation` with input allowed on this thread when `headed`, unless
/// the environment or a locked session rules input out.
pub fn with_headed<T>(headed: bool, operation: impl FnOnce() -> T) -> T {
    struct Restore(bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            HEADED.set(self.0);
        }
    }
    let _restore = Restore(HEADED.replace(headed));
    if headed {
        // A launch still holding its window back must not undo this call.
        crate::foreground::stop_guards();
    }
    operation()
}

/// Whether background mode is on, and why. A lock takes precedence because it
/// also rules out whole-desktop capture.
pub fn reason() -> Option<Reason> {
    if session_locked() {
        return Some(Reason::Locked);
    }
    match requested() {
        Some(true) => Some(Reason::Requested),
        Some(false) => None,
        None if HEADED.get() || !ON_BY_DEFAULT.load(Ordering::Relaxed) => None,
        None => Some(Reason::Default),
    }
}

/// What `WINDOWS_MCP_BACKGROUND` asks for; `None` when unset or unrecognized.
fn requested() -> Option<bool> {
    let value = std::env::var("WINDOWS_MCP_BACKGROUND").ok()?;
    match value.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "on" => Some(true),
        "0" | "false" | "off" => Some(false),
        _ => None,
    }
}

/// Whether the interactive session cannot take input or show its desktop.
///
/// The WTS lock flag is set the moment the session locks. The input-desktop
/// check catches what it does not report: a UAC prompt, and the point a few
/// seconds into a lock where the input desktop switches to Winlogon.
pub fn session_locked() -> bool {
    wts_locked() || !input_desktop_is_ours()
}

fn wts_locked() -> bool {
    let mut buffer = PWSTR::null();
    let mut bytes = 0u32;
    unsafe {
        if WTSQuerySessionInformationW(
            Some(WTS_CURRENT_SERVER_HANDLE),
            WTS_CURRENT_SESSION,
            WTSSessionInfoEx,
            &mut buffer,
            &mut bytes,
        )
        .is_err()
            || buffer.is_null()
        {
            return false;
        }
        let info = &*(buffer.0 as *const WTSINFOEXW);
        let locked = info.Level == 1
            && info.Data.WTSInfoExLevel1.SessionFlags == WTS_SESSIONSTATE_LOCK as i32;
        WTSFreeMemory(buffer.0 as _);
        locked
    }
}

fn input_desktop_is_ours() -> bool {
    unsafe {
        match OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, DESKTOP_READOBJECTS) {
            Ok(desktop) => {
                let _ = CloseDesktop(desktop);
                true
            }
            Err(_) => false,
        }
    }
}

const ALTERNATIVES: &str = "Use Snapshot with window=<title>, then InvokeElement, or Type/Scroll \
with a label, which work through UI Automation without input.";

/// Fails when background mode is on, for a tool that can only work by sending
/// mouse or keyboard input or by taking focus.
pub fn ensure_input_allowed(tool: &str) -> Result<(), String> {
    match reason() {
        None => Ok(()),
        Some(reason) => Err(format!(
            "{tool} needs mouse or keyboard input, which background mode does not send ({}). {ALTERNATIVES}",
            reason.describe()
        )),
    }
}

/// Fails while the session is locked, for a capture or scan that needs the
/// visible desktop rather than one named window.
pub fn ensure_desktop_visible(what: &str) -> Result<(), String> {
    if session_locked() {
        return Err(format!(
            "{what} needs the visible desktop, which is unavailable because the session is \
             locked. Pass window=<title> to work with one window instead"
        ));
    }
    Ok(())
}

/// Extra line for responses while the session is locked: Store apps can be
/// suspended and stop exposing their controls until it is unlocked.
pub fn locked_note() -> Option<&'static str> {
    session_locked().then_some(
        "Background mode: the session is locked. Store (UWP) apps such as Calculator may be \
         suspended and expose no controls until it is unlocked.",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn headed_lasts_for_the_call_and_is_restored() {
        assert!(!HEADED.get());
        with_headed(true, || {
            assert!(HEADED.get());
            with_headed(false, || assert!(!HEADED.get()));
            assert!(HEADED.get());
        });
        assert!(!HEADED.get());
    }
}

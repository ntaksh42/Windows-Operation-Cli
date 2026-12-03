//! Keeps the user's window in front while a tool works on another one.
//!
//! Background mode sends no input and the UIA client never sets focus, but the
//! application being driven can still bring itself forward: a launched window
//! activates itself, a button opens a dialog that does. This module has Windows
//! refuse that for a moment after each action. When an application comes forward
//! all the same, it puts the window behind the user's and gives the foreground
//! back. A window the user switched to is left alone.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicIsize, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::HWND;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, VIRTUAL_KEY, VK_LBUTTON, VK_LWIN, VK_MENU, VK_RBUTTON, VK_RWIN, VK_TAB,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetForegroundWindow, IsIconic, IsWindow, LSFW_LOCK, LSFW_UNLOCK, LockSetForegroundWindow,
    SWP_ASYNCWINDOWPOS, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SetForegroundWindow, SetWindowPos,
};

use crate::background::{self, Reason};
use crate::window;

/// The window the user was working in when a tool started.
#[derive(Debug, Clone, Copy)]
struct UserFront {
    window: isize,
    pid: u32,
}

impl UserFront {
    /// Remembers the foreground window, or `None` when there is nothing to
    /// protect: input is allowed, the session is locked, or no window is in
    /// front.
    fn remember() -> Option<Self> {
        if !matches!(
            background::reason(),
            Some(Reason::Default | Reason::Requested)
        ) {
            return None;
        }
        let window = foreground()?;
        let front = Self {
            window,
            pid: window::process_id(window),
        };
        // Forget presses from before the tool started.
        front.user_is_switching();
        Some(front)
    }

    /// Gives the foreground back when `took` recognizes the window holding it
    /// as the tool's doing, unless the user went there. Returns whether it did.
    ///
    /// An application the user is already in keeps whatever it does with its
    /// own windows.
    fn give_back(&self, user_switched: bool, took: impl Fn(isize, u32) -> bool) -> bool {
        let Some(now) = foreground().filter(|now| *now != self.window) else {
            return false;
        };
        let pid = window::process_id(now);
        if pid == self.pid || !took(now, pid) || user_switched {
            return false;
        }
        self.restore_over(now)
    }

    fn restore_over(&self, taker: isize) -> bool {
        let front = HWND(self.window as *mut _);
        if !unsafe { IsWindow(Some(front)).as_bool() } || unsafe { IsIconic(front).as_bool() } {
            return false;
        }
        unlock_front();
        unsafe {
            let _ = SetForegroundWindow(front);
        }
        if !self.holds_foreground_within(Duration::from_millis(60)) {
            window::switch_to(self.window);
            if !self.holds_foreground_within(Duration::from_millis(200)) {
                return false;
            }
        }
        self.keep_above(taker);
        true
    }

    /// Puts `other` directly behind the user's window without activating it.
    fn keep_above(&self, other: isize) {
        if foreground() != Some(self.window) {
            return;
        }
        unsafe {
            let _ = SetWindowPos(
                HWND(other as *mut _),
                Some(HWND(self.window as *mut _)),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS,
            );
        }
    }

    /// Whether the user did something since the last call that switches
    /// windows: the Windows key, Alt+Tab, or a click outside their window.
    fn user_is_switching(&self) -> bool {
        // Every key is read every time: a read also resets its "pressed since
        // the last read" bit.
        let pressed = |key: VIRTUAL_KEY| {
            let state = unsafe { GetAsyncKeyState(key.0 as i32) } as u16;
            state & 0x8001 != 0
        };
        let (left_win, right_win) = (pressed(VK_LWIN), pressed(VK_RWIN));
        let (alt, tab, click) = (pressed(VK_MENU), pressed(VK_TAB), pressed(VK_LBUTTON));
        let clicked_elsewhere = || {
            let (x, y) = crate::input_sim::get_cursor_pos();
            window::root_window_at(x, y).is_some_and(|at| window::process_id(at) != self.pid)
        };
        left_win || right_win || (alt && tab) || (click && clicked_elsewhere())
    }

    fn holds_foreground_within(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            if foreground() == Some(self.window) {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

fn foreground() -> Option<isize> {
    let window = unsafe { GetForegroundWindow() };
    (!window.0.is_null()).then_some(window.0 as isize)
}

/// Bumped to end every running [`FrontGuard`].
static GUARD_GENERATION: AtomicU64 = AtomicU64::new(0);

/// Ends the guards of earlier calls, for a call that is allowed to bring a
/// window forward.
pub fn stop_guards() {
    GUARD_GENERATION.fetch_add(1, Ordering::Relaxed);
    unlock_front();
}

/// Longest a guard waits for a launched window, and how long it keeps watching
/// once that window, or the process acted on, is known. Applications show a
/// splash screen, open a dialog after the action that asked for it returned, or
/// activate themselves again when their content is ready.
const GUARD_LAUNCH_TIMEOUT: Duration = Duration::from_secs(12);
const GUARD_SETTLE: Duration = Duration::from_secs(10);
const GUARD_INTERVAL: Duration = Duration::from_millis(15);
/// How long after the user switches windows a foreground change is taken to be
/// their doing.
const SWITCH_WINDOW: Duration = Duration::from_millis(500);

/// The processes being watched because of an action, with the time of the
/// latest one.
fn watched_processes() -> MutexGuard<'static, BTreeMap<u32, Instant>> {
    static WATCHED: Mutex<BTreeMap<u32, Instant>> = Mutex::new(BTreeMap::new());
    WATCHED.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Watches for an application taking the foreground because of a tool. That
/// happens asynchronously and can happen more than once, so the watch runs on
/// its own thread and outlives the call that started it.
pub struct FrontGuard(Arc<Watch>);

struct Watch {
    front: UserFront,
    /// Every top-level window open before a launch, whose window and process
    /// are not known at first. `None` when acting on a known process.
    existing: Option<Vec<isize>>,
    pid: AtomicU32,
    window: AtomicIsize,
}

/// How long after an action no application may bring itself forward. Short,
/// because it also holds for what the user starts with the keyboard meanwhile.
const FRONT_LOCK: Duration = Duration::from_secs(3);

/// When the lock on the foreground ends; `None` while there is none.
fn front_lock() -> MutexGuard<'static, Option<Instant>> {
    static UNTIL: Mutex<Option<Instant>> = Mutex::new(None);
    UNTIL.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Makes Windows refuse `SetForegroundWindow`, so that an application acted on
/// does not come to the front even for a moment. A process started from here
/// would be allowed to. Giving the foreground back remains for when Windows
/// refuses the lock, or the application activates itself later.
///
/// Windows drops the lock itself when this process ends. A click, the Windows
/// key and Alt end it here, since the user may be opening something with them.
fn lock_front() {
    let mut until = front_lock();
    // Fails when this process holds the lock already.
    let _ = unsafe { LockSetForegroundWindow(LSFW_LOCK) };
    if until.replace(Instant::now() + FRONT_LOCK).is_some() {
        return;
    }
    std::thread::spawn(|| {
        loop {
            std::thread::sleep(GUARD_INTERVAL);
            let mut until = front_lock();
            // Without the "pressed since" bit, which a read would clear.
            let switching = [VK_LBUTTON, VK_RBUTTON, VK_LWIN, VK_RWIN, VK_MENU]
                .iter()
                .any(|key| unsafe { GetAsyncKeyState(key.0 as i32) } < 0);
            if switching || until.is_none_or(|until| Instant::now() >= until) {
                *until = None;
                let _ = unsafe { LockSetForegroundWindow(LSFW_UNLOCK) };
                return;
            }
        }
    });
}

fn unlock_front() {
    let mut until = front_lock();
    if until.take().is_some() {
        let _ = unsafe { LockSetForegroundWindow(LSFW_UNLOCK) };
    }
}

impl FrontGuard {
    /// Watches a launch, or returns `None` when the foreground may move.
    pub fn for_launch() -> Option<Self> {
        let front = UserFront::remember()?;
        lock_front();
        Some(Self::start(front, Some(window::all_top_level()), 0))
    }

    /// Watches the process an action goes to, unless the foreground may move or
    /// the user is working in that process.
    pub fn watch_process(pid: u32) {
        let Some(front) = UserFront::remember().filter(|front| front.pid != pid) else {
            return;
        };
        lock_front();
        // A running watch only needs to be told to go on: it would have ended
        // if the user had moved to another window.
        let mut watched = watched_processes();
        if watched.insert(pid, Instant::now()).is_none() {
            drop(watched);
            Self::start(front, None, pid);
        }
    }

    /// Goes on watching a process whose reaction to an action is still awaited.
    pub fn keep_watching(pid: u32) {
        if let Some(since) = watched_processes().get_mut(&pid) {
            *since = Instant::now();
        }
    }

    fn start(front: UserFront, existing: Option<Vec<isize>>, pid: u32) -> Self {
        let watch = Arc::new(Watch {
            front,
            existing,
            pid: AtomicU32::new(pid),
            window: AtomicIsize::new(0),
        });
        let generation = GUARD_GENERATION.load(Ordering::Relaxed);
        let thread_watch = Arc::clone(&watch);
        std::thread::spawn(move || {
            thread_watch.run(generation);
            if thread_watch.existing.is_none() {
                watched_processes().remove(&pid);
            }
        });
        Self(watch)
    }

    /// Names the launched process, once it is known.
    pub fn set_pid(&self, pid: u32) {
        self.0.pid.store(pid, Ordering::Relaxed);
    }

    /// Names the launched window and puts it behind the user's.
    pub fn set_window(&self, window: isize) {
        self.0.window.store(window, Ordering::Relaxed);
        lock_front();
        self.0.front.keep_above(window);
    }
}

impl Watch {
    fn run(&self, generation: u64) {
        let started = Instant::now();
        let mut known_since: Option<Instant> = None;
        let mut last_switch: Option<Instant> = None;
        while GUARD_GENERATION.load(Ordering::Relaxed) == generation {
            if self.existing.is_none() {
                let pid = self.pid.load(Ordering::Relaxed);
                known_since = watched_processes().get(&pid).copied();
            } else if self.window.load(Ordering::Relaxed) != 0 {
                known_since.get_or_insert_with(Instant::now);
            }
            let expired = match known_since {
                Some(since) => since.elapsed() >= GUARD_SETTLE,
                None => started.elapsed() >= GUARD_LAUNCH_TIMEOUT,
            };
            if expired {
                return;
            }
            if self.front.user_is_switching() {
                last_switch = Some(Instant::now());
            }
            let switched = last_switch.is_some_and(|at| at.elapsed() < SWITCH_WINDOW);
            let gave_back = self
                .front
                .give_back(switched, |taker, pid| self.is_ours(taker, pid));
            if !gave_back && foreground().is_some_and(|now| now != self.front.window) {
                // The user moved on, or an unrelated window came forward:
                // there is no longer a window of theirs to protect.
                return;
            }
            std::thread::sleep(GUARD_INTERVAL);
        }
    }

    fn is_ours(&self, taker: isize, taker_pid: u32) -> bool {
        let pid = self.pid.load(Ordering::Relaxed);
        let window = self.window.load(Ordering::Relaxed);
        if taker == window || (pid != 0 && taker_pid == pid) {
            return true;
        }
        if window != 0 {
            return taker_pid == window::process_id(window);
        }
        self.existing
            .as_ref()
            .is_some_and(|existing| !existing.contains(&taker))
    }
}

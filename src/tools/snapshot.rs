//! `Snapshot` tool: accessibility-tree-aware desktop capture.
//!
//! The performance-critical piece is `uia::walk_window`, which fetches an
//! entire window's interactive/scrollable subtree via a single
//! `FindAllBuildCache` call (see `src/uia.rs`) instead of walking the tree
//! element-by-element over COM. This module owns the response-text
//! formatting, the window bookkeeping (focused/opened windows, retry,
//! ordering), and the optional annotated-screenshot rendering; `state.rs`
//! is where the resulting `interactive_nodes`/`scrollable_nodes` end up so
//! Click/Type/Scroll/Move/MultiSelect/MultiEdit can resolve a `label`.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use rmcp::schemars;
use serde::Deserialize;
use windows::Win32::Foundation::HWND;
use windows::Win32::UI::Accessibility::{
    IUIAutomation, IUIAutomationCacheRequest, IUIAutomationCondition, UIA_E_TIMEOUT,
};

use crate::params::{BoolOrString, ListOrString, opt_bool};
use crate::tools::screenshot;
use crate::{capture, display, ia2, state, uia, vdm, window};

const DEFAULT_UIA_TIMEOUT_MS: u64 = 2_000;
/// A whole-desktop sweep walks every window rather than one, so the same
/// budget truncates it. Measured on a desktop of 22 windows: the sweep
/// completes in about 1.8s, which the 2s default clipped almost every time —
/// the caller got a partial tree and a "truncated" note for a scan that was
/// essentially done. The larger default is for the work, not for slack.
const DEFAULT_ALL_SCOPE_TIMEOUT_MS: u64 = 8_000;
const MIN_UIA_TIMEOUT_MS: u64 = 100;
const MAX_UIA_TIMEOUT_MS: u64 = 30_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum SnapshotScope {
    Foreground,
    All,
}

#[derive(Debug)]
struct ScanOptions {
    scope: SnapshotScope,
    window: Option<String>,
    /// A window already known by handle, from a tool acting on it. Takes
    /// precedence over `window` and `scope`.
    handle: Option<isize>,
    timeout: Duration,
}

impl ScanOptions {
    fn resolve(
        scope: Option<SnapshotScope>,
        window: Option<String>,
        timeout_ms: Option<u64>,
    ) -> Result<Self, String> {
        let scope = scope.unwrap_or(SnapshotScope::Foreground);
        if scope == SnapshotScope::All && window.is_some() {
            return Err("window cannot be combined with scope=all".to_string());
        }
        let timeout_ms = timeout_ms.unwrap_or(match scope {
            SnapshotScope::All => DEFAULT_ALL_SCOPE_TIMEOUT_MS,
            SnapshotScope::Foreground => DEFAULT_UIA_TIMEOUT_MS,
        });
        if !(MIN_UIA_TIMEOUT_MS..=MAX_UIA_TIMEOUT_MS).contains(&timeout_ms) {
            return Err(format!(
                "timeout_ms must be between {MIN_UIA_TIMEOUT_MS} and {MAX_UIA_TIMEOUT_MS}"
            ));
        }
        Ok(Self {
            scope,
            window,
            handle: None,
            timeout: Duration::from_millis(timeout_ms),
        })
    }
}

/// Whether two same-titled windows are two views of one application rather
/// than two applications.
///
/// The same process is the simple case. The other is a packaged (UWP) app:
/// Windows shows it through an `ApplicationFrameWindow` owned by
/// `ApplicationFrameHost.exe` with the app's own `CoreWindow` hosted inside,
/// so the pair carries one title across two processes.
fn same_application(a: &window::SnapshotWindow, b: &window::SnapshotWindow) -> bool {
    if a.pid == b.pid {
        return a.class_name != "ApplicationFrameWindow"
            || b.class_name != "ApplicationFrameWindow"
            || a.title == b.title;
    }
    let frame_and_core = |x: &window::SnapshotWindow, y: &window::SnapshotWindow| {
        x.class_name == "ApplicationFrameWindow" && y.class_name.starts_with("Windows.UI.Core")
    };
    !a.title.is_empty() && a.title == b.title && (frame_and_core(a, b) || frame_and_core(b, a))
}

/// Finds the one window whose title best matches `query`.
pub(crate) fn find_window<'a>(
    query: &str,
    windows: &'a [window::SnapshotWindow],
) -> Result<&'a window::SnapshotWindow, String> {
    let query = query.to_lowercase();
    // Window titles carry document names, counts, and the application
    // name ("repo and 6 more pages - Personal - Microsoft Edge"), so a
    // caller names the part they know. Whole-string `ratio` scores such a
    // query by how much of the title it fails to cover, which put even a
    // verbatim prefix of a long title under the cutoff. Score by the best
    // matching window of the title instead, keeping `ratio` so a query
    // that does span the whole title still wins over a partial hit.
    let mut scored: Vec<_> = windows
        .iter()
        .map(|candidate| {
            let title = candidate.title.to_lowercase();
            let mut score = crate::fuzzy::ratio(&query, &title);
            // `partial_ratio` slides the shorter string across the longer
            // one, so a title shorter than the query scores 100 whenever
            // the title appears anywhere in it — "Claude" would beat
            // "Claude Settings" for the query "Claude Settings". Trust it
            // only when the query is the shorter side, which is the case
            // it exists for: naming part of a long title.
            if query.chars().count() <= title.chars().count() {
                score = score.max(crate::fuzzy::partial_ratio(&query, &title));
            }
            (candidate, score)
        })
        .filter(|(_, score)| *score >= 70.0)
        .collect();
    // Partial matching scores every title containing the query at 100, so
    // ties are now common ("GitHub" against two open tabs). Prefer the
    // shortest title among equals: it is the one the query covers most of,
    // and therefore the closest thing to what was asked for. Only a tie on
    // both score and length is genuinely ambiguous.
    scored.sort_by(|a, b| {
        b.1.total_cmp(&a.1)
            .then_with(|| a.0.title.chars().count().cmp(&b.0.title.chars().count()))
    });
    let Some((best, best_score)) = scored.first() else {
        return Err(format!("Window not found: {query}"));
    };
    let best_len = best.title.chars().count();
    // Two equally good matches are not always two answers. A packaged
    // (UWP) app is shown through a pair: `ApplicationFrameHost.exe` owns
    // the `ApplicationFrameWindow` that carries the title, and the app's
    // own process owns the `CoreWindow` inside it. They share a title and
    // have *different* pids, so treating that as ambiguous made every
    // packaged app unreachable by name. Only a rival that is neither half
    // of such a pair is a real choice for the caller.
    if scored.iter().skip(1).any(|(candidate, score)| {
        (*score - *best_score).abs() < f64::EPSILON
            && candidate.title.chars().count() == best_len
            && !same_application(best, candidate)
    }) {
        return Err(format!("Window query is ambiguous: {query}"));
    }
    Ok(best)
}

fn select_scan_targets<'a>(
    options: &ScanOptions,
    foreground: Option<&window::WindowInfo>,
    windows: &'a [window::SnapshotWindow],
) -> Result<Vec<&'a window::SnapshotWindow>, String> {
    if let Some(handle) = options.handle {
        let target = windows
            .iter()
            .find(|candidate| candidate.handle == handle)
            .ok_or_else(|| "The window is no longer open".to_string())?;
        let mut application_windows = vec![target];
        application_windows.extend(
            windows.iter().filter(|candidate| {
                candidate.handle != handle && same_application(target, candidate)
            }),
        );
        return Ok(application_windows);
    }
    if let Some(query) = options.window.as_deref() {
        let best = find_window(query, windows)?;
        // Scan the matched window plus everything belonging to the same
        // application: its other windows, and — for a packaged app — the other
        // half of the frame/core pair, which lives in a different process and
        // is where the controls actually are.
        let mut application_windows = vec![best];
        application_windows.extend(windows.iter().filter(|candidate| {
            candidate.handle != best.handle && same_application(best, candidate)
        }));
        return Ok(application_windows);
    }

    let foreground_handle = foreground.map(|window| window.handle);
    let foreground_window = foreground_handle
        .and_then(|handle| windows.iter().find(|candidate| candidate.handle == handle));
    match options.scope {
        SnapshotScope::Foreground => {
            let foreground_window = foreground_window.ok_or_else(|| {
                "No foreground window is available for UI tree scanning".to_string()
            })?;
            let mut application_windows = vec![foreground_window];
            application_windows.extend(windows.iter().filter(|candidate| {
                candidate.handle != foreground_window.handle
                    && same_application(foreground_window, candidate)
            }));
            Ok(application_windows)
        }
        SnapshotScope::All => {
            let mut ordered = Vec::with_capacity(windows.len());
            if let Some(window) = foreground_window {
                ordered.push(window);
            }
            ordered.extend(
                windows
                    .iter()
                    .filter(|candidate| Some(candidate.handle) != foreground_handle),
            );
            Ok(ordered)
        }
    }
}

/// Parameters for the `Snapshot` tool (docs/SPEC.md §6).
///
/// Every field is optional, so `Default` is the "no arguments given" call the
/// MCP client makes when it sends `{}`.
#[derive(Debug, Default, Deserialize, schemars::JsonSchema)]
pub struct SnapshotParams {
    #[schemars(description = "UI tree scan scope. Defaults to foreground.")]
    pub scope: Option<SnapshotScope>,
    #[schemars(description = "Fuzzy title query for scanning one explicit window.")]
    pub window: Option<String>,
    #[schemars(
        description = "Total UIA scan deadline in milliseconds (100-30000). Defaults to 2000 for a single window, 8000 for scope=all."
    )]
    pub timeout_ms: Option<u64>,
    #[schemars(description = "Include a PNG screenshot in the response. Defaults to false.")]
    pub use_vision: Option<BoolOrString>,
    #[schemars(
        description = "Extract browser page content through UI Automation. Requires use_ui_tree=true."
    )]
    pub use_dom: Option<BoolOrString>,
    #[schemars(
        description = "Draw numbered bounding boxes for interactive elements on the screenshot (only applies when use_vision=true). Defaults to true."
    )]
    pub use_annotation: Option<BoolOrString>,
    #[schemars(
        description = "Walk the UIA accessibility tree and include interactive/scrollable elements plus the UI Tree text. Defaults to true."
    )]
    pub use_ui_tree: Option<BoolOrString>,
    #[schemars(
        description = "Number of vertical grid divisions to overlay; only takes effect when height_reference_line is also set."
    )]
    pub width_reference_line: Option<i64>,
    #[schemars(
        description = "Number of horizontal grid divisions to overlay; only takes effect when width_reference_line is also set."
    )]
    pub height_reference_line: Option<i64>,
    #[schemars(
        description = "Zero-based active display indices to restrict the capture to; omit for the full virtual desktop."
    )]
    pub display: Option<ListOrString<i32>>,
    #[schemars(
        description = "Return only elements whose name or automation id contains this text (case-insensitive), instead of the full report. Ids work with InvokeElement as usual."
    )]
    pub find: Option<String>,
    #[schemars(
        description = "Return only elements of this control type, such as button or edit (case-insensitive), instead of the full report. Combines with find."
    )]
    pub role: Option<String>,
    #[schemars(
        description = "Return only element counts per window and control type, as a cheap first look before narrowing with find or role. Defaults to false."
    )]
    pub summary: Option<BoolOrString>,
}

/// Text + optional PNG bytes making up a successful `Snapshot` response.
pub struct SnapshotOutput {
    pub text: String,
    pub png_bytes: Option<Vec<u8>>,
}

/// Internal capture result: the public [`SnapshotOutput`] plus the raw
/// element lists WaitFor polls and Snapshot writes into `state.rs`.
pub struct SnapshotResult {
    pub generation: u32,
    pub text: String,
    pub png_bytes: Option<Vec<u8>>,
    pub interactive_nodes: Vec<state::ElementNode>,
    pub scrollable_nodes: Vec<state::ElementNode>,
    pub informative_nodes: Vec<state::ElementNode>,
    /// Non-empty `ValuePattern` values, as `(owner window, value)` in document
    /// order: what input fields hold, for reporting what an action changed.
    pub value_text: Vec<(isize, String)>,
    pub use_dom: bool,
    pub dom_found: bool,
    pub dom_scroll_percent: f64,
    pub focused_window_title: Option<String>,
    pub window_titles: Vec<String>,
    /// Every window that was to be scanned was read to the end, so what is not
    /// listed is not there.
    pub complete: bool,
}

impl SnapshotResult {
    pub(crate) fn to_desktop_state(&self) -> state::DesktopState {
        state::DesktopState {
            generation: self.generation,
            interactive_nodes: self.interactive_nodes.clone(),
            scrollable_nodes: self.scrollable_nodes.clone(),
            informative_nodes: self.informative_nodes.clone(),
            value_text: self.value_text.clone(),
            use_dom: self.use_dom,
        }
    }
}

/// Executes the `Snapshot` tool. Any capture failure is wrapped as
/// `"Error capturing desktop state: {e}. Please try again."`.
/// On success, the accessibility-tree state is written to `state.rs` so
/// subsequent Click/Type/Scroll/Move calls can resolve `label`s.
pub fn snapshot(params: &SnapshotParams) -> Result<SnapshotOutput, String> {
    // While locked the foreground window is the lock screen and the desktop
    // cannot be captured; one named window is still reachable.
    if params.window.is_none()
        && params.scope.unwrap_or(SnapshotScope::Foreground) == SnapshotScope::Foreground
    {
        crate::background::ensure_desktop_visible("A Snapshot of the foreground window")?;
    }
    if opt_bool(&params.use_vision, false)? {
        crate::background::ensure_desktop_visible(
            "use_vision=true (use Screenshot with window for an image)",
        )?;
    }
    let mut output = publish(capture(params))?;
    if let Some(note) = crate::background::locked_note() {
        output.text = format!("{note}\n{}", output.text);
    }
    Ok(output)
}

/// A Snapshot of the application owning the top-level window `handle`, for a
/// tool that already knows which window it brought up.
pub(crate) fn snapshot_window(handle: isize) -> Result<SnapshotOutput, String> {
    publish(capture_inner(
        &SnapshotParams::default(),
        true,
        Some(handle),
    ))
}

/// Publishes a capture's element ids as the current desktop state.
fn publish(result: Result<SnapshotResult, String>) -> Result<SnapshotOutput, String> {
    let result =
        result.map_err(|e| format!("Error capturing desktop state: {e}. Please try again."))?;
    state::set_state(result.to_desktop_state());
    Ok(SnapshotOutput {
        text: result.text,
        png_bytes: result.png_bytes,
    })
}

/// One window's UI-tree children, pre-formatted for the `UI Tree:` section.
struct WindowTree {
    name: String,
    children: Vec<String>,
}

/// The element Chromium puts around a page. It stays when the page is hidden.
const CHROMIUM_PAGE_HOST: &str = "Chrome Legacy Window";

/// What became of one window's walk.
#[allow(clippy::large_enum_variant)] // short-lived result; avoid an allocation on each window walk
enum WalkWindowResult {
    Success((uia::RawElement, Vec<uia::RawElement>)),
    /// The provider answered with an error, every time it was asked.
    Failed(String),
    /// The window's thread is not taking messages. A walk would only wait for
    /// its timeout.
    Unresponsive,
    DeadlineExceeded,
}

/// Least time one window's walk is allowed when a capture is about a single
/// application. A slow provider's complete tree late beats none: it is
/// reported as an overrun instead of being cut off.
const SINGLE_WINDOW_GRACE: Duration = Duration::from_secs(15);

/// Least time a window gets to answer a message before it counts as hung.
const MIN_RESPONSE_WAIT: Duration = Duration::from_millis(300);

/// How long to keep re-enumerating while the foreground window is missing
/// from the scan list, and how long to wait between attempts.
const ENUMERATION_SETTLE_TIMEOUT: Duration = Duration::from_millis(500);
const ENUMERATION_SETTLE_INTERVAL: Duration = Duration::from_millis(50);

/// Enumerates the windows Snapshot walks, waiting briefly for a just-created
/// foreground window to show up.
///
/// `GetForegroundWindow` reports a new window as soon as it is activated, but
/// `EnumWindows` and the virtual-desktop manager only include it a moment
/// later — measured at roughly 200ms. Enumerating in that gap yields a list
/// without the very window the caller is trying to scan, and a `foreground`
/// scan then fails with "No foreground window is available for UI tree
/// scanning". That gap is exactly the `App(launch)` -> `Snapshot` sequence,
/// so wait it out instead of reporting a missing window.
fn enumerate_scan_windows(foreground: Option<&window::WindowInfo>) -> Vec<window::SnapshotWindow> {
    let deadline = Instant::now() + ENUMERATION_SETTLE_TIMEOUT;
    loop {
        let windows = window::list_snapshot_windows();
        let Some(foreground) = foreground else {
            return windows;
        };
        if windows
            .iter()
            .any(|candidate| candidate.handle == foreground.handle)
            || Instant::now() >= deadline
        {
            return windows;
        }
        std::thread::sleep(ENUMERATION_SETTLE_INTERVAL);
    }
}

/// The UIA objects one thread walks windows with.
struct Walker {
    automation: IUIAutomation,
    condition: IUIAutomationCondition,
    cache_request: IUIAutomationCacheRequest,
    /// The whole-subtree condition and cache request browser DOM capture
    /// walks with, when `use_dom` asked for it.
    dom: Option<(IUIAutomationCondition, IUIAutomationCacheRequest)>,
}

impl Walker {
    fn new(use_dom: bool, collect_text: bool) -> Result<Self, String> {
        let automation = uia::create_automation().map_err(|e| e.to_string())?;
        let condition =
            uia::build_condition(&automation, collect_text).map_err(|e| e.to_string())?;
        let cache_request =
            uia::build_cache_request(&automation, &condition).map_err(|e| e.to_string())?;
        let dom = if use_dom {
            let dom_condition = uia::build_dom_condition(&automation).map_err(|e| e.to_string())?;
            let dom_cache_request =
                uia::build_cache_request(&automation, &dom_condition).map_err(|e| e.to_string())?;
            Some((dom_condition, dom_cache_request))
        } else {
            None
        };
        Ok(Self {
            automation,
            condition,
            cache_request,
            dom,
        })
    }

    /// Walks the window `handle` — through the DOM condition when `browser`
    /// and one was built — and says whether the walk finished past `deadline`.
    fn walk(
        &self,
        (handle, browser): (isize, bool),
        deadline: Instant,
        grace: Duration,
        max_retries: u32,
    ) -> (WalkWindowResult, bool) {
        let (condition, cache_request) = match &self.dom {
            Some((condition, cache_request)) if browser => (condition, cache_request),
            _ => (&self.condition, &self.cache_request),
        };
        let result = walk_window_with_retry(
            &self.automation,
            cache_request,
            condition,
            HWND(handle as *mut _),
            deadline,
            grace,
            max_retries,
        );
        (result, Instant::now() > deadline)
    }
}

/// Most threads a capture walks windows on.
const MAX_WALK_THREADS: usize = 8;

/// Walks every window in `ordered`, returning the results in the same order.
///
/// Each window's walk is one cross-process cache build answered by that
/// window's own UI thread, so walking them one after another left every other
/// provider idle: a foreground application's three windows took three
/// providers' time back to back, and a `scope=all` sweep the sum of every
/// window on the desktop. The windows are walked on several threads instead,
/// each with its own UIA objects in its own apartment.
fn walk_scan_targets(
    ordered: &[&window::SnapshotWindow],
    use_dom: bool,
    collect_text: bool,
    deadline: Instant,
    grace: Duration,
    max_retries: u32,
) -> Result<Vec<(WalkWindowResult, bool)>, String> {
    let threads = std::thread::available_parallelism()
        .map_or(1, usize::from)
        .clamp(1, MAX_WALK_THREADS)
        .min(ordered.len());
    let targets: Vec<(isize, bool)> = ordered
        .iter()
        .map(|win| (win.handle, win.is_browser()))
        .collect();
    if threads <= 1 {
        uia::ensure_com_initialized()?;
        let walker = Walker::new(use_dom, collect_text)?;
        return Ok(targets
            .into_iter()
            .map(|target| walker.walk(target, deadline, grace, max_retries))
            .collect());
    }

    let next = AtomicUsize::new(0);
    let results: Vec<Mutex<Option<(WalkWindowResult, bool)>>> =
        targets.iter().map(|_| Mutex::new(None)).collect();
    let errors: Vec<String> = std::thread::scope(|scope| {
        let workers: Vec<_> = (0..threads)
            .map(|_| {
                scope.spawn(|| -> Result<(), String> {
                    let _com = uia::ComApartment::enter()?;
                    let walker = Walker::new(use_dom, collect_text)?;
                    loop {
                        let index = next.fetch_add(1, Ordering::Relaxed);
                        let Some(&target) = targets.get(index) else {
                            return Ok(());
                        };
                        let walked = walker.walk(target, deadline, grace, max_retries);
                        *results[index]
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner) = Some(walked);
                    }
                })
            })
            .collect();
        workers
            .into_iter()
            .filter_map(|worker| match worker.join() {
                Ok(Ok(())) => None,
                Ok(Err(error)) => Some(error),
                Err(_) => Some("a window walk panicked".to_string()),
            })
            .collect()
    });
    // A worker that could not set up UIA leaves its windows to the others; only
    // a capture where no worker could is an error.
    if errors.len() == threads {
        return Err(errors.into_iter().next().unwrap_or_default());
    }
    Ok(results
        .into_iter()
        .map(|slot| {
            slot.into_inner()
                .unwrap_or_else(PoisonError::into_inner)
                .unwrap_or_else(|| {
                    let error = "its reader stopped".to_string();
                    (WalkWindowResult::Failed(error), false)
                })
        })
        .collect())
}

fn bounded_retry_delay(now: Instant, deadline: Instant, requested: Duration) -> Option<Duration> {
    deadline
        .checked_duration_since(now)
        .filter(|remaining| !remaining.is_zero())
        .map(|remaining| remaining.min(requested))
}

/// Runs `uia::walk_window` with up to `max_retries` retries and exponential
/// backoff (0.5s, 1s, 2s — docs/SPEC.md "Snapshot 性能設計").
fn walk_window_with_retry(
    automation: &IUIAutomation,
    cache_request: &IUIAutomationCacheRequest,
    condition: &IUIAutomationCondition,
    hwnd: HWND,
    deadline: Instant,
    grace: Duration,
    max_retries: u32,
) -> WalkWindowResult {
    let mut attempt = 0;
    let mut last_error = None;
    loop {
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            return last_error.map_or(WalkWindowResult::DeadlineExceeded, WalkWindowResult::Failed);
        };
        if !window::is_responding(hwnd.0 as isize, remaining.max(MIN_RESPONSE_WAIT)) {
            return WalkWindowResult::Unresponsive;
        }
        let _ = uia::set_transaction_timeout(automation, remaining.max(grace));
        let error = match uia::walk_window(automation, cache_request, condition, hwnd) {
            Ok(result) => return WalkWindowResult::Success(result),
            Err(error) => error,
        };
        if error.code().0 as u32 == UIA_E_TIMEOUT {
            // Beyond the grace a longer timeout_ms would not help either.
            return if grace.is_zero() {
                WalkWindowResult::DeadlineExceeded
            } else {
                WalkWindowResult::Failed("it does not answer UI Automation".to_string())
            };
        }
        let delay = bounded_retry_delay(
            Instant::now(),
            deadline,
            Duration::from_millis(500 * (1u64 << attempt)),
        );
        match delay {
            Some(delay) if attempt < max_retries => std::thread::sleep(delay),
            _ => return WalkWindowResult::Failed(error.message()),
        }
        last_error = Some(error.message());
        attempt += 1;
    }
}

/// The action verb for a control behind another window: InvokeElement's
/// patterns still reach it, a coordinate click would hit the window in front.
const COVERED_ACTION: &str = "covered by another window";

/// What to print as an element's action. Being covered only matters to a tool
/// that clicks, which background mode does not.
fn action_verb(covered: bool, verb: &'static str, clicks_land: bool) -> &'static str {
    if covered && clicks_land {
        COVERED_ACTION
    } else {
        verb
    }
}

/// Whether a click at `node`'s center would land on a different window.
///
/// UI Automation reports a control behind another window as though it were
/// visible. The two halves of a packaged app's frame/core pair are one
/// surface, so neither covers the other.
fn is_covered(
    node: &state::ElementNode,
    owner: &window::SnapshotWindow,
    windows: &[window::SnapshotWindow],
) -> bool {
    let Some(hit) = window::root_window_at(node.center.0, node.center.1) else {
        return false;
    };
    if hit == owner.handle || hit == window::root_window(owner.handle) {
        return false;
    }
    !windows.iter().any(|candidate| {
        candidate.handle == hit && candidate.pid != owner.pid && same_application(owner, candidate)
    })
}

/// Whether a name carries something to read. Icon fonts (Segoe Fluent Icons,
/// MDL2 Assets) draw glyphs from the Private Use Area, and a text element
/// holding only such a glyph reads as `text ""`.
fn has_readable_text(name: &str) -> bool {
    name.chars()
        .any(|c| !c.is_whitespace() && !('\u{E000}'..='\u{F8FF}').contains(&c))
}

/// A name on one line: a multi-line name ("Ln 1,\n Col 5") would otherwise
/// break the tree it is printed in.
fn display_name(name: &str) -> String {
    name.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Longest field value printed on an element line.
const MAX_SHOWN_VALUE_CHARS: usize = 60;

/// What a control is set to and holds, as a suffix for its line.
fn setting(node: &state::ElementNode) -> String {
    let mut text = String::new();
    if !node.states.is_empty() {
        text += &format!(", state={}", node.states.join("+"));
    }
    let value = display_name(&node.value);
    // Many controls repeat their name as their value.
    if !value.is_empty() && value != display_name(&node.name) {
        let shown: String = value.chars().take(MAX_SHOWN_VALUE_CHARS).collect();
        let more = if shown.len() < value.len() { "…" } else { "" };
        text += &format!(", value=\"{shown}{more}\"");
    }
    text
}

fn format_tree_line(node: &state::ElementNode, action: &str) -> String {
    let actions = node
        .supported_actions
        .iter()
        .map(|action| action.name())
        .collect::<Vec<_>>()
        .join(",");
    let parent = node
        .parent_id
        .map_or_else(|| "none".to_string(), |id| id.to_string());
    // A control with no accessible name is reported as an anonymous button or
    // checkbox, which tells the caller nothing about which one it is — a file
    // list shows a column of identical `checkbox ""` rows. Its AutomationId
    // usually does say ("SelectionCheckbox", "CloseButton"), so fall back to
    // that. Only when the name is empty: for a named control the id is
    // redundant, and every line is one the caller has to read.
    let identity = if node.name.trim().is_empty() && !node.automation_id.trim().is_empty() {
        format!(", automation_id={}", node.automation_id)
    } else {
        String::new()
    };
    let identity = format!("{identity}{}", setting(node));
    format!(
        "({},{}) {} \"{}\"  [id={}, parent={}, actions={}{identity}, action: {action}]",
        node.center.0,
        node.center.1,
        node.control_type,
        display_name(&node.name),
        node.element_id,
        parent,
        actions
    )
}

/// How far apart two same-named controls can sit and still be the same thing
/// drawn twice. Measured against real pages, the stacked pairs land within a
/// few pixels of each other (a list item and the link inside it differ by 4).
const STACKED_NODE_TOLERANCE: i32 = 12;

/// Removes elements that repeat a name already claimed at effectively the same
/// place.
///
/// Web content routinely nests an interactive control inside a wrapper that
/// carries the same accessible name — a `listitem` holding a `hyperlink`, a
/// button inside its own group — and both satisfy the interactive filter. The
/// model then sees two ids for one visible control and can pick the wrapper,
/// which is not always the thing that responds to a click. Keep the first
/// occurrence, which is the outermost element in document order and the one
/// whose bounds the later duplicate sits inside.
///
/// Two same-named nodes of *different* control types merge when they are
/// merely close: that is the wrapper case — a `listitem` holding a
/// `hyperlink`, a button inside its own `group`. Two of the *same* type merge
/// only when they sit at essentially the same point, because a row of
/// same-typed controls sharing a name (a toolbar of `button`s labelled "More",
/// icons 16px apart) is a set of genuinely distinct targets, while a provider
/// reporting one control twice puts both copies on the identical pixel — which
/// Files' address bar and filename field both do.
///
/// Candidates are grouped by name rather than compared against everything kept
/// so far. The scan used to be quadratic, which a DOM capture makes expensive:
/// `use_dom=true` feeds this every text node on the page.
struct KeptNode {
    center: (i32, i32),
    control_type: String,
}

/// How far apart two nodes of the same type and name can sit and still be one
/// control the provider reported twice, rather than two adjacent controls.
const EXACT_DUPLICATE_TOLERANCE: i32 = 2;

fn dedupe_stacked_nodes(nodes: &mut Vec<state::ElementNode>) {
    // Keyed by name, so a candidate is only compared against the handful of
    // nodes sharing its name instead of everything kept so far.
    let mut kept: std::collections::HashMap<String, Vec<KeptNode>> =
        std::collections::HashMap::new();
    nodes.retain(|node| {
        let name = node.name.trim();
        if name.is_empty() {
            return true;
        }
        let (x, y) = node.center;
        let entries = kept.entry(name.to_string()).or_default();
        let duplicate = entries.iter().any(|kept| {
            let tolerance = if kept.control_type == node.control_type {
                EXACT_DUPLICATE_TOLERANCE
            } else {
                STACKED_NODE_TOLERANCE
            };
            (kept.center.0 - x).abs() <= tolerance && (kept.center.1 - y).abs() <= tolerance
        });
        if duplicate {
            return false;
        }
        entries.push(KeptNode {
            center: (x, y),
            control_type: node.control_type.clone(),
        });
        true
    });
}

/// The short report `find`, `role` and `summary` return instead of the desktop
/// tables and the full tree. Every element line costs the caller reading, so it
/// carries only what choosing an id needs.
struct Narrowing {
    find: Option<String>,
    role: Option<String>,
    summary: bool,
}

impl Narrowing {
    fn from_params(params: &SnapshotParams) -> Result<Option<Self>, String> {
        let summary = opt_bool(&params.summary, false)?;
        let lowered = |value: &Option<String>| value.as_ref().map(|v| v.to_lowercase());
        let (find, role) = (lowered(&params.find), lowered(&params.role));
        Ok(
            (summary || find.is_some() || role.is_some()).then_some(Self {
                find,
                role,
                summary,
            }),
        )
    }

    fn matches(&self, node: &state::ElementNode) -> bool {
        self.role
            .as_ref()
            .is_none_or(|role| node.control_type.to_lowercase() == *role)
            && self.find.as_ref().is_none_or(|text| {
                node.name.to_lowercase().contains(text)
                    || node.automation_id.to_lowercase().contains(text)
            })
    }

    /// `elements` pairs each node with whether another window covers it, and
    /// `windows` names the owner handles. Text has no id: it cannot be acted on.
    fn render(
        &self,
        windows: &[(isize, String)],
        elements: &[(&state::ElementNode, bool)],
    ) -> String {
        let matched: Vec<_> = elements
            .iter()
            .filter(|(node, _)| self.matches(node))
            .collect();
        let mut lines = vec![format!("Matches: {}", matched.len())];
        for (handle, name) in windows {
            let owned: Vec<_> = matched
                .iter()
                .filter(|(node, _)| node.owner_handle == *handle)
                .collect();
            if owned.is_empty() {
                continue;
            }
            lines.push(format!("window \"{name}\""));
            if self.summary {
                let mut counts = std::collections::BTreeMap::<&str, usize>::new();
                for (node, _) in &owned {
                    *counts.entry(node.control_type.as_str()).or_default() += 1;
                }
                lines.extend(
                    counts
                        .iter()
                        .map(|(control_type, count)| format!("  {control_type}: {count}")),
                );
                continue;
            }
            lines.extend(owned.iter().map(|(node, covered)| {
                let identity = if node.automation_id.trim().is_empty() {
                    String::new()
                } else {
                    format!(" #{}", node.automation_id)
                };
                let covered = if *covered { " [covered]" } else { "" };
                let id = if node.informative {
                    String::new()
                } else {
                    format!("id={} ", node.element_id)
                };
                let identity = format!("{identity}{}", setting(node));
                format!(
                    "  {id}{} \"{}\"{identity} ({},{}){covered}",
                    node.control_type,
                    display_name(&node.name),
                    node.center.0,
                    node.center.1
                )
            }));
        }
        lines.join("\n")
    }
}

fn format_informative_line(node: &state::ElementNode) -> String {
    format!(
        "({},{}) {} \"{}\"",
        node.center.0,
        node.center.1,
        node.control_type,
        display_name(&node.name)
    )
}

/// For each element, whether no other of its window has the same type,
/// automation id and name — which is what lets it be recognized again after
/// the application rebuilt its tree.
fn unique_identities(elements: &[uia::RawElement]) -> Vec<bool> {
    let identity =
        |el: &uia::RawElement| (el.control_type, el.automation_id.clone(), el.name.clone());
    let mut counts = std::collections::HashMap::<_, usize>::new();
    for element in elements {
        *counts.entry(identity(element)).or_default() += 1;
    }
    elements
        .iter()
        .map(|element| counts[&identity(element)] == 1)
        .collect()
}

/// A window's name for a message.
fn window_name(win: &window::SnapshotWindow) -> String {
    if win.title.is_empty() {
        win.class_name.clone()
    } else {
        win.title.clone()
    }
}

fn raw_to_node(
    el: &uia::RawElement,
    generation: u32,
    owner_handle: isize,
    element_index: usize,
    window_element_base: usize,
) -> Option<state::ElementNode> {
    let (left, top, right, bottom) = (el.rect.left, el.rect.top, el.rect.right, el.rect.bottom);
    if right <= left || bottom <= top {
        return None;
    }
    Some(state::ElementNode {
        element_id: state::element_id(generation, window_element_base + element_index),
        parent_id: el
            .parent_index
            .map(|index| state::element_id(generation, window_element_base + index)),
        owner_handle,
        runtime_id: el.runtime_id.clone(),
        automation_id: el.automation_id.clone(),
        supported_actions: el.supported_actions.clone(),
        name: el.name.clone(),
        control_type: uia::control_type_name(el.control_type),
        center: element_center(el, (left, top, right, bottom)),
        bounding_box: (left, top, right, bottom),
        has_focus: el.has_keyboard_focus,
        states: el.states.clone(),
        value: el.value.clone(),
        ..Default::default()
    })
}

/// The point to click for an element.
///
/// Prefers the provider's own clickable point, which is the only value that
/// accounts for non-rectangular and partly covered controls. It is accepted
/// only when it actually falls inside the element's bounds — some providers
/// report a stale or out-of-bounds point — and otherwise the geometric
/// center stands.
fn element_center(el: &uia::RawElement, bounds: (i32, i32, i32, i32)) -> (i32, i32) {
    let (left, top, right, bottom) = bounds;
    if let Some((x, y)) = el.clickable_point
        && x >= left
        && x < right
        && y >= top
        && y < bottom
    {
        return (x, y);
    }
    (left + (right - left) / 2, top + (bottom - top) / 2)
}

fn inside_rect(el: &uia::RawElement, bounds: &windows::Win32::Foundation::RECT) -> bool {
    el.rect.right > bounds.left
        && el.rect.left < bounds.right
        && el.rect.bottom > bounds.top
        && el.rect.top < bounds.bottom
}

fn rects_intersect(
    a: &windows::Win32::Foundation::RECT,
    b: &windows::Win32::Foundation::RECT,
) -> bool {
    a.right > b.left && a.left < b.right && a.bottom > b.top && a.top < b.bottom
}

fn clip_node_to_rect(
    mut node: state::ElementNode,
    region: Option<&windows::Win32::Foundation::RECT>,
) -> Option<state::ElementNode> {
    let Some(region) = region else {
        return Some(node);
    };
    let (left, top, right, bottom) = node.bounding_box;
    let left = left.max(region.left);
    let top = top.max(region.top);
    let right = right.min(region.right);
    let bottom = bottom.min(region.bottom);
    if right <= left || bottom <= top {
        return None;
    }
    node.bounding_box = (left, top, right, bottom);
    node.center = (left + (right - left) / 2, top + (bottom - top) / 2);
    Some(node)
}

/// Renders the `UI Tree:` box-drawing text: `desktop` root, one `window
/// "..."` child per window that contributed elements, each followed by its
/// interactive/scrollable element lines.
fn render_tree(window_trees: &[WindowTree]) -> String {
    if window_trees.is_empty() {
        return "No elements found.".to_string();
    }
    let mut lines = vec!["desktop".to_string()];
    let window_count = window_trees.len();
    for (i, tree) in window_trees.iter().enumerate() {
        let is_last_window = i == window_count - 1;
        let connector = if is_last_window {
            "\u{2514}\u{2500}\u{2500} "
        } else {
            "\u{251c}\u{2500}\u{2500} "
        };
        lines.push(format!("{connector}window \"{}\"", tree.name));
        let prefix = if is_last_window {
            "    "
        } else {
            "\u{2502}   "
        };
        let child_count = tree.children.len();
        for (j, child) in tree.children.iter().enumerate() {
            let child_connector = if j == child_count - 1 {
                "\u{2514}\u{2500}\u{2500} "
            } else {
                "\u{251c}\u{2500}\u{2500} "
            };
            lines.push(format!("{prefix}{child_connector}{child}"));
        }
    }
    lines.join("\n")
}

/// Renders a simple space-padded table (header, dashed rule, rows) —
/// structurally equivalent to the Python reference's `tabulate(tablefmt=
/// "simple")` output without pulling in a table-formatting dependency.
fn format_table(headers: &[&str], rows: &[Vec<String>]) -> String {
    let mut widths: Vec<usize> = headers.iter().map(|h| h.len()).collect();
    for row in rows {
        for (i, cell) in row.iter().enumerate() {
            if i < widths.len() {
                widths[i] = widths[i].max(cell.len());
            }
        }
    }
    let mut lines = Vec::with_capacity(rows.len() + 2);
    lines.push(
        headers
            .iter()
            .enumerate()
            .map(|(i, h)| format!("{:<width$}", h, width = widths[i]))
            .collect::<Vec<_>>()
            .join("  ")
            .trim_end()
            .to_string(),
    );
    lines.push(
        widths
            .iter()
            .map(|w| "-".repeat(*w))
            .collect::<Vec<_>>()
            .join("  "),
    );
    for row in rows {
        lines.push(
            row.iter()
                .enumerate()
                .map(|(i, c)| format!("{:<width$}", c, width = widths[i]))
                .collect::<Vec<_>>()
                .join("  ")
                .trim_end()
                .to_string(),
        );
    }
    lines.join("\n")
}

fn window_status(handle: isize) -> String {
    if window::is_minimized(handle) {
        "Minimized".to_string()
    } else if window::is_maximized(handle) {
        "Maximized".to_string()
    } else {
        "Normal".to_string()
    }
}

const WINDOW_TABLE_HEADERS: &[&str] = &["Name", "Depth", "Status", "Width", "Height", "Handle"];

fn window_table_row(window: &window::WindowInfo, depth: usize) -> Vec<String> {
    let status = window_status(window.handle);
    let (_, _, width, height) = window::get_window_rect(window.handle).unwrap_or((0, 0, 0, 0));
    vec![
        window.title.clone(),
        depth.to_string(),
        status,
        width.to_string(),
        height.to_string(),
        window.handle.to_string(),
    ]
}

fn focused_window_text(foreground: &Option<window::WindowInfo>) -> String {
    match foreground {
        None => "No active window found".to_string(),
        Some(w) => format_table(WINDOW_TABLE_HEADERS, &[window_table_row(w, 0)]),
    }
}

fn desktop_table(desktops: &[vdm::VirtualDesktop]) -> String {
    format_table(
        &["Name"],
        &desktops
            .iter()
            .map(|desktop| vec![desktop.name.clone()])
            .collect::<Vec<_>>(),
    )
}

// --- Annotated-screenshot drawing -----------------------------------------

fn hsv_to_rgb(hue: f64, saturation: f64, value: f64) -> image::Rgba<u8> {
    let c = value * saturation;
    let hh = (hue / 60.0) % 6.0;
    let x = c * (1.0 - (hh % 2.0 - 1.0).abs());
    let (r1, g1, b1) = match hh as i32 {
        0 => (c, x, 0.0),
        1 => (x, c, 0.0),
        2 => (0.0, c, x),
        3 => (0.0, x, c),
        4 => (x, 0.0, c),
        _ => (c, 0.0, x),
    };
    let m = value - c;
    image::Rgba([
        ((r1 + m) * 255.0).round() as u8,
        ((g1 + m) * 255.0).round() as u8,
        ((b1 + m) * 255.0).round() as u8,
        255,
    ])
}

/// A distinct, deterministic color per element index (golden-angle hue
/// spacing keeps adjacent indices visually distinguishable).
fn index_color(index: usize) -> image::Rgba<u8> {
    let hue = (index as f64 * 137.508) % 360.0;
    hsv_to_rgb(hue, 0.65, 0.95)
}

fn put_pixel_checked(image: &mut image::RgbaImage, x: i32, y: i32, color: image::Rgba<u8>) {
    if x >= 0 && y >= 0 && (x as u32) < image.width() && (y as u32) < image.height() {
        image.put_pixel(x as u32, y as u32, color);
    }
}

fn draw_rect_outline(
    image: &mut image::RgbaImage,
    x1: i32,
    y1: i32,
    x2: i32,
    y2: i32,
    color: image::Rgba<u8>,
    thickness: i32,
) {
    for t in 0..thickness {
        for x in x1..x2 {
            put_pixel_checked(image, x, y1 + t, color);
            put_pixel_checked(image, x, y2 - 1 - t, color);
        }
        for y in y1..y2 {
            put_pixel_checked(image, x1 + t, y, color);
            put_pixel_checked(image, x2 - 1 - t, y, color);
        }
    }
}

/// 3x5 bitmap digits (no embedded font needed — SPEC allows a simple
/// bitmap/box readout for element numbers). Each row's low 3 bits are
/// pixels, MSB-first (left column = bit 2).
const DIGIT_FONT: [[u8; 5]; 10] = [
    [0b111, 0b101, 0b101, 0b101, 0b111], // 0
    [0b010, 0b110, 0b010, 0b010, 0b111], // 1
    [0b111, 0b001, 0b111, 0b100, 0b111], // 2
    [0b111, 0b001, 0b111, 0b001, 0b111], // 3
    [0b101, 0b101, 0b111, 0b001, 0b001], // 4
    [0b111, 0b100, 0b111, 0b001, 0b111], // 5
    [0b111, 0b100, 0b111, 0b101, 0b111], // 6
    [0b111, 0b001, 0b001, 0b001, 0b001], // 7
    [0b111, 0b101, 0b111, 0b101, 0b111], // 8
    [0b111, 0b101, 0b111, 0b001, 0b111], // 9
];

const DIGIT_SCALE: i32 = 2;

fn digit_width() -> i32 {
    3 * DIGIT_SCALE + 1
}

fn digit_height() -> i32 {
    5 * DIGIT_SCALE
}

fn draw_digit(image: &mut image::RgbaImage, x: i32, y: i32, digit: usize, color: image::Rgba<u8>) {
    for (row_idx, row) in DIGIT_FONT[digit].iter().enumerate() {
        for col in 0..3 {
            if row & (1 << (2 - col)) != 0 {
                for dy in 0..DIGIT_SCALE {
                    for dx in 0..DIGIT_SCALE {
                        put_pixel_checked(
                            image,
                            x + col * DIGIT_SCALE + dx,
                            y + row_idx as i32 * DIGIT_SCALE + dy,
                            color,
                        );
                    }
                }
            }
        }
    }
}

/// Draws a filled label rectangle with `index`'s digits in white at `(x, y)`
/// (top-left corner).
fn draw_label(image: &mut image::RgbaImage, x: i32, y: i32, index: usize, color: image::Rgba<u8>) {
    let digits: Vec<usize> = index
        .to_string()
        .chars()
        .filter_map(|c| c.to_digit(10))
        .map(|d| d as usize)
        .collect();
    let width = digit_width() * digits.len() as i32 + 2;
    let height = digit_height() + 2;
    for dy in 0..height {
        for dx in 0..width {
            put_pixel_checked(image, x + dx, y + dy, color);
        }
    }
    let white = image::Rgba([255, 255, 255, 255]);
    for (i, digit) in digits.iter().enumerate() {
        draw_digit(
            image,
            x + 1 + i as i32 * digit_width(),
            y + 1,
            *digit,
            white,
        );
    }
}

/// Draws a numbered bounding box for each `interactive_nodes` entry
/// (scrollable nodes are not drawn — they have no visual box in the Python
/// reference either, only `label` addressability).
fn draw_annotations(
    image: &mut image::RgbaImage,
    nodes: &[state::ElementNode],
    skips: &[bool],
    capture_left: i32,
    capture_top: i32,
    scale: f64,
) {
    for (index, node) in nodes.iter().enumerate() {
        if skips.get(index).copied().unwrap_or(false) {
            continue;
        }
        let (left, top, right, bottom) = node.bounding_box;
        let x1 = (((left - capture_left) as f64) * scale).round() as i32;
        let y1 = (((top - capture_top) as f64) * scale).round() as i32;
        let x2 = (((right - capture_left) as f64) * scale).round() as i32;
        let y2 = (((bottom - capture_top) as f64) * scale).round() as i32;
        if x2 <= x1 || y2 <= y1 {
            continue;
        }
        let color = index_color(index);
        draw_rect_outline(image, x1, y1, x2, y2, color, 2);
        let label_y = if y1 - digit_height() - 3 >= 0 {
            y1 - digit_height() - 3
        } else {
            y2 + 2
        };
        draw_label(image, x1, label_y, index, color);
    }
}

// --- Capture ---------------------------------------------------------------

/// Runs the full capture: window enumeration, the UIA tree walk (if
/// `use_ui_tree`), the screenshot + annotation (if `use_vision`), and
/// assembles the response text. Returns a caller-facing error message (not
/// yet wrapped with "Error capturing desktop state: ...").
pub fn capture(params: &SnapshotParams) -> Result<SnapshotResult, String> {
    capture_inner(params, true, None)
}

/// Validate caller input separately from failures reading a live desktop.
pub fn validate_params(params: &SnapshotParams) -> Result<(), String> {
    ScanOptions::resolve(params.scope, params.window.clone(), params.timeout_ms)?;
    opt_bool(&params.use_vision, false)?;
    opt_bool(&params.use_annotation, true)?;
    let narrowed =
        opt_bool(&params.summary, false)? || params.find.is_some() || params.role.is_some();
    if narrowed && !opt_bool(&params.use_ui_tree, true)? {
        return Err("find, role and summary require use_ui_tree=true".to_string());
    }
    let use_dom = opt_bool(&params.use_dom, false)?;
    let use_ui_tree = opt_bool(&params.use_ui_tree, true)?;
    if use_dom && !use_ui_tree {
        return Err("use_dom=true requires use_ui_tree=true".to_string());
    }
    if let Some(indices) = &params.display {
        let indices = indices.clone().into_list()?;
        if let Some(index) = indices.iter().find(|&&index| index < 0) {
            return Err(format!("Invalid display index {index}"));
        }
    }
    Ok(())
}

/// A capture for a caller that reads the element lists rather than the
/// rendered response — `WaitFor`, polling several times a second. Skips the
/// table, tree and desktop-listing formatting, which that caller discards.
pub fn capture_for_polling(params: &SnapshotParams) -> Result<SnapshotResult, String> {
    capture_inner(params, false, None)
}

/// A polling capture of the application owning the top-level window `handle`,
/// for a tool reading back the effect of acting on it. Reads the page or the
/// whole browser like the last Snapshot did, so the two can be compared.
pub(crate) fn capture_window_for_polling(handle: isize) -> Result<SnapshotResult, String> {
    let use_dom = state::last_used_dom();
    let params = SnapshotParams {
        use_dom: Some(BoolOrString::Bool(use_dom)),
        ..Default::default()
    };
    capture_inner(&params, false, Some(handle))
}

fn capture_inner(
    params: &SnapshotParams,
    needs_text: bool,
    handle: Option<isize>,
) -> Result<SnapshotResult, String> {
    let generation = state::next_generation();
    let mut scan_options =
        ScanOptions::resolve(params.scope, params.window.clone(), params.timeout_ms)?;
    scan_options.handle = handle;
    let use_vision = opt_bool(&params.use_vision, false)?;
    let use_dom = opt_bool(&params.use_dom, false)?;
    let use_annotation = opt_bool(&params.use_annotation, true)?;
    let use_ui_tree = opt_bool(&params.use_ui_tree, true)?;
    if use_dom && !use_ui_tree {
        return Err("use_dom=true requires use_ui_tree=true".to_string());
    }
    let display_indices: Option<Vec<usize>> = match &params.display {
        None => None,
        Some(list) => {
            let raw = list.clone().into_list()?;
            if let Some(index) = raw.iter().find(|index| **index < 0) {
                return Err(format!("Invalid display index {index}"));
            }
            Some(raw.into_iter().map(|v| v as usize).collect())
        }
    };
    let selected_rect = display_indices
        .as_ref()
        .map(|indices| display::get_display_union_rect(indices))
        .transpose()?;

    let profile = screenshot::profiling_enabled();
    let total_start = Instant::now();

    // --- Window enumeration ---
    // One `EnumWindows` pass feeds both the UIA walk and the response table:
    // the table list is a filtered view of the scan list (see
    // `window::windows_for_table`), so enumerating twice only duplicated work.
    let window_start = Instant::now();
    let foreground = window::foreground_window();
    // Waiting for a just-activated window to appear only matters for the UIA
    // walk; a screenshot-only capture takes the list as it stands.
    let walk_windows = if use_ui_tree {
        enumerate_scan_windows(foreground.as_ref())
    } else {
        window::list_snapshot_windows()
    };
    let table_windows = window::windows_for_table(&walk_windows);
    let window_ms = window_start.elapsed().as_secs_f64() * 1000.0;

    // --- UIA tree walk ---
    let uia_start = Instant::now();
    let mut interactive_nodes: Vec<state::ElementNode> = Vec::new();
    // Parallel to `interactive_nodes`: covered controls keep their label but
    // get no box, which would otherwise be drawn over the window in front.
    let mut annotation_skips: Vec<bool> = Vec::new();
    let mut scrollable_nodes: Vec<state::ElementNode> = Vec::new();
    let mut informative_nodes: Vec<state::ElementNode> = Vec::new();
    let mut value_text: Vec<(isize, String)> = Vec::new();
    let mut dom_found = false;
    let mut dom_scroll_percent = 0.0;
    let mut window_trees: Vec<WindowTree> = Vec::new();
    // What the narrowed report needs beyond the node lists.
    let mut narrowed_windows: Vec<(isize, String)> = Vec::new();
    let mut narrowed_covered = std::collections::HashSet::<u64>::new();
    let mut uia_truncated = false;
    let mut ia2_truncated = false;
    // Set when a window's own scan carried the capture past `timeout_ms`.
    let mut overran_budget = false;
    let mut window_element_base = 0usize;
    // Windows that answered the scan with nothing because this process is not
    // allowed to see into them.
    let mut blocked_windows: Vec<String> = Vec::new();
    // A browser that stopped drawing its page because nothing of it is visible.
    let mut hidden_page: Option<String> = None;
    let mut unresponsive_windows: Vec<String> = Vec::new();
    let mut unreadable_windows: Vec<String> = Vec::new();

    if use_ui_tree && !walk_windows.is_empty() {
        // A whole-desktop sweep is a "which window do I want" question, and
        // collecting every window's text for it nearly doubles the scan. The
        // foreground capture that follows picks the text up.
        let collect_text = scan_options.scope != SnapshotScope::All;
        let ordered = select_scan_targets(&scan_options, foreground.as_ref(), &walk_windows)?;

        let deadline = Instant::now() + scan_options.timeout;
        let max_retries = if scan_options.scope == SnapshotScope::All {
            0
        } else {
            3
        };
        let grace = if scan_options.scope == SnapshotScope::All {
            Duration::ZERO
        } else {
            SINGLE_WINDOW_GRACE
        };
        let walks = walk_scan_targets(
            &ordered,
            use_dom,
            collect_text,
            deadline,
            grace,
            max_retries,
        )?;
        for (window_index, (win, (walk, finished_late))) in
            ordered.into_iter().zip(walks).enumerate()
        {
            let hwnd = HWND(win.handle as *mut _);
            let (root_raw, elements) = match walk {
                WalkWindowResult::Success(result) => result,
                // A window can close while it is being read.
                WalkWindowResult::Failed(error) => {
                    if window::exists(win.handle) {
                        unreadable_windows.push(format!("{} ({error})", window_name(win)));
                    }
                    continue;
                }
                WalkWindowResult::Unresponsive => {
                    if window::exists(win.handle) {
                        unresponsive_windows.push(window_name(win));
                    }
                    continue;
                }
                // Windows are read in parallel, so later ones may have made it.
                WalkWindowResult::DeadlineExceeded => {
                    uia_truncated = true;
                    continue;
                }
            };
            // The deadline is checked before each window, not during one, so a
            // single slow provider can carry the scan well past `timeout_ms`
            // and still return a complete tree — measured at 4.9s against the
            // 2s default for `msinfo32`. Interrupting the walk would hand back
            // a half-built tree that looks whole, so the scan is left to
            // finish and the overrun is reported instead.
            if finished_late {
                overran_budget = true;
            }

            let window_label = if !win.title.is_empty() {
                win.title.clone()
            } else if !root_raw.name.is_empty() {
                root_raw.name.clone()
            } else {
                win.class_name.clone()
            };
            if window_label.trim().contains("Overlay") {
                continue;
            }
            // An elevated window looks much like an empty one through UI
            // Automation: the provider answers, and reports its title bar and
            // nothing else. Saying which it was is the difference between a
            // caller retrying forever and one that knows to restart the
            // server elevated.
            // "Nothing usable" means no control to act on and no text to read.
            // A window showing only a message still has something to report,
            // so text counts — but the window and title-bar elements do not:
            // they are the frame, and they are exactly what an elevated
            // window exposes when its contents are hidden.
            let nothing_usable = elements.iter().all(|el| {
                let is_frame = el.control_type == uia::WINDOW_CONTROL_TYPE
                    || el.control_type == uia::TITLE_BAR_CONTROL_TYPE;
                is_frame
                    || (!uia::INTERACTIVE_CONTROL_TYPES.contains(&el.control_type)
                        && !el.is_scrollable
                        && el.name.trim().is_empty())
            });
            if nothing_usable {
                if !crate::win::is_elevated() && crate::win::runs_at_higher_integrity(win.pid) {
                    blocked_windows.push(window_label);
                }
                continue;
            }

            // A window that has put up a modal dialog disables itself, and
            // every click on it is discarded. UI Automation does not pass that
            // on — the disabled window's controls keep reporting
            // `IsEnabled = true` — so the capture would keep offering buttons
            // that do nothing. Its text is still worth reading, so this only
            // moves the controls out of the actionable list.
            let window_accepts_input = window::is_enabled(win.handle);

            let mut local_interactive: Vec<state::ElementNode> = Vec::new();
            let mut local_scrollable: Vec<state::ElementNode> = Vec::new();
            let mut local_informative: Vec<state::ElementNode> = Vec::new();
            let mut local_values: Vec<(isize, String)> = Vec::new();

            // A provider can report bounds that extend past its own window
            // (stale layout, or a control scrolled out of view). Clipping each
            // node to the owner window keeps every center inside the window
            // that will receive the click.
            let owner_bounds = window::get_window_rect(win.handle).map(|(x, y, width, height)| {
                windows::Win32::Foundation::RECT {
                    left: x,
                    top: y,
                    right: x + width,
                    bottom: y + height,
                }
            });

            let element_count = elements.len();
            let page_missing = elements.iter().any(|el| el.name == CHROMIUM_PAGE_HOST)
                && !elements
                    .iter()
                    .any(|el| el.control_type == uia::DOCUMENT_CONTROL_TYPE);
            let unique = unique_identities(&elements);
            // Every Chromium-family renderer (Chrome, Edge, and the Electron
            // shells built on them) and Firefox expose the page as a Document
            // element. An earlier `automation_id == "RootWebArea"` probe never
            // matched: Chromium does not surface that name through UI
            // Automation, so the DOM branch found no root and dropped the
            // window's elements entirely.
            let owner_process = window::ProcessIdentity::of_window(win.handle);
            let dom_root = if use_dom && win.is_browser() {
                elements
                    .iter()
                    .enumerate()
                    .filter(|(_, el)| el.control_type == uia::DOCUMENT_CONTROL_TYPE)
                    // Chromium exposes a legacy accessibility bridge — a
                    // `Chrome_WidgetWin_1` pane holding an empty Document that
                    // reports full-window bounds. Electron shells surface that
                    // bridge alongside the real page, and taking the first
                    // Document found the empty one, whose bounds then filtered
                    // every actual element away. Choose the Document that
                    // actually contains elements.
                    .max_by_key(|(index, el)| {
                        elements
                            .iter()
                            .skip(*index)
                            .filter(|child| inside_rect(child, &el.rect))
                            .count()
                    })
                    .map(|(index, _)| index)
            } else {
                None
            };
            // A Document that contributes nothing must not blank the window:
            // fall back to the plain element set rather than reporting an
            // empty tree.
            let dom_root = dom_root.filter(|index| {
                let bounds = elements[*index].rect;
                elements
                    .iter()
                    .skip(*index)
                    .any(|el| inside_rect(el, &bounds) && !el.is_offscreen)
            });
            let dom_bounds = dom_root.map(|index| elements[index].rect);
            if dom_root.is_some()
                && dom_bounds.as_ref().is_some_and(|bounds| {
                    selected_rect
                        .as_ref()
                        .is_none_or(|region| rects_intersect(bounds, region))
                })
            {
                dom_found = true;
                if let Some(index) = dom_root {
                    dom_scroll_percent = elements[index].vertical_scroll_percent;
                }
            }

            for (element_index, el) in elements.into_iter().enumerate() {
                if let (Some(root_index), Some(bounds)) = (dom_root, dom_bounds) {
                    if element_index < root_index || !inside_rect(&el, &bounds) {
                        continue;
                    }
                } else if use_dom && win.is_firefox() {
                    // IAccessible2 supplies the page below.
                    continue;
                }
                if el.control_type == uia::WINDOW_CONTROL_TYPE {
                    // Nested modal dialog: discard everything accumulated
                    // for this window so far (docs/SPEC.md §6 item 4).
                    if el.is_modal {
                        local_interactive.clear();
                        local_scrollable.clear();
                        local_informative.clear();
                        local_values.clear();
                    }
                    continue;
                }
                if !el.is_offscreen && !el.value.trim().is_empty() {
                    local_values.push((win.handle, el.value.clone()));
                }
                let Some(node) = raw_to_node(
                    &el,
                    generation,
                    win.handle,
                    element_index,
                    window_element_base,
                )
                .map(|node| state::ElementNode {
                    unique: unique[element_index],
                    owner_process: Some(owner_process),
                    ..node
                })
                .and_then(|node| clip_node_to_rect(node, selected_rect.as_ref()))
                .and_then(|node| clip_node_to_rect(node, owner_bounds.as_ref())) else {
                    continue;
                };
                let is_interactive_type = uia::INTERACTIVE_CONTROL_TYPES.contains(&el.control_type);
                if is_interactive_type && el.is_enabled && window_accepts_input && !el.is_offscreen
                {
                    local_interactive.push(node);
                } else if el.is_scrollable && !el.is_offscreen {
                    local_scrollable.push(node);
                } else if (collect_text || dom_root.is_some())
                    && !el.is_offscreen
                    && !el.name.trim().is_empty()
                {
                    let node = state::ElementNode {
                        informative: true,
                        ..node
                    };
                    // Text the window is showing: a calculator's result, a
                    // dialog's message, a status line. This used to be
                    // gated on `dom_root.is_some()`, so it only ever
                    // applied to browser pages — every ordinary desktop app
                    // reported its buttons and none of its readable state.
                    local_informative.push(node);
                }
            }

            if use_dom
                && win.is_firefox()
                && dom_root.is_none()
                && let Ok(ia2_result) = ia2::walk_firefox_with_deadline(hwnd, deadline)
            {
                ia2_truncated |= ia2_result.truncated;
                if ia2_result.dom_bounds.as_ref().is_some_and(|bounds| {
                    selected_rect
                        .as_ref()
                        .is_none_or(|region| rects_intersect(bounds, region))
                }) {
                    dom_found = true;
                    for element in ia2_result.elements {
                        if element.offscreen
                            || element.rect.right <= element.rect.left
                            || element.rect.bottom <= element.rect.top
                        {
                            continue;
                        }
                        let node = state::ElementNode {
                            element_id: 0,
                            parent_id: None,
                            owner_handle: win.handle,
                            runtime_id: Vec::new(),
                            automation_id: String::new(),
                            supported_actions: Vec::new(),
                            name: element.name,
                            control_type: element.control_type,
                            center: (
                                element.rect.left + (element.rect.right - element.rect.left) / 2,
                                element.rect.top + (element.rect.bottom - element.rect.top) / 2,
                            ),
                            bounding_box: (
                                element.rect.left,
                                element.rect.top,
                                element.rect.right,
                                element.rect.bottom,
                            ),
                            has_focus: element.focused,
                            ..Default::default()
                        };
                        let Some(node) = clip_node_to_rect(node, selected_rect.as_ref()) else {
                            continue;
                        };
                        if element.interactive && element.enabled {
                            local_interactive.push(node);
                        } else {
                            local_informative.push(state::ElementNode {
                                informative: true,
                                ..node
                            });
                        }
                    }
                }
            }

            dedupe_stacked_nodes(&mut local_interactive);
            local_informative.retain(|node| has_readable_text(&node.name));
            dedupe_stacked_nodes(&mut local_informative);
            // Scrollable regions nest the same way interactive controls do —
            // Chromium stacks a legacy-bridge pane and its document at one
            // point — and an unnamed scroll region gives the model nothing to
            // aim at that its parent does not already offer.
            local_scrollable.retain(|node| !node.name.trim().is_empty());
            dedupe_stacked_nodes(&mut local_scrollable);

            let covered = |node: &state::ElementNode| is_covered(node, win, &walk_windows);
            let interactive_covered: Vec<bool> = local_interactive.iter().map(covered).collect();
            let informative_covered: Vec<bool> = local_informative.iter().map(covered).collect();
            let scrollable_covered: Vec<bool> = local_scrollable.iter().map(covered).collect();
            // Another window of the same application that sits entirely behind
            // the one asked about — a second Notepad window — only adds
            // controls the caller cannot reach. A whole-desktop sweep keeps
            // it: there the point is discovering what exists. So does a
            // dialog, which belongs to the window asked about.
            let entirely_covered = interactive_covered
                .iter()
                .chain(&informative_covered)
                .chain(&scrollable_covered)
                .all(|covered| *covered);
            if page_missing && entirely_covered && window_index == 0 {
                hidden_page = Some(window_label.clone());
            }
            if window_index > 0
                && scan_options.scope != SnapshotScope::All
                && entirely_covered
                && !window::is_owned(win.handle)
            {
                window_element_base += element_count;
                continue;
            }

            let narrowed_name = window_label.clone();
            if !local_interactive.is_empty()
                || !local_scrollable.is_empty()
                || !local_informative.is_empty()
            {
                let clicks_land = crate::background::reason().is_none();
                let mut children = Vec::with_capacity(
                    local_interactive.len() + local_scrollable.len() + local_informative.len(),
                );
                children.extend(local_interactive.iter().zip(&interactive_covered).map(
                    |(n, covered)| format_tree_line(n, action_verb(*covered, "click", clicks_land)),
                ));
                children.extend(local_informative.iter().zip(&informative_covered).map(
                    |(n, covered)| {
                        let line = format_informative_line(n);
                        if *covered && clicks_land {
                            format!("{line}  [{COVERED_ACTION}]")
                        } else {
                            line
                        }
                    },
                ));
                children.extend(local_scrollable.iter().zip(&scrollable_covered).map(
                    |(n, covered)| {
                        format_tree_line(n, action_verb(*covered, "scroll", clicks_land))
                    },
                ));
                window_trees.push(WindowTree {
                    name: window_label,
                    children,
                });
            }

            narrowed_windows.push((win.handle, narrowed_name));
            narrowed_covered.extend(
                local_interactive
                    .iter()
                    .zip(&interactive_covered)
                    .chain(local_scrollable.iter().zip(&scrollable_covered))
                    .chain(local_informative.iter().zip(&informative_covered))
                    .filter(|(_, covered)| **covered)
                    .map(|(node, _)| node.element_id),
            );

            interactive_nodes.extend(local_interactive);
            annotation_skips.extend(interactive_covered);
            scrollable_nodes.extend(local_scrollable);
            informative_nodes.extend(local_informative);
            value_text.extend(local_values);
            window_element_base += element_count;
        }
    }
    let uia_ms = uia_start.elapsed().as_secs_f64() * 1000.0;

    blocked_windows.sort();
    blocked_windows.dedup();
    let complete = use_ui_tree
        && !uia_truncated
        && !ia2_truncated
        && blocked_windows.is_empty()
        && hidden_page.is_none()
        && unresponsive_windows.is_empty()
        && unreadable_windows.is_empty();
    let timeout_ms = scan_options.timeout.as_millis();
    let mut scan_notes = String::new();
    if uia_truncated {
        scan_notes += &format!("\nUI Tree Scan: truncated at timeout_ms={timeout_ms}");
    }
    if ia2_truncated {
        scan_notes += "\nFirefox DOM Scan: truncated at the deadline, 5000 visits, or depth 128.";
    }
    if overran_budget && !uia_truncated {
        scan_notes += &format!(
            "\nUI Tree Scan: completed in longer than timeout_ms={timeout_ms} — one window's \
             provider was slower than the budget. The tree is complete; raise timeout_ms to \
             stop this being surprising."
        );
    }
    if let Some(name) = &hidden_page {
        scan_notes += &format!(
            "\nNo page content: {name} is completely covered, and Chromium browsers hide their \
             page then. Uncover part of it, or launch the browser with \
             --disable-features=CalculateNativeWinOcclusion."
        );
    }
    if !unresponsive_windows.is_empty() {
        scan_notes += &format!(
            "\nNot responding (skipped): {}",
            unresponsive_windows.join(", ")
        );
    }
    if !unreadable_windows.is_empty() {
        scan_notes += &format!("\nCould not be read: {}", unreadable_windows.join(", "));
    }
    if !blocked_windows.is_empty() {
        scan_notes += &format!(
            "\nElevated windows (not readable from this session): {}. Their contents are hidden \
             by Windows UI privilege isolation; restart the server elevated to inspect them.",
            blocked_windows.join(", ")
        );
    }

    // --- Screenshot + annotation (only when use_vision) ---
    let image_start = Instant::now();
    let mut png_bytes: Option<Vec<u8>> = None;
    let mut screenshot_size_line: Option<String> = None;
    let mut backend_name: Option<&'static str> = None;
    let mut blank_capture = false;
    let mut region_text: Option<(String, String)> = None;
    let mut image_capture_ms = 0.0;
    let mut image_resize_ms = 0.0;
    let mut image_encode_ms = 0.0;

    if use_vision {
        let (capture_rect, region) = match &display_indices {
            None => (capture::virtual_screen_rect(), None),
            Some(indices) => {
                let rect = selected_rect.expect("selected display rectangle validated above");
                let csv = indices
                    .iter()
                    .map(|i| i.to_string())
                    .collect::<Vec<_>>()
                    .join(",");
                let region_str = format!(
                    "({},{},{},{})",
                    rect.left, rect.top, rect.right, rect.bottom
                );
                (rect, Some((csv, region_str)))
            }
        };
        region_text = region;

        let capture_start = Instant::now();
        let backend = capture::resolve_backend();
        let (captured, backend) = capture::capture_rect_with_backend(capture_rect, backend)?;
        image_capture_ms = capture_start.elapsed().as_secs_f64() * 1000.0;
        backend_name = Some(backend.name());
        blank_capture = capture::is_blank(&captured);

        let orig_width = captured.width();
        let orig_height = captured.height();
        let user_scale = screenshot::resolve_scale();
        let scale = screenshot::combined_scale(orig_width, orig_height, user_scale);

        let resize_start = Instant::now();
        let mut image = if scale != 1.0 {
            let (w, h) = screenshot::scaled_size(orig_width, orig_height, scale);
            screenshot::resize_lanczos3(&captured, w.max(1), h.max(1))?
        } else {
            captured
        };
        image_resize_ms = resize_start.elapsed().as_secs_f64() * 1000.0;

        if use_annotation {
            draw_annotations(
                &mut image,
                &interactive_nodes,
                &annotation_skips,
                capture_rect.left,
                capture_rect.top,
                scale,
            );
        }

        if let (Some(w), Some(h)) = (params.width_reference_line, params.height_reference_line) {
            screenshot::draw_grid_lines(&mut image, w, h);
        }

        let encode_start = Instant::now();
        png_bytes = Some(screenshot::encode_png(&image)?);
        image_encode_ms = encode_start.elapsed().as_secs_f64() * 1000.0;

        screenshot_size_line = Some(if scale < 1.0 {
            let coord_scale = (1.0 / scale * 1_000_000.0).round() / 1_000_000.0;
            format!(
                "Screenshot Original Size: ({orig_width},{orig_height})\n{}\n{}",
                screenshot::coordinate_scale_text(coord_scale),
                screenshot::coordinate_transform_text(
                    coord_scale,
                    capture_rect.left,
                    capture_rect.top
                )
            )
        } else {
            let size = format!("Screenshot Size: ({},{})", image.width(), image.height());
            if capture_rect.left != 0 || capture_rect.top != 0 {
                format!(
                    "{size}\n{}",
                    screenshot::coordinate_transform_text(1.0, capture_rect.left, capture_rect.top)
                )
            } else {
                size
            }
        });
    }
    let image_ms = image_start.elapsed().as_secs_f64() * 1000.0;

    let narrowing = Narrowing::from_params(params)?;
    // --- Response text assembly ---
    // `WaitFor` polls this several times a second and reads only the node
    // lists and window titles, never the rendered text. Building the tables,
    // the UI tree and the virtual-desktop listing for it re-did that work on
    // every poll for output nobody read.
    if !needs_text {
        return Ok(SnapshotResult {
            generation,
            text: String::new(),
            png_bytes,
            interactive_nodes,
            scrollable_nodes,
            informative_nodes,
            value_text,
            use_dom,
            dom_found,
            dom_scroll_percent,
            focused_window_title: foreground.as_ref().map(|w| w.title.clone()),
            complete,
            window_titles: table_windows
                .iter()
                .map(|w| w.title.clone())
                .chain(foreground.as_ref().map(|w| w.title.clone()))
                .collect(),
        });
    }

    if let Some(narrowing) = narrowing {
        let elements: Vec<_> = interactive_nodes
            .iter()
            .chain(&scrollable_nodes)
            .chain(&informative_nodes)
            .map(|node| (node, narrowed_covered.contains(&node.element_id)))
            .collect();
        let text = narrowing.render(&narrowed_windows, &elements) + &scan_notes;
        return Ok(SnapshotResult {
            generation,
            text,
            png_bytes,
            interactive_nodes,
            scrollable_nodes,
            informative_nodes,
            value_text,
            use_dom,
            dom_found,
            dom_scroll_percent,
            focused_window_title: foreground.as_ref().map(|w| w.title.clone()),
            window_titles: table_windows.iter().map(|w| w.title.clone()).collect(),
            complete,
        });
    }

    let (cx, cy) = screenshot::cursor_position();
    let mut text = format!("Cursor Position: ({cx}, {cy})\n");

    if let Some(line) = &screenshot_size_line {
        text += line;
        text += "\n";
    }

    let displays = display::get_displays();
    if !displays.is_empty() {
        text += &format!(
            "Visible Displays: {}\n",
            screenshot::display_list_text(&displays)
        );
    }

    if let Some((csv, region)) = &region_text {
        text += &format!("Selected Displays: {csv}\n");
        text += &format!("Screenshot Region: {region}\n");
        text += "Coordinate Space: Virtual desktop coordinates\n";
    }
    if let Some(name) = backend_name {
        text += &format!("Screenshot Backend: {name}\n");
    }
    if blank_capture {
        text += screenshot::BLANK_CAPTURE_WARNING;
    }

    let desktops = vdm::desktops();
    let active_desktops: Vec<_> = desktops
        .iter()
        .filter(|desktop| desktop.active)
        .cloned()
        .collect();
    text += "\nActive Desktop:\n";
    text += &desktop_table(&active_desktops);
    text += "\n\nAll Desktops:\n";
    text += &desktop_table(&desktops);

    let focused_window_title = foreground.as_ref().map(|w| w.title.clone());
    text += "\n\nFocused Window:\n";
    text += &focused_window_text(&foreground);
    text += "\n\nOpened Windows:\n";

    let mut window_titles = Vec::new();
    let opened_rows: Vec<Vec<String>> = table_windows
        .iter()
        .filter(|w| foreground.as_ref().map(|f| f.handle) != Some(w.handle))
        .filter(|w| {
            selected_rect.as_ref().is_none_or(|region| {
                window::get_window_rect(w.handle).is_some_and(|(x, y, width, height)| {
                    rects_intersect(
                        &windows::Win32::Foundation::RECT {
                            left: x,
                            top: y,
                            right: x + width,
                            bottom: y + height,
                        },
                        region,
                    )
                })
            })
        })
        .enumerate()
        .map(|(i, w)| {
            window_titles.push(w.title.clone());
            window_table_row(w, i)
        })
        .collect();
    if opened_rows.is_empty() {
        text += "No windows found";
    } else {
        text += &format_table(WINDOW_TABLE_HEADERS, &opened_rows);
    }
    if let Some(title) = &focused_window_title {
        window_titles.push(title.clone());
    }

    if use_ui_tree {
        text += "\n\nUI Tree:\n";
        text += &render_tree(&window_trees);
        text += &scan_notes;
    } else {
        text += "\n\nUI Tree: Skipped for fast screenshot-only capture. Call Snapshot when you need interactive or scrollable elements.\n";
    }

    if profile {
        eprintln!(
            "Snapshot tool profile: window_enum_ms={window_ms:.1} uia_scan_ms={uia_ms:.1} image_ms={image_ms:.1} capture_ms={image_capture_ms:.1} resize_ms={image_resize_ms:.1} encode_ms={image_encode_ms:.1} total_ms={:.1}",
            total_start.elapsed().as_secs_f64() * 1000.0
        );
    }

    Ok(SnapshotResult {
        generation,
        text,
        png_bytes,
        interactive_nodes,
        scrollable_nodes,
        informative_nodes,
        value_text,
        use_dom,
        dom_found,
        dom_scroll_percent,
        focused_window_title,
        window_titles,
        complete,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snapshot_window(handle: isize, title: &str) -> window::SnapshotWindow {
        window::SnapshotWindow::new(
            handle,
            title.to_string(),
            "TestWindow".to_string(),
            handle as u32,
        )
    }

    fn named_node(name: &str, control_type: &str, center: (i32, i32)) -> state::ElementNode {
        state::ElementNode {
            element_id: 0,
            parent_id: None,
            owner_handle: 0,
            runtime_id: Vec::new(),
            automation_id: String::new(),
            supported_actions: Vec::new(),
            name: name.to_string(),
            control_type: control_type.to_string(),
            center,
            bounding_box: (center.0, center.1, center.0 + 1, center.1 + 1),
            has_focus: false,
            ..Default::default()
        }
    }

    #[test]
    fn narrowing_keeps_only_matching_elements() {
        let mut equals = named_node("Equals", "button", (1, 2));
        equals.element_id = 7;
        equals.automation_id = "equalButton".to_string();
        let result = named_node("Display is 0", "text", (3, 4));
        let narrowing = Narrowing::from_params(&SnapshotParams {
            find: Some("EQUALbutton".to_string()),
            role: Some("Button".to_string()),
            ..Default::default()
        })
        .unwrap()
        .unwrap();
        assert_eq!(
            narrowing.render(
                &[(0, "Calc".to_string())],
                &[(&equals, true), (&result, false)]
            ),
            "Matches: 1
window \"Calc\"
  id=7 button \"Equals\" #equalButton (1,2) [covered]"
        );
    }

    #[test]
    fn a_summary_counts_control_types() {
        let one = named_node("1", "button", (1, 1));
        let two = named_node("2", "button", (2, 2));
        let narrowing = Narrowing::from_params(&SnapshotParams {
            summary: Some(BoolOrString::Bool(true)),
            ..Default::default()
        })
        .unwrap()
        .unwrap();
        assert_eq!(
            narrowing.render(&[(0, "Calc".to_string())], &[(&one, false), (&two, false)]),
            "Matches: 2
window \"Calc\"
  button: 2"
        );
    }

    #[test]
    fn a_control_wrapped_in_a_same_named_container_is_listed_once() {
        // Measured on a real page: the list item and the link inside it carry
        // the same name four pixels apart, and both passed the interactive
        // filter.
        let mut nodes = vec![
            named_node("Code", "listitem", (127, 152)),
            named_node("Code", "hyperlink", (127, 148)),
            named_node("Issues", "listitem", (210, 152)),
            named_node("Issues", "hyperlink", (210, 148)),
        ];
        dedupe_stacked_nodes(&mut nodes);
        assert_eq!(nodes.len(), 2);
        assert_eq!(nodes[0].control_type, "listitem");
        assert_eq!(nodes[1].name, "Issues");
    }

    #[test]
    fn the_same_name_far_away_is_a_different_control() {
        // "Code" also appears as a button elsewhere on the page; distance is
        // what separates a repeated label from a stacked duplicate.
        let mut nodes = vec![
            named_node("Code", "listitem", (127, 152)),
            named_node("Code", "button", (1230, 398)),
        ];
        dedupe_stacked_nodes(&mut nodes);
        assert_eq!(nodes.len(), 2);
    }

    #[test]
    fn one_control_reported_twice_at_the_same_point_is_listed_once() {
        // Measured in Files: the address bar and the filename field each come
        // back as two `edit` nodes with identical names and identical centres.
        // Listing both gives the caller two ids for one control.
        let mut nodes = vec![
            named_node("移動先のパスを入力…", "edit", (1018, 67)),
            named_node("移動先のパスを入力…", "edit", (1018, 67)),
        ];
        dedupe_stacked_nodes(&mut nodes);
        assert_eq!(nodes.len(), 1);
    }

    #[test]
    fn adjacent_same_typed_controls_sharing_a_name_are_all_kept() {
        // A toolbar packs same-named icon buttons closer together than the
        // stacking tolerance. They are separate targets, not one control the
        // provider reported twice — only a wrapper/child pair is that, and a
        // wrapper is always a different control type than what it wraps.
        let mut nodes = vec![
            named_node("More", "button", (100, 40)),
            named_node("More", "button", (118, 40)),
            named_node("More", "button", (136, 40)),
        ];
        dedupe_stacked_nodes(&mut nodes);
        assert_eq!(
            nodes.len(),
            3,
            "same-typed neighbours are distinct controls"
        );
    }

    #[test]
    fn unnamed_nodes_are_never_merged_together() {
        let mut nodes = vec![
            named_node("", "group", (100, 100)),
            named_node("", "group", (101, 101)),
        ];
        dedupe_stacked_nodes(&mut nodes);
        assert_eq!(nodes.len(), 2, "empty names carry no identity to match on");
    }

    #[test]
    fn a_prefix_of_a_long_title_selects_that_window() {
        // Real case: a 30-character verbatim prefix of a 64-character browser
        // title scored ~47 under whole-string matching and was reported as
        // "Window not found" even though the window was open.
        let windows = vec![
            snapshot_window(
                1,
                "ntaksh42/Windows-Operation-Cli および他 6 ページ - 個人 - Microsoft Edge",
            ),
            snapshot_window(2, "Microsoft PC Manager"),
        ];
        let options = ScanOptions::resolve(
            None,
            Some("ntaksh42/Windows-Operation-Cli".to_string()),
            None,
        )
        .unwrap();
        let selected = select_scan_targets(&options, None, &windows).unwrap();
        assert_eq!(selected.first().map(|w| w.handle), Some(1));
    }

    #[test]
    fn equal_partial_matches_prefer_the_title_the_query_covers_most() {
        // Both titles contain the query, so both score 100 on partial match.
        // The shorter title is the better answer, not an ambiguity error.
        let windows = vec![
            snapshot_window(
                1,
                "Inbox - Gmail - Mozilla Firefox - Personal - Work Profile",
            ),
            snapshot_window(2, "Gmail"),
        ];
        let options = ScanOptions::resolve(None, Some("Gmail".to_string()), None).unwrap();
        let selected = select_scan_targets(&options, None, &windows).unwrap();
        assert_eq!(selected.first().map(|w| w.handle), Some(2));
    }

    #[test]
    fn a_title_that_is_only_a_fragment_of_the_query_does_not_win() {
        // Partial matching slides the shorter string across the longer one, so
        // an unguarded partial score rates "Claude" a perfect match for the
        // query "Claude Settings" and the shorter title would take it.
        let windows = vec![
            snapshot_window(1, "Claude"),
            snapshot_window(2, "Claude Settings"),
        ];
        let options =
            ScanOptions::resolve(None, Some("Claude Settings".to_string()), None).unwrap();
        let selected = select_scan_targets(&options, None, &windows).unwrap();
        assert_eq!(selected.first().map(|w| w.handle), Some(2));
    }

    #[test]
    fn identical_titles_are_still_reported_as_ambiguous() {
        // Two separate processes answering to one name is a real choice, and
        // picking one silently would act on the wrong window. (`snapshot_window`
        // gives each handle its own pid, so these are distinct applications.)
        let windows = vec![
            snapshot_window(1, "Settings"),
            snapshot_window(2, "Settings"),
        ];
        let options = ScanOptions::resolve(None, Some("Settings".to_string()), None).unwrap();
        let error = select_scan_targets(&options, None, &windows).unwrap_err();
        assert!(error.contains("ambiguous"), "{error}");
    }

    #[test]
    fn a_third_same_titled_application_is_ambiguous_after_a_frame_core_pair() {
        let mut frame = snapshot_window(1, "Settings");
        frame.class_name = "ApplicationFrameWindow".to_string();
        let mut core = snapshot_window(2, "Settings");
        core.class_name = "Windows.UI.Core.CoreWindow".to_string();
        let windows = vec![frame, core, snapshot_window(3, "Settings")];

        assert!(
            find_window("Settings", &windows)
                .unwrap_err()
                .contains("ambiguous")
        );
    }

    #[test]
    fn scan_options_default_to_foreground_and_two_seconds() {
        let options = ScanOptions::resolve(None, None, None).unwrap();
        assert_eq!(options.scope, SnapshotScope::Foreground);
        assert_eq!(options.timeout, Duration::from_millis(2_000));
    }

    #[test]
    fn scan_options_reject_all_scope_with_window_query() {
        let error =
            ScanOptions::resolve(Some(SnapshotScope::All), Some("Claude".to_string()), None)
                .unwrap_err();
        assert_eq!(error, "window cannot be combined with scope=all");
    }

    #[test]
    fn scan_options_reject_timeout_outside_range() {
        assert!(ScanOptions::resolve(None, None, Some(99)).is_err());
        assert!(ScanOptions::resolve(None, None, Some(30_001)).is_err());
    }

    #[test]
    fn a_whole_desktop_sweep_gets_a_larger_default_budget() {
        // One window finishes well inside 2s; every window does not. Measured
        // at ~1.8s of work, which the foreground default clipped almost every
        // time.
        let foreground = ScanOptions::resolve(None, None, None).unwrap();
        let sweep = ScanOptions::resolve(Some(SnapshotScope::All), None, None).unwrap();
        assert_eq!(foreground.timeout.as_millis(), 2_000);
        assert!(
            sweep.timeout > foreground.timeout,
            "scope=all needs more than the foreground budget, got {:?}",
            sweep.timeout
        );
    }

    #[test]
    fn an_explicit_timeout_still_wins_for_either_scope() {
        for scope in [None, Some(SnapshotScope::All)] {
            let options = ScanOptions::resolve(scope, None, Some(500)).unwrap();
            assert_eq!(options.timeout.as_millis(), 500);
        }
    }

    #[test]
    fn retry_delay_never_exceeds_the_global_deadline() {
        let now = Instant::now();
        let deadline = now + Duration::from_millis(100);
        assert_eq!(
            bounded_retry_delay(now, deadline, Duration::from_millis(500)),
            Some(Duration::from_millis(100))
        );
        assert_eq!(
            bounded_retry_delay(deadline, deadline, Duration::from_millis(1)),
            None
        );
    }

    #[test]
    fn foreground_scope_selects_only_the_focused_window() {
        let windows = vec![snapshot_window(1, "Claude"), snapshot_window(2, "Edge")];
        let foreground = window::WindowInfo {
            handle: 1,
            title: "Claude".to_string(),
            pid: 1,
        };
        let selected = select_scan_targets(
            &ScanOptions::resolve(None, None, None).unwrap(),
            Some(&foreground),
            &windows,
        )
        .unwrap();
        assert_eq!(
            selected.iter().map(|w| w.handle).collect::<Vec<_>>(),
            vec![1]
        );
    }

    #[test]
    fn all_scope_keeps_foreground_first() {
        let windows = vec![snapshot_window(2, "Edge"), snapshot_window(1, "Claude")];
        let foreground = window::WindowInfo {
            handle: 1,
            title: "Claude".to_string(),
            pid: 1,
        };
        let options = ScanOptions::resolve(Some(SnapshotScope::All), None, None).unwrap();
        let selected = select_scan_targets(&options, Some(&foreground), &windows).unwrap();
        assert_eq!(
            selected.iter().map(|w| w.handle).collect::<Vec<_>>(),
            vec![1, 2]
        );
    }

    #[test]
    fn a_packaged_apps_frame_and_core_windows_are_one_application() {
        // Measured on Calculator: the `ApplicationFrameWindow` belongs to
        // `ApplicationFrameHost.exe` and the `CoreWindow` to the app itself,
        // so the pair shares a title across two pids. Rejecting that as
        // ambiguous made every packaged app unreachable by name.
        let windows = vec![
            window::SnapshotWindow::new(
                1,
                "電卓".to_string(),
                "ApplicationFrameWindow".into(),
                24160,
            ),
            window::SnapshotWindow::new(
                2,
                "電卓".to_string(),
                "Windows.UI.Core.CoreWindow".into(),
                15504,
            ),
        ];
        let options = ScanOptions::resolve(None, Some("電卓".to_string()), None).unwrap();
        let selected =
            select_scan_targets(&options, None, &windows).expect("should not be ambiguous");
        assert_eq!(
            selected.len(),
            2,
            "both halves are scanned; the controls are in the core window"
        );
    }

    #[test]
    fn foreground_packaged_app_includes_only_its_own_core_window() {
        let windows = vec![
            window::SnapshotWindow::new(
                1,
                "電卓".to_string(),
                "ApplicationFrameWindow".to_string(),
                100,
            ),
            window::SnapshotWindow::new(
                2,
                "電卓".to_string(),
                "Windows.UI.Core.CoreWindow".to_string(),
                200,
            ),
            window::SnapshotWindow::new(
                3,
                "別のアプリ".to_string(),
                "Windows.UI.Core.CoreWindow".to_string(),
                300,
            ),
            window::SnapshotWindow::new(
                4,
                "別のアプリ".to_string(),
                "ApplicationFrameWindow".to_string(),
                100,
            ),
        ];
        let foreground = window::WindowInfo {
            handle: 1,
            title: "電卓".to_string(),
            pid: 100,
        };
        let selected = select_scan_targets(
            &ScanOptions::resolve(None, None, None).unwrap(),
            Some(&foreground),
            &windows,
        )
        .unwrap();
        assert_eq!(
            selected
                .iter()
                .map(|window| window.handle)
                .collect::<Vec<_>>(),
            vec![1, 2]
        );
    }

    #[test]
    fn window_query_selects_the_best_title_match() {
        let windows = vec![
            snapshot_window(1, "Claude"),
            snapshot_window(2, "Claude Settings"),
            snapshot_window(3, "Edge"),
        ];
        let options =
            ScanOptions::resolve(None, Some("Claude Settings".to_string()), None).unwrap();
        let selected = select_scan_targets(&options, None, &windows).unwrap();
        assert_eq!(
            selected.iter().map(|w| w.handle).collect::<Vec<_>>(),
            vec![2]
        );
    }

    #[test]
    fn explicit_window_includes_related_popup_from_the_same_process() {
        let windows = vec![
            snapshot_window(1, "Claude"),
            window::SnapshotWindow::new(2, String::new(), "Popup".to_string(), 1),
            snapshot_window(3, "Edge"),
        ];
        let options = ScanOptions::resolve(None, Some("Claude".to_string()), None).unwrap();
        let selected = select_scan_targets(&options, None, &windows).unwrap();
        assert_eq!(
            selected
                .iter()
                .map(|window| window.handle)
                .collect::<Vec<_>>(),
            vec![1, 2]
        );
    }

    #[test]
    fn table_renders_header_rule_and_rows() {
        let table = format_table(
            &["Name", "Depth"],
            &[vec!["Notepad".to_string(), "0".to_string()]],
        );
        let lines: Vec<&str> = table.lines().collect();
        assert_eq!(lines.len(), 3);
        assert!(lines[0].starts_with("Name"));
        assert!(lines[1].starts_with("----"));
        assert!(lines[2].starts_with("Notepad"));
    }

    #[test]
    fn tree_renders_desktop_root_and_indentation() {
        let trees = vec![WindowTree {
            name: "Notepad".to_string(),
            children: vec!["(1,2) button \"OK\"  [action: click]".to_string()],
        }];
        let rendered = render_tree(&trees);
        assert!(rendered.starts_with("desktop\n"));
        assert!(rendered.contains("window \"Notepad\""));
        assert!(rendered.contains("(1,2) button \"OK\"  [action: click]"));
    }

    #[test]
    fn tree_falls_back_when_empty() {
        assert_eq!(render_tree(&[]), "No elements found.");
    }

    #[test]
    fn an_icon_glyph_alone_is_not_readable_text() {
        assert!(!has_readable_text("\u{E711}"));
        assert!(!has_readable_text(" \u{E710} "));
        assert!(has_readable_text("\u{E711} Close"));
        assert!(has_readable_text("7 文字"));
    }

    #[test]
    fn a_multi_line_name_is_printed_on_one_line() {
        assert_eq!(display_name("行 1,\n 列 609"), "行 1, 列 609");
        assert_eq!(display_name(" Windows (CRLF)"), "Windows (CRLF)");
    }

    #[test]
    fn format_tree_line_uses_action_verb() {
        let node = state::ElementNode {
            element_id: state::element_id(7, 3),
            parent_id: Some(state::element_id(7, 1)),
            owner_handle: 0,
            runtime_id: Vec::new(),
            automation_id: String::new(),
            supported_actions: vec![state::SupportedAction::Invoke],
            name: "Submit".to_string(),
            control_type: "button".to_string(),
            center: (10, 20),
            bounding_box: (0, 0, 20, 40),
            has_focus: false,
            ..Default::default()
        };
        assert_eq!(
            format_tree_line(&node, "click"),
            format!(
                "(10,20) button \"Submit\"  [id={}, parent={}, actions=invoke, action: click]",
                state::element_id(7, 3),
                state::element_id(7, 1)
            )
        );
    }

    #[test]
    fn an_unnamed_control_is_identified_by_its_automation_id() {
        // Measured in Files: a file list shows a column of `checkbox ""`
        // rows, each with a meaningful AutomationId the caller never saw.
        let node = state::ElementNode {
            element_id: state::element_id(1, 0),
            parent_id: None,
            owner_handle: 0,
            runtime_id: Vec::new(),
            automation_id: "SelectionCheckbox".to_string(),
            supported_actions: vec![state::SupportedAction::Toggle],
            name: String::new(),
            control_type: "checkbox".to_string(),
            center: (10, 20),
            bounding_box: (0, 0, 20, 40),
            has_focus: false,
            ..Default::default()
        };
        let line = format_tree_line(&node, "click");
        assert!(
            line.contains("automation_id=SelectionCheckbox"),
            "an unnamed control should carry its id: {line}"
        );
    }

    #[test]
    fn a_named_control_does_not_repeat_its_automation_id() {
        // The name already identifies it, and every line is one the caller
        // has to read.
        let node = state::ElementNode {
            element_id: state::element_id(1, 0),
            parent_id: None,
            owner_handle: 0,
            runtime_id: Vec::new(),
            automation_id: "SubmitButton".to_string(),
            supported_actions: vec![state::SupportedAction::Invoke],
            name: "Submit".to_string(),
            control_type: "button".to_string(),
            center: (10, 20),
            bounding_box: (0, 0, 20, 40),
            has_focus: false,
            ..Default::default()
        };
        let line = format_tree_line(&node, "click");
        assert!(
            !line.contains("automation_id"),
            "a named control should not repeat its id: {line}"
        );
    }

    fn raw_element(rect: (i32, i32, i32, i32), clickable: Option<(i32, i32)>) -> uia::RawElement {
        uia::RawElement {
            parent_index: None,
            runtime_id: Vec::new(),
            supported_actions: Vec::new(),
            control_type: 0,
            name: "n".to_string(),
            automation_id: String::new(),
            rect: windows::Win32::Foundation::RECT {
                left: rect.0,
                top: rect.1,
                right: rect.2,
                bottom: rect.3,
            },
            is_enabled: true,
            is_offscreen: false,
            has_keyboard_focus: false,
            is_modal: false,
            is_scrollable: false,
            vertical_scroll_percent: 0.0,
            value: String::new(),
            states: Vec::new(),
            clickable_point: clickable,
        }
    }

    #[test]
    fn clickable_point_is_preferred_over_the_geometric_center() {
        let bounds = (0, 0, 100, 40);
        // No provider point: the geometric center stands.
        assert_eq!(element_center(&raw_element(bounds, None), bounds), (50, 20));
        // A provider point inside the element wins — this is the case where
        // the center lands on a child or on padding.
        assert_eq!(
            element_center(&raw_element(bounds, Some((12, 30))), bounds),
            (12, 30)
        );
    }

    #[test]
    fn an_out_of_bounds_clickable_point_falls_back_to_the_center() {
        let bounds = (0, 0, 100, 40);
        for stale in [(200, 20), (-5, 20), (50, 400)] {
            assert_eq!(
                element_center(&raw_element(bounds, Some(stale)), bounds),
                (50, 20),
                "stale point {stale:?} must not be trusted"
            );
        }
    }

    #[test]
    fn display_filter_clips_nodes_and_recomputes_center() {
        let node = state::ElementNode {
            element_id: 0,
            parent_id: None,
            owner_handle: 0,
            runtime_id: Vec::new(),
            automation_id: String::new(),
            supported_actions: Vec::new(),
            name: "partly visible".to_string(),
            control_type: "button".to_string(),
            center: (100, 100),
            bounding_box: (0, 0, 200, 200),
            has_focus: false,
            ..Default::default()
        };
        let region = windows::Win32::Foundation::RECT {
            left: 100,
            top: 50,
            right: 150,
            bottom: 120,
        };
        let clipped = clip_node_to_rect(node, Some(&region)).unwrap();
        assert_eq!(clipped.bounding_box, (100, 50, 150, 120));
        assert_eq!(clipped.center, (125, 85));
    }
}

# desktop-operation

Windows desktop automation MCP server (Rust).

## Install (Claude Code)

No Rust toolchain required - this downloads a prebuilt binary from GitHub
Releases:

```powershell
./install.ps1 -FromRelease
```

Rust is only needed to *build* the binary, never to run it: the compiled exe
links against the Win32 and UI Automation APIs that ship with Windows, so there
is no separate runtime to install. Use `-Version v0.3.0` to pin a release
instead of taking the latest. The `windows-operation-cli` release archives
install using their original executable, skill, and MCP registration names.

To build from source instead (requires Rust and the MSVC toolchain):

```powershell
./install.ps1
```

For builds of `desktop-operation`, the installer copies the binary to
`%LOCALAPPDATA%\Programs\desktop-operation`, installs the bundled skill
(`.claude/skills/desktop-operation`) to `%USERPROFILE%\.claude\skills` so it
loads in every project, and registers the MCP server in Claude Code's
user-scope configuration (`claude mcp add --scope user`). Pass `-SkipBuild` to
reuse an existing `target\release` binary.

## Release

Pushing a `v*` tag builds on Windows and publishes
`desktop-operation-windows-x64.zip` (binary + skill + installer) to GitHub
Releases, which is what `-FromRelease` downloads.

```powershell
git tag v0.2.0 && git push origin v0.2.0
```

## Build

```
cargo build --release
```

## Run

```
cargo run --release
```

Use the release profile for desktop automation. Debug builds are substantially
slower when resizing and encoding 4K screenshots.

`Snapshot` scans only the foreground application by default, including its
same-process popup windows. Use `window` to target one titled application or
`scope="all"` for whole-desktop discovery. Returned UI
tree lines include generation-scoped element ids and supported semantic
actions; pass an id to `InvokeElement` to activate the control without screen
coordinates.

Prefer `WaitFor` after UI actions so execution resumes as soon as the expected
window or element appears. Fixed `Wait` durations always add their full delay.

For long-running sessions, batch-thin screenshot history on the client side to
keep image context and memory usage bounded.

## Configuration

| Environment variable | Description |
| --- | --- |
| `WINDOWS_MCP_ALLOW_SENSITIVE_FILES=1` | Allows FileSystem access to sensitive names such as `.env*`, `id_rsa*`, `*.pem`, `*.key`, `*.pfx`, and `credentials*`. Access is denied by default. |
| `WINDOWS_MCP_DISABLED_TOOLS` | Comma-separated tool names to disable, matched case-insensitively. |
| `WINDOWS_MCP_AUDIT_LOG` | JSONL audit-log path. Each call records only its timestamp, tool name, and success status. |
| `WINDOWS_MCP_INPUT_SETTLE_MS` | Delay in milliseconds after input actions. Defaults to `20`; values are clamped to `0`–`5000`. |
| `WINDOWS_MCP_INPUT_OVERLAY` | Set to `0`, `false`, or `off` to suppress the red border shown while the server injects input. The border marks "hands off the desktop": concurrent manual input steals focus mid-action and invalidates DXGI desktop duplication, which then returns black frames. It is excluded from capture, so it never appears in Screenshot or Snapshot output. |
| `WINDOWS_MCP_BACKGROUND` | By default the server moves the cursor, sends keys, and takes focus only for calls that pass `headed=true`. Set to `1`, `true`, or `on` to refuse `headed` as well, or to `0`, `false`, or `off` to use mouse and keyboard input for every call. See [Background mode](#background-mode). |
| `WINDOWS_MCP_CLICK_HOLD_MS` | Milliseconds the button is held between press and release on a click. Defaults to `15`; values are clamped to `0`–`1000`. |
| `WINDOWS_MCP_SCREENSHOT_BACKEND` | Capture backend: `auto`, `dxgi`, or `gdi`. `auto` (the default) tries GDI first and falls back to DXGI. |
| `WINDOWS_MCP_SCREENSHOT_SCALE` | Additional scaling applied to screenshots. Defaults to `1`; values are clamped to `0.1`–`1`. |

The sensitive-file guard checks the filename and the resolved target of each
FileSystem path. It does not cover PowerShell or hard-link aliases, which sit
outside filename-based protection.

Snapshot and UI Automation timeouts are soft budgets: a slow provider call
cannot be interrupted, so it may overrun the budget, and the overrun is reported
in the result.

## Background mode

The server works on windows that stay behind yours. It drives them through UI
Automation, window messages, and `PrintWindow`: the cursor does not move, no keys
are sent, and an application that comes to the front because of an action is
sent back. A call that cannot work this way is refused and names `headed=true`,
which allows input and focus for that one call.

`WINDOWS_MCP_BACKGROUND=1` refuses `headed=true` too. So does a locked session,
where injected input would reach the lock screen or be rejected.

| Tool | Without `headed=true` |
| --- | --- |
| `Snapshot` | Works. While locked, pass `window`; the foreground is the lock screen and `use_vision` is unavailable. |
| `InvokeElement` | Works (`fallback_to_click` is refused). |
| `Click` | A plain single left click presses the control at the point or with the id. Other buttons, double clicks, and `modifier` are refused. |
| `Type` / `MultiEdit` | Set the field's value and read it back. `clear` replaces, `caret_position=start` prepends, otherwise the text is appended. A combo box picks the item with that text. `press_enter` is refused. |
| `MultiSelect` | Works. |
| `Scroll` | Scrolls the nearest scrollable container and reports its position. `modifier` is refused. |
| `App` | `launch` opens the window behind yours, and `resize` works. `switch` is refused. |
| `Screenshot` | Works. While locked, pass `window`. |
| `Move` / `Shortcut` | Refused. |

Chromium browsers hide their page from UI Automation while another window covers
them completely. Leave part of the window uncovered, or launch the browser with
`--disable-features=CalculateNativeWinOcclusion`. They also close the list of a
web page's `select` at once while they are in the background, so `expand` fails
on it; `Type` with the item's text chooses it.

WPF changes a check box through UI Automation without raising `Click` or running
its `Command`; only `Checked` and `Unchecked` are raised. An application that
relies on the former shows the new state and does nothing. Use `wait_for` to see
whether it reacted.

For three seconds after an action, Windows is told to refuse applications that
bring themselves to the front. A click, Alt, or the Windows key ends that early,
so that what you open comes to the front as usual.

Store (UWP) apps such as Calculator can be suspended while the session is
locked and then expose no controls.

## Troubleshooting

| Symptom | Likely cause | Action |
| --- | --- | --- |
| Clicks land away from the target | DPI scaling, coordinates copied from a downscaled screenshot, or a monitor positioned at negative desktop coordinates | Use `DisplayInventory` to inspect display bounds and scaling. When a screenshot reports a coordinate multiplier, convert image coordinates back to screen coordinates before clicking. Keep negative coordinates for monitors left of or above the primary display. |
| A UI Automation element is not found | The target is outside the current Snapshot scope, has not loaded yet, or does not expose UIA metadata | Use `WaitFor`, target the window explicitly, or retry Snapshot with `scope="all"`. Coordinate clicking remains available for controls without UIA support. |
| WaitFor or Snapshot times out | The application is slow or the scan scope is too broad | Increase `timeout`/`timeout_ms` within the documented limit, increase the WaitFor `interval`, or narrow Snapshot to one window. |

Enable Snapshot timing diagnostics before starting the server:

```powershell
$env:WINDOWS_MCP_PROFILE_SNAPSHOT = '1'
cargo run --release
```

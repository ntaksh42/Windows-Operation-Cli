---
name: windows-operation-cli
description: Operate the Windows desktop via the windows-operation-cli MCP server. Use whenever a task touches the Windows UI or local system - launching apps, clicking, typing, reading the screen, waiting for windows, managing files/registry/processes/clipboard - even when the user does not name the server.
---

# Windows-Operation-Cli MCP Server

Rust MCP server for Windows desktop automation. Core loop: **observe → act → synchronize**, repeated until the task's goal is verified on screen.

The user keeps working while you do. Every tool acts on windows in the background, without the mouse, the keyboard or focus, unless you pass `headed=true`. Do not bring a window to the front to use it: name it with `window` (Snapshot, Screenshot) or `window_name` (WaitFor). Pass `headed=true` only when a call was refused without it, no other tool does the job, and the user agreed to be interrupted.

## Core workflow

1. **Observe** the screen:
   - `Screenshot` — fast path: image + cursor position + window summaries. No element ids. Use for visual context and verification. By default it captures the screen as seen; pass `window` (fuzzy title match) to capture just that window even while other windows cover it.
   - `Snapshot` — heavier path: UI accessibility tree with element ids and supported semantic actions. Use when you need to interact with controls. Scans only the foreground app by default; pass `window` (fuzzy title match) to target one app, or `scope="all"` for whole-desktop discovery. `use_vision=true` adds an annotated screenshot.
2. **Act** on elements, preferring semantics over coordinates:
   - `InvokeElement` with an `element_id` from the **most recent** Snapshot — activates the control via UIA patterns (Invoke/Select/Toggle/Expand) without screen coordinates. Most reliable. `action=check`, `uncheck`, `expand` and `collapse` leave a control alone that is already so.
   - `Type` / `Click` / `Scroll` with that same id as `label`, or with raw `loc=[x, y]`.
3. **Synchronize** before the next step:
   - `InvokeElement` can wait for its own result: `wait_for="Saved"` or `wait_for_gone="Loading"`.
   - Otherwise prefer `WaitFor` (polls until a window/text/element appears, returns as soon as the condition is met) over fixed `Wait`, which always burns its full delay.

After acting, check the effect in the response: `InvokeElement` gives the state read back, the windows that opened and the text that is new, and `Type` gives what the field now holds. Re-observe only when that does not answer it.

## Rules that prevent common failures

- **Pass the ids Snapshot prints, everywhere.** They go into `element_id`, and into `label` of `Click`, `Type`, `Scroll` and the rest. They belong to one Snapshot: after a newer one, also one of another window, they fail safely with "Element id N is stale". Small position numbers are still accepted as `label` for older clients, but they point at whatever the newest Snapshot has at that position. Do not use them.
- **Convert screenshot coordinates before acting on them.** Images may be downscaled (1920x1080 cap x `WINDOWS_MCP_SCREENSHOT_SCALE`), and the capture origin is not always (0, 0). Always apply the formula the output itself reports:
  - `Screenshot Coordinate Scale: S` — multiply: `screen = (image_x × S, image_y × S)`.
  - `Screenshot Coordinate Transform: screen = (origin_x + image_x × S, origin_y + image_y × S)` — apply the offset too. This appears whenever the capture starts at a non-zero desktop origin: a monitor left of or above the primary (where `origin_x`/`origin_y` are **negative** — keep the sign), or a `display`-restricted capture. Multiplying without the offset lands the click on the wrong monitor.
- **UI state changes after every action.** Menus close, dialogs open, focus moves. Do not chain multiple coordinate-based actions from one old observation.
- **Do not repeat an action that may have arrived.** When `InvokeElement` fails or its wait times out, read `elements` in the response: `sent` is `yes`, `no` or `unknown` for each element, and `confirmed` says whether the result was seen. Repeat only the ones with `sent=no`; look at the window first for the rest.
- **`InvokeElement` falls back to clicking only when asked.** Pass `fallback_to_click=true` with `headed=true` to allow a validated coordinate click when no semantic action is available; otherwise it errors.
- **Timeout-bound Snapshot.** `timeout_ms` (default 2000, range 100-30000) bounds the UIA scan; on expiry the tree is truncated, not failed. Raise it for large windows, or narrow the scan with `window`.

## Choosing a tool

| Goal | Tool |
|---|---|
| See the screen quickly | `Screenshot` |
| See one window that may be covered | `Screenshot` with `window` (covered or not) |
| Record what a sequence of actions does as a GIF | `Record` action=start, act, then `Record` action=stop |
| Find and target controls | `Snapshot` (then `InvokeElement`) |
| Launch / resize an app | `App` (`switch` needs `headed=true` and is rarely needed) |
| Run a command, script, or anything non-UI | `PowerShell` |
| Read/write files | `FileSystem` (relative paths resolve from Desktop) |
| Wait for UI state | `WaitFor` (not `Wait`) |
| Keyboard shortcut | a menu item or button through `InvokeElement`; else `Shortcut` with `headed=true` |
| Fetch a web page as Markdown | `Scrape` |
| Registry / processes / clipboard / toast | `Registry` / `Process` / `Clipboard` / `Notification` |
| Multi-monitor layout and DPI | `DisplayInventory` |
| Verify caret / selected text after typing | `CaretInfo` |
| Diagnose why automation fails at all (UIA, capture, shell) | `Doctor` |

Prefer non-UI tools when they can do the job: editing a file with `FileSystem` or running `PowerShell` is faster and more reliable than driving Notepad through the UI.

## Typical sequences

Launch an app and use it:

```
App(mode="launch", name="calculator", snapshot=true)   # waits for the window, returns element ids
InvokeElement(element_ids=[id_8, id_multiply, id_9, id_equals])
                                    # response ends with the changed text, e.g. "72"
```

Every tool call is a full model round trip, which costs far more than the tool itself. Batch actions (`element_ids`, `MultiEdit`, `MultiSelect`), ask `App` for its `snapshot`, and read the result from `InvokeElement`'s text report instead of taking another Snapshot or Screenshot just to confirm.
When changed text is not needed, set `InvokeElement(report_text=false)` to skip its up-to-400ms text polling.

Waiting for one application does not hold up calls to another, so with a slow one, go on elsewhere in the meantime. Calls to the same application are taken in order.

Fill a form with several fields: `MultiEdit(labels=[[label, text], ...])` instead of repeated Type calls. Select multiple files/items: `MultiSelect`.

With `headed=true`, `Click` and `Scroll` take a `modifier` (`shift`/`ctrl`/`alt`/`win`) held down for the duration of the action — use it for ctrl+click multi-select or ctrl+wheel zoom instead of composing `Shortcut` with a separate click, which races. `Click` also accepts `clicks=3` for a triple-click (select-line).

Text entry details for `Type`: `clear=true` replaces existing content; without it the text is appended, or prepended with `caret_position=start`. The field is read back, and an `Input warning` says when it holds something else. On a combo box, `Type` picks the item with that text; on a web page's `select` this is the only way, since its list does not stay open in the background. `press_enter=true` needs `headed=true`; press the form's button instead. With `headed=true`, text of 20+ UTF-8 bytes containing none of `\n`, `\t`, `\r` is pasted via clipboard automatically (fast); anything else is sent keystroke by keystroke.

## Full parameter reference

Per-tool parameters, defaults, and response formats: [references/tools.md](references/tools.md). Read it when a call fails validation or you need an exact parameter name or mode.

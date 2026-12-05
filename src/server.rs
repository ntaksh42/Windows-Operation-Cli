//! `ServerHandler` implementation and tool router for the MCP server.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use rmcp::{
    ErrorData as McpError, ServerHandler,
    handler::server::wrapper::Parameters,
    model::{CallToolResult, ContentBlock},
    schemars,
    service::{RequestContext, RoleServer},
    tool, tool_handler, tool_router,
};

use serde::Deserialize;

use crate::background;
use crate::params::{BoolOrString, opt_bool};
use crate::tool_policy::{ToolCall, wait_for_observers, with_input_lock};
use crate::tools::app::{self, AppParams};
use crate::tools::caret_info::{self, CaretInfoParams};
use crate::tools::click::{self, ClickParams};
use crate::tools::clipboard::{self, ClipboardParams};
use crate::tools::cursor_position::{self, CursorPositionParams};
use crate::tools::display_inventory::{self, DisplayInventoryParams};
use crate::tools::doctor::{self, DoctorParams};
use crate::tools::filesystem::{self, FileSystemParams};
use crate::tools::invoke_element::{self, InvokeElementParams};
use crate::tools::move_mouse::{self, MoveParams};
use crate::tools::multi_edit::{self, MultiEditParams};
use crate::tools::multi_select::{self, MultiSelectParams};
use crate::tools::notification::{self, NotificationParams};
use crate::tools::process::{self, ProcessParams};
use crate::tools::record::{self, RecordParams};
use crate::tools::registry::{self, RegistryParams};
use crate::tools::scrape::{self, ScrapeParams};
use crate::tools::screenshot::{self, ScreenshotParams};
use crate::tools::scroll::{self, ScrollParams};
use crate::tools::shell::{self, PowerShellParams};
use crate::tools::shortcut::{self, ShortcutParams};
use crate::tools::snapshot::{self, SnapshotParams};
use crate::tools::typing::{self, TypeParams};
use crate::tools::wait::{self, WaitParams};
use crate::tools::wait_for::{self, WaitForParams};

macro_rules! begin_tool {
    ($name:literal) => {
        match ToolCall::begin($name) {
            Ok(call) => call,
            Err(message) => {
                return Ok(CallToolResult::error(vec![ContentBlock::text(message)]));
            }
        }
    };
}

/// A tool's parameters, plus the switch that lets it use the mouse, keyboard
/// and focus.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct Headed<T> {
    #[serde(flatten)]
    params: T,
    /// Let this call move the mouse, press keys and bring windows to the front,
    /// which interrupts whoever is using the computer. Only when the user
    /// agreed to that. Defaults to false.
    headed: Option<BoolOrString>,
}

impl<T> Headed<T> {
    /// Runs `tool` with input allowed or not, one such call at a time.
    fn run<R>(self, tool: impl FnOnce(T) -> R) -> Result<R, String> {
        let headed = opt_bool(&self.headed, false)?;
        Ok(with_input_lock(|| {
            background::with_headed(headed, || {
                // Mouse and keyboard input can reach any application.
                if background::reason().is_none() {
                    wait_for_observers(None);
                }
                tool(self.params)
            })
        }))
    }
}

/// Wraps a tool's `Result<String, String>` into an MCP `CallToolResult`:
/// `Ok` becomes success content, `Err` becomes an `isError` result (an
/// expected, caller-facing failure — not a protocol-level error).
fn as_call_result(
    result: Result<String, String>,
    audit: ToolCall,
) -> Result<CallToolResult, McpError> {
    audit.finish(result.is_ok());
    match result {
        Ok(message) => Ok(CallToolResult::success(vec![ContentBlock::text(message)])),
        Err(message) => Ok(CallToolResult::error(vec![ContentBlock::text(message)])),
    }
}

fn text_succeeded(message: &str) -> bool {
    !message.trim_start().starts_with("Error")
}

/// MCP server exposing Windows desktop automation tools.
#[derive(Debug, Clone)]
pub struct WindowsOperationCliServer;

#[tool_router]
impl WindowsOperationCliServer {
    #[tool(
        name = "InvokeElement",
        description = "Acts on UI element ids from the most recent Snapshot through UI Automation: no mouse, no keyboard, no focus, and it works on windows behind others or minimized. Prefer it over Click. action defaults to auto (press, select, toggle or expand, whichever the element offers); check, uncheck, expand and collapse do nothing when the element is already so. Pass element_ids to act on several in order in one call (e.g. calculator buttons 8, multiply, 9, equals). The response gives the state read back, any window that opened, and the text the window now shows that it did not show at the last Snapshot, so a follow-up Snapshot is only needed for new element ids; set report_text=false to skip that read. wait_for / wait_for_gone wait for a result in the same call. When it fails, elements[].sent (yes/no/unknown) says which actions reached the application: repeat only those with no. Other applications can be acted on while one call waits."
    )]
    async fn invoke_element(
        &self,
        Parameters(params): Parameters<Headed<InvokeElementParams>>,
    ) -> Result<CallToolResult, McpError> {
        let audit = begin_tool!("InvokeElement");
        // Other applications can be acted on while this one's answer is awaited.
        let outcome = tokio::task::spawn_blocking(move || {
            params
                .run(invoke_element::act)
                .map(|acted| acted.map_or_else(|refused| refused, invoke_element::Acted::observe))
        })
        .await
        .unwrap_or_else(|e| Err(format!("InvokeElement tool panicked: {e}")));
        match outcome {
            Ok(outcome) => {
                let data = outcome.data;
                let mut result = as_call_result(
                    if outcome.ok {
                        Ok(outcome.message)
                    } else {
                        Err(outcome.message)
                    },
                    audit,
                )?;
                result.structured_content = Some(data);
                Ok(result)
            }
            Err(error) => as_call_result(Err(error), audit),
        }
    }

    #[tool(
        name = "Wait",
        description = "Wait for a number of seconds (1-60) before returning.",
        annotations(read_only_hint = true, destructive_hint = false)
    )]
    async fn wait(
        &self,
        Parameters(WaitParams { duration }): Parameters<WaitParams>,
    ) -> Result<CallToolResult, McpError> {
        let audit = begin_tool!("Wait");
        let result = wait::wait(duration).await;
        audit.finish(result.is_ok());
        match result {
            Ok(message) => Ok(CallToolResult::success(vec![ContentBlock::text(message)])),
            Err(message) => Ok(CallToolResult::error(vec![ContentBlock::text(message)])),
        }
    }

    #[tool(
        name = "WaitFor",
        description = "Polls the desktop (no screenshot) until a condition is met or timeout elapses. condition: text_exists/text_gone/active_window/element_exists/element_enabled/focused_element (aliases: text/gone/window/element/enabled/focused). text is the target to match (casefold substring). window_name names the window to look in, which need not be in front; without it the foreground window is used. timeout (default 10s, max 120s) and interval (default 0.25s, max 5s) control polling. Returns an error on timeout.",
        annotations(read_only_hint = true, destructive_hint = false)
    )]
    async fn wait_for_tool(
        &self,
        Parameters(params): Parameters<WaitForParams>,
    ) -> Result<CallToolResult, McpError> {
        let audit = begin_tool!("WaitFor");
        let result = tokio::task::spawn_blocking(move || wait_for::wait_for(params))
            .await
            .unwrap_or_else(|e| Err(format!("WaitFor tool panicked: {e}")));
        as_call_result(result, audit)
    }

    #[tool(
        name = "Click",
        description = "Presses the control at coordinates [x, y] or with a Snapshot id (label). Without headed=true a plain single left click goes through UI Automation, like InvokeElement: the mouse does not move and no window comes forward. Coordinates then refer to the windows in the last Snapshot. With headed=true it is a real mouse click, which is also what right and middle buttons, clicks other than 1 (0=hover only, 2=double, 3=triple) and modifier (shift/ctrl/alt/win held during the click) need. Provide either loc or label."
    )]
    async fn click(
        &self,
        Parameters(params): Parameters<Headed<ClickParams>>,
    ) -> Result<CallToolResult, McpError> {
        let audit = begin_tool!("Click");
        let result = tokio::task::spawn_blocking(move || params.run(click::click).flatten())
            .await
            .unwrap_or_else(|error| Err(format!("Click tool panicked: {error}")));
        as_call_result(result, audit)
    }

    #[tool(
        name = "CursorPosition",
        description = "Returns the current mouse cursor position in screen coordinates.",
        annotations(read_only_hint = true, destructive_hint = false)
    )]
    async fn cursor_position(
        &self,
        Parameters(CursorPositionParams {}): Parameters<CursorPositionParams>,
    ) -> Result<CallToolResult, McpError> {
        let audit = begin_tool!("CursorPosition");
        audit.finish(true);
        Ok(CallToolResult::success(vec![ContentBlock::text(
            cursor_position::cursor_position(),
        )]))
    }

    #[tool(
        name = "CaretInfo",
        description = "Returns the caret position or up to 200 characters of selected text from the focused UI Automation text element.",
        annotations(read_only_hint = true, destructive_hint = false)
    )]
    async fn caret_info(
        &self,
        Parameters(CaretInfoParams {}): Parameters<CaretInfoParams>,
    ) -> Result<CallToolResult, McpError> {
        let audit = begin_tool!("CaretInfo");
        let result = tokio::task::spawn_blocking(caret_info::caret_info)
            .await
            .unwrap_or_else(|error| Err(format!("CaretInfo tool panicked: {error}")));
        as_call_result(result, audit)
    }

    #[tool(
        name = "Type",
        description = "Enters text into the field at coordinates [x, y] or with a Snapshot id (label). Set clear=True to replace existing text, False to append. caret_position 'start' prepends. Without headed=true the text is set through UI Automation, with no keyboard input or focus, and read back, and a combo box picks the item with that text; with it, the field is clicked and typed into, which press_enter needs and caret_position 'idle' (where the click lands) and 'end' then tell apart. Provide either loc or label."
    )]
    async fn type_tool(
        &self,
        Parameters(params): Parameters<Headed<TypeParams>>,
    ) -> Result<CallToolResult, McpError> {
        let audit = begin_tool!("Type");
        let result = tokio::task::spawn_blocking(move || params.run(typing::type_text).flatten())
            .await
            .unwrap_or_else(|error| Err(format!("Type tool panicked: {error}")));
        as_call_result(result, audit)
    }

    #[tool(
        name = "Scroll",
        description = "Scrolls the view around coordinates [x, y] or a Snapshot id (label). Type: vertical (default) or horizontal. Direction: up/down for vertical, left/right for horizontal. wheel_times controls amount (1 is about 3 lines). Without headed=true it goes through UI Automation and reports the position reached; with it, the mouse wheel is turned, at the current mouse position when neither loc nor label is given, optionally with modifier (shift/ctrl/alt/win) held."
    )]
    async fn scroll(
        &self,
        Parameters(params): Parameters<Headed<ScrollParams>>,
    ) -> Result<CallToolResult, McpError> {
        let audit = begin_tool!("Scroll");
        let result = tokio::task::spawn_blocking(move || params.run(scroll::scroll).flatten())
            .await
            .unwrap_or_else(|error| Err(format!("Scroll tool panicked: {error}")));
        as_call_result(result, audit)
    }

    #[tool(
        name = "Move",
        description = "Needs headed=true. Moves mouse cursor to coordinates [x, y] or passing a UI element's id (label). Set drag=True to perform a drag-and-drop operation from the current mouse position to the target coordinates, or provide from_loc=[x, y] to make the drag explicit-start and atomic in one tool call. Optional duration controls bounded intermediate movement. Default (drag=False) is a simple cursor move (hover). Provide either loc or label."
    )]
    async fn move_tool(
        &self,
        Parameters(params): Parameters<Headed<MoveParams>>,
    ) -> Result<CallToolResult, McpError> {
        let audit = begin_tool!("Move");
        let result =
            tokio::task::spawn_blocking(move || params.run(move_mouse::move_mouse).flatten())
                .await
                .unwrap_or_else(|error| Err(format!("Move tool panicked: {error}")));
        as_call_result(result, audit)
    }

    #[tool(
        name = "Shortcut",
        description = "Needs headed=true; look for a menu item or button to use with InvokeElement first. Executes keyboard shortcuts using key combinations separated by +. Examples: \"ctrl+c\" (copy), \"ctrl+v\" (paste), \"alt+tab\" (switch apps), \"win+r\" (Run dialog), \"win\" (Start menu), \"ctrl+shift+esc\" (Task Manager). Since + separates keys, the plus and minus keys have names: \"ctrl+plus\" zooms in."
    )]
    async fn shortcut(
        &self,
        Parameters(params): Parameters<Headed<ShortcutParams>>,
    ) -> Result<CallToolResult, McpError> {
        let audit = begin_tool!("Shortcut");
        let result = tokio::task::spawn_blocking(move || params.run(shortcut::shortcut).flatten())
            .await
            .unwrap_or_else(|error| Err(format!("Shortcut tool panicked: {error}")));
        as_call_result(result, audit)
    }

    #[tool(
        name = "MultiSelect",
        description = "Selects multiple items such as files, folders, or checkboxes, adding to the selection if press_ctrl=True (default) and replacing it if False. Pass locs (list of coordinates) or labels (list of UI element ids). Goes through UI Automation unless headed=true, which clicks with the mouse."
    )]
    async fn multi_select(
        &self,
        Parameters(params): Parameters<Headed<MultiSelectParams>>,
    ) -> Result<CallToolResult, McpError> {
        let audit = begin_tool!("MultiSelect");
        let result =
            tokio::task::spawn_blocking(move || params.run(multi_select::multi_select).flatten())
                .await
                .unwrap_or_else(|error| Err(format!("MultiSelect tool panicked: {error}")));
        as_call_result(result, audit)
    }

    #[tool(
        name = "MultiEdit",
        description = "Replaces the text of multiple input fields at specified coordinates locs=[[x,y,text], ...] or using labels=[[label,text], ...]. Goes through UI Automation and reads each field back unless headed=true, which clicks and types."
    )]
    async fn multi_edit(
        &self,
        Parameters(params): Parameters<Headed<MultiEditParams>>,
    ) -> Result<CallToolResult, McpError> {
        let audit = begin_tool!("MultiEdit");
        let result =
            tokio::task::spawn_blocking(move || params.run(multi_edit::multi_edit).flatten())
                .await
                .unwrap_or_else(|error| Err(format!("MultiEdit tool panicked: {error}")));
        as_call_result(result, audit)
    }

    #[tool(
        name = "DisplayInventory",
        description = "Read active display layout and DPI metadata. Reports display index, device name, monitor/work-area bounds, resolution, orientation, primary flag, effective DPI, and scale.",
        annotations(read_only_hint = true, destructive_hint = false)
    )]
    async fn display_inventory(
        &self,
        Parameters(DisplayInventoryParams {}): Parameters<DisplayInventoryParams>,
    ) -> Result<CallToolResult, McpError> {
        let audit = begin_tool!("DisplayInventory");
        audit.finish(true);
        Ok(CallToolResult::success(vec![ContentBlock::text(
            display_inventory::display_inventory(),
        )]))
    }

    #[tool(
        name = "Doctor",
        description = "Runs environment diagnostics for UI Automation, displays, DXGI capture, PowerShell, administrator status, and virtual desktop support. Returns JSON with checks and blockers.",
        annotations(read_only_hint = true, destructive_hint = false)
    )]
    async fn doctor(
        &self,
        Parameters(DoctorParams {}): Parameters<DoctorParams>,
    ) -> Result<CallToolResult, McpError> {
        let audit = begin_tool!("Doctor");
        let result = tokio::task::spawn_blocking(doctor::doctor).await;
        audit.finish(result.is_ok());
        let message = result
            .unwrap_or_else(|error| format!(r#"{{"blockers":["Doctor tool panicked: {error}"]}}"#));
        Ok(CallToolResult::success(vec![ContentBlock::text(message)]))
    }

    #[tool(
        name = "Screenshot",
        description = "Captures a fast screenshot-first desktop snapshot with cursor position, desktop/window summaries, and an image. This path skips UI tree extraction for speed. Pass window (fuzzy title) to capture just that window, even while other windows cover it. Use Snapshot when you need interactive element ids, scrollable regions, or browser DOM extraction. Note: the returned image may be downscaled for efficiency; when it is, multiply image coordinates by the ratio of original size to displayed size to get the actual screen coordinates for mouse actions (Click, Move, etc.).",
        annotations(read_only_hint = true, destructive_hint = false)
    )]
    async fn screenshot(
        &self,
        Parameters(params): Parameters<ScreenshotParams>,
    ) -> Result<CallToolResult, McpError> {
        let audit = begin_tool!("Screenshot");
        if let Err(error) = screenshot::validate_params(&params) {
            return as_call_result(Err(error), audit);
        }
        let result = tokio::task::spawn_blocking(move || screenshot::screenshot(&params))
            .await
            .unwrap_or_else(|e| Err(format!("Screenshot tool panicked: {e}")));
        audit.finish(result.is_ok());
        match result {
            Ok(output) => Ok(CallToolResult::success(vec![
                ContentBlock::text(output.text),
                ContentBlock::image(BASE64.encode(output.png_bytes), "image/png"),
            ])),
            Err(e) => Ok(CallToolResult::success(vec![ContentBlock::text(format!(
                "Error capturing screenshot: {e}. Please try again."
            ))])),
        }
    }

    #[tool(
        name = "Record",
        description = "Records the screen, some displays (display), or one window (window, even while covered) to an animated GIF file. action=\"start\" begins recording in the background and returns at once, so run other tools (Click, Type, ...) and then call action=\"stop\" to finish and get the file path. The recording also ends by itself after max_duration seconds (default 30, max 60). fps is 1-10 (default 5). The GIF is downscaled to fit 1280x720 and does not include the mouse cursor. Only one recording runs at a time.",
        annotations(destructive_hint = false)
    )]
    async fn record(
        &self,
        Parameters(params): Parameters<RecordParams>,
    ) -> Result<CallToolResult, McpError> {
        let audit = begin_tool!("Record");
        let result = tokio::task::spawn_blocking(move || record::record(params))
            .await
            .unwrap_or_else(|e| Err(format!("Record tool panicked: {e}")));
        as_call_result(result, audit)
    }

    #[tool(
        name = "Snapshot",
        description = "Captures desktop state and a structured UI accessibility map. UI tree scanning defaults to the foreground window; use window for one fuzzy title match or scope=all for whole-desktop discovery. Element lines include generation-scoped ids and supported actions for InvokeElement. use_vision=true adds an annotated screenshot. To keep the response small, start with summary=true, then narrow with find (text in name or automation id) and/or role (control type). timeout_ms (range 100-30000) is a soft UIA scan budget; slow provider calls may overrun it (reported in the response); it defaults to 2000 for a single window and 8000 for scope=all, which has every window to walk.",
        annotations(read_only_hint = true, destructive_hint = false)
    )]
    async fn snapshot(
        &self,
        Parameters(params): Parameters<SnapshotParams>,
    ) -> Result<CallToolResult, McpError> {
        let audit = begin_tool!("Snapshot");
        if let Err(error) = snapshot::validate_params(&params) {
            return as_call_result(Err(error), audit);
        }
        let result = tokio::task::spawn_blocking(move || snapshot::snapshot(&params))
            .await
            .unwrap_or_else(|e| Err(format!("Snapshot tool panicked: {e}")));
        audit.finish(result.is_ok());
        match result {
            Ok(output) => {
                let mut content = vec![ContentBlock::text(output.text)];
                if let Some(png_bytes) = output.png_bytes {
                    content.push(ContentBlock::image(BASE64.encode(png_bytes), "image/png"));
                }
                Ok(CallToolResult::success(content))
            }
            Err(message) => Ok(CallToolResult::success(vec![ContentBlock::text(message)])),
        }
    }

    #[tool(
        name = "FileSystem",
        description = "Manages file system operations: 'read' (supports negative tail offsets), 'write', 'edit' (unique exact replacement), 'copy', 'move', 'delete' (supports recursive and dry_run), 'list', 'search' (glob plus optional content_pattern regex), and 'info'. Relative paths are resolved from the user's Desktop folder. Use absolute paths to access other locations."
    )]
    async fn file_system(
        &self,
        Parameters(params): Parameters<FileSystemParams>,
    ) -> Result<CallToolResult, McpError> {
        let audit = begin_tool!("FileSystem");
        let message = match tokio::task::spawn_blocking(move || filesystem::file_system(params))
            .await
        {
            Ok(message) => message,
            Err(error) => {
                return as_call_result(Err(format!("FileSystem tool panicked: {error}")), audit);
            }
        };
        let result = if text_succeeded(&message) {
            Ok(message)
        } else {
            Err(message)
        };
        as_call_result(result, audit)
    }

    #[tool(
        name = "Registry",
        description = "Read and write the Windows Registry. Keywords: regedit, registry key, HKEY, HKCU, HKLM, Windows settings, registry value. Use mode=\"get\" to read a value, mode=\"set\" to create/update a value, mode=\"delete\" to remove a value or key, mode=\"list\" to list values and sub-keys under a path. Paths use PowerShell format (e.g. \"HKCU:\\Software\\MyApp\", \"HKLM:\\SOFTWARE\\Microsoft\\Windows\\CurrentVersion\")."
    )]
    async fn registry(
        &self,
        Parameters(params): Parameters<RegistryParams>,
    ) -> Result<CallToolResult, McpError> {
        let audit = begin_tool!("Registry");
        let message = match tokio::task::spawn_blocking(move || registry::registry(params)).await {
            Ok(message) => message,
            Err(error) => {
                return as_call_result(Err(format!("Registry tool panicked: {error}")), audit);
            }
        };
        audit.finish(text_succeeded(&message));
        Ok(CallToolResult::success(vec![ContentBlock::text(message)]))
    }

    #[tool(
        name = "Scrape",
        description = "Fetch/scrape web page content from a URL. Keywords: scrape, fetch, browse, web, URL, extract, download, read webpage. Performs a lightweight HTTP request to the URL and returns the page content converted to Markdown.",
        annotations(read_only_hint = true, destructive_hint = false)
    )]
    async fn scrape(
        &self,
        Parameters(params): Parameters<ScrapeParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        let audit = begin_tool!("Scrape");
        let result = scrape::scrape(params, Some(&context.peer)).await;
        audit.finish(result.is_ok());
        match result {
            Ok(message) => Ok(CallToolResult::success(vec![ContentBlock::text(message)])),
            Err(message) => Ok(CallToolResult::error(vec![ContentBlock::text(message)])),
        }
    }

    #[tool(
        name = "PowerShell",
        description = "Shell/command execution. A comprehensive system tool for executing any PowerShell commands: navigate the file system, manage files and processes, and execute system-level operations."
    )]
    async fn power_shell(
        &self,
        Parameters(PowerShellParams { command, timeout }): Parameters<PowerShellParams>,
    ) -> Result<CallToolResult, McpError> {
        let audit = begin_tool!("PowerShell");
        let message = tokio::task::spawn_blocking(move || shell::powershell(&command, timeout))
            .await
            .unwrap_or_else(|e| format!("Response: Command execution failed: {e}\nStatus Code: 1"));
        audit.finish(shell::response_succeeded(&message));
        Ok(CallToolResult::success(vec![ContentBlock::text(message)]))
    }

    #[tool(
        name = "App",
        description = "Open/start/launch applications and manage windows. Four modes: 'launch' (opens an application by Start Menu name and waits for its window), 'launch_executable' (launches one executable path with separated argv and optional cwd), 'resize' (adjusts a named or active window), and 'switch' (brings a specific window into focus; needs headed=true, and is not needed for the other tools, which work on windows in the background). A launched window opens behind the user's unless headed=true. Set snapshot=true (launch/switch/resize) to get the window's Snapshot, element ids included, in the same response instead of calling Snapshot next."
    )]
    async fn app(
        &self,
        Parameters(params): Parameters<Headed<AppParams>>,
    ) -> Result<CallToolResult, McpError> {
        let audit = begin_tool!("App");
        let result = tokio::task::spawn_blocking(move || params.run(app::app).flatten())
            .await
            .unwrap_or_else(|e| Err(format!("App tool panicked: {e}")));
        audit.finish(result.is_ok());
        match result {
            Ok(message) => Ok(CallToolResult::success(vec![ContentBlock::text(message)])),
            Err(message) => Ok(CallToolResult::error(vec![ContentBlock::text(message)])),
        }
    }

    #[tool(
        name = "Clipboard",
        description = "Copy/paste clipboard operations. Keywords: copy, paste, cut, clipboard, text transfer. Use mode=\"get\" to read current clipboard content, mode=\"set\" to set clipboard text."
    )]
    async fn clipboard(
        &self,
        Parameters(ClipboardParams { mode, text }): Parameters<ClipboardParams>,
    ) -> Result<CallToolResult, McpError> {
        let audit = begin_tool!("Clipboard");
        let message = match tokio::task::spawn_blocking(move || {
            with_input_lock(|| clipboard::clipboard(mode, text))
        })
        .await
        {
            Ok(message) => message,
            Err(error) => {
                return as_call_result(Err(format!("Clipboard tool panicked: {error}")), audit);
            }
        };
        audit.finish(text_succeeded(&message));
        Ok(CallToolResult::success(vec![ContentBlock::text(message)]))
    }

    #[tool(
        name = "Notification",
        description = "Sends a Windows toast notification with a title and message."
    )]
    async fn notification(
        &self,
        Parameters(NotificationParams {
            title,
            message,
            app_id,
        }): Parameters<NotificationParams>,
    ) -> Result<CallToolResult, McpError> {
        let audit = begin_tool!("Notification");
        let result = match tokio::task::spawn_blocking(move || {
            notification::send_notification(&title, &message, &app_id)
        })
        .await
        {
            Ok(message) => message,
            Err(error) => {
                return as_call_result(Err(format!("Notification tool panicked: {error}")), audit);
            }
        };
        audit.finish(text_succeeded(&result));
        Ok(CallToolResult::success(vec![ContentBlock::text(result)]))
    }

    #[tool(
        name = "Process",
        description = "List and kill running processes. Use mode=\"list\" to list running processes with filtering and sorting options. Use mode=\"kill\" to terminate processes by PID or name."
    )]
    async fn process(
        &self,
        Parameters(params): Parameters<ProcessParams>,
    ) -> Result<CallToolResult, McpError> {
        let audit = begin_tool!("Process");
        let result = tokio::task::spawn_blocking(move || process::process(params))
            .await
            .unwrap_or_else(|e| Err(format!("Process tool panicked: {e}")));
        audit.finish(result.is_ok());
        match result {
            Ok(message) => Ok(CallToolResult::success(vec![ContentBlock::text(message)])),
            Err(message) => Ok(CallToolResult::error(vec![ContentBlock::text(message)])),
        }
    }
}

// `name` must be set explicitly: rmcp's default `Implementation::from_build_env()`
// bakes in `env!("CARGO_CRATE_NAME")` from rmcp's own build, not this crate's,
// so the server would otherwise report itself as "rmcp".
#[tool_handler(
    name = "windows-operation-cli",
    instructions = "Windows desktop automation MCP server. It works in the background: tools act through \
                    UI Automation, without moving the mouse, pressing keys or taking focus from the \
                    person at the computer. Work like this: Snapshot with window=<title> (summary, \
                    find or role keep it short), then InvokeElement or Type with the ids it lists, \
                    with wait_for when a result takes time. Windows need not be in front. Pass \
                    headed=true only for what has no such route, and only when the user agreed to \
                    it. When an error says the action may have taken effect, look before repeating."
)]
impl ServerHandler for WindowsOperationCliServer {}

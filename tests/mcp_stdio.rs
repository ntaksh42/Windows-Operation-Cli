#![cfg(windows)]

mod harness;

use harness::mcp::{McpServer, result_text};
use serde_json::{Value, json};
use std::path::Path;

fn assert_tool_error(response: &Value, expected_text: &str) {
    assert!(response.get("error").is_none(), "{response}");
    assert_eq!(response["result"]["isError"], json!(true), "{response}");
    let text = result_text(response);
    assert!(text.contains(expected_text), "{text}");
}

#[test]
fn mcp_contract_reports_failures_and_rejects_invalid_requests() {
    let mut server = McpServer::spawn("App,Click");

    let initialize = server.initialize();
    assert!(initialize.get("error").is_none(), "{initialize}");
    assert_eq!(
        initialize["result"]["serverInfo"]["name"], "desktop-operation",
        "{initialize}"
    );

    let tools = server.request(2, "tools/list", json!({}));
    let listed = tools["result"]["tools"].as_array().expect("tools array");
    assert!(
        listed.iter().any(|tool| tool["name"] == "Snapshot"),
        "{tools}"
    );

    // Input is something a call has to ask for.
    let headed: Vec<&str> = listed
        .iter()
        .filter(|tool| tool["inputSchema"]["properties"]["headed"].is_object())
        .filter_map(|tool| tool["name"].as_str())
        .collect();
    for name in ["Click", "Type", "Scroll", "Move", "Shortcut"] {
        assert!(headed.contains(&name), "{name} not in {headed:?}");
    }
    assert!(!headed.contains(&"Snapshot"), "{headed:?}");
    let shortcut = server.call_tool(30, "Shortcut", json!({"shortcut": "f24"}));
    assert_tool_error(&shortcut, "headed=true");

    let click = server.call_tool(3, "Click", json!({"loc": [10, 20]}));
    assert_tool_error(&click, "disabled");

    let missing = Path::new(env!("CARGO_MANIFEST_DIR")).join("__woc_mcp_missing_file__.txt");
    let read = server.call_tool(
        4,
        "FileSystem",
        json!({"mode": "read", "path": missing.to_string_lossy()}),
    );
    assert_tool_error(&read, "Error: File not found");
    let readable = Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml");
    let read = server.call_tool(
        8,
        "FileSystem",
        json!({"mode": "read", "path": readable.to_string_lossy()}),
    );
    assert_eq!(read["result"]["isError"], json!(false), "{read}");

    let timeout = server.call_tool(5, "Snapshot", json!({"timeout_ms": 1}));
    assert_tool_error(&timeout, "timeout_ms");

    let dom_without_tree = server.call_tool(
        6,
        "Snapshot",
        json!({"use_dom": true, "use_ui_tree": false}),
    );
    assert_tool_error(&dom_without_tree, "requires use_ui_tree");

    let screenshot = server.call_tool(
        7,
        "Screenshot",
        json!({"window": "not opened", "display": [0]}),
    );
    assert_tool_error(&screenshot, "cannot be combined");

    let missing_mode = server.call_tool(8, "FileSystem", json!({"path": "unused"}));
    assert_tool_error(&missing_mode, "missing field `mode`");
}

#[test]
fn an_app_call_that_did_nothing_is_an_error() {
    let mut server = McpServer::spawn("");
    server.initialize();
    let switch = server.call_tool(2, "App", json!({"mode": "switch", "name": "any"}));
    assert_tool_error(&switch, "headed=true");
    let unknown = "NoSuchWindowAnywhereOnThisDesktop";
    let resize = server.call_tool(
        3,
        "App",
        json!({"mode": "resize", "name": unknown, "window_size": [400, 300]}),
    );
    assert_tool_error(&resize, "not found");
}

//! MCP role end to end on real Windows Named Pipes: a Codex
//! session registered through the Proxy is visible through the
//! read-only MCP tools with live screen text from Core, the MCP
//! IPC role cannot reach write methods, and after Core stops the
//! same tools answer from saved data with source=files. Unique
//! pipe and temporary data directory; never touches a running
//! Core or user data.

#![cfg(windows)]

use std::time::{Duration, Instant};

use termlink_core::json::base64_encode;
use termlink_host::mcp::{parse_json, Value};
use termlink_host::protocol::{int_value, str_value};
use termlink_host::{run_core, CoreClient, CoreOptions, McpOptions, McpServer, Role};

fn unique_pipe() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    format!(r"\\.\pipe\termlink-mcp-test-{}-{nanos}", std::process::id())
}

fn connect_retry(pipe_name: &str, role: Role) -> CoreClient {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match CoreClient::connect(pipe_name, role) {
            Ok(client) => return client,
            Err(error) => {
                assert!(Instant::now() < deadline, "connect failed: {error}");
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    }
}

fn tool(server: &mut McpServer, name: &str, arguments: &str) -> Value {
    let line = format!(
        "{{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/call\",\"params\":{{\"name\":\"{name}\",\"arguments\":{arguments}}}}}"
    );
    let response = parse_json(&server.handle_line(&line).expect("response")).unwrap();
    assert_eq!(
        response.get("result").and_then(|r| r.get("isError")),
        Some(&Value::Bool(false)),
        "{response:?}"
    );
    response
        .get("result")
        .and_then(|r| r.get("structuredContent"))
        .cloned()
        .expect("structuredContent")
}

#[test]
fn mcp_reads_live_core_and_falls_back_to_files() {
    let pipe_name = unique_pipe();
    let data_dir = std::env::temp_dir().join(format!("termlink-mcp-itest-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&data_dir);
    let options = CoreOptions {
        pipe_name: pipe_name.clone(),
        data_dir: Some(data_dir.clone()),
        idle_exit: Duration::from_secs(60),
        lease_ttl: Duration::from_secs(120),
    };
    let core_thread = std::thread::spawn(move || run_core(&options));

    // Project definition through the GUI role, as the GUI syncs it.
    let mut gui = connect_retry(&pipe_name, Role::Gui);
    gui.request(
        "set_tab_state",
        &[(
            "tab_state_jsonl",
            str_value(
                "{\"kind\":\"project\",\"project_id\":\"proj-a\",\"name\":\"Alpha\",\"cwd\":\"C:\\\\work\\\\a\"}",
            ),
        )],
    )
    .expect("set tab state");

    // Codex session through the Proxy role with output.
    let mut proxy = connect_retry(&pipe_name, Role::Proxy);
    let registered = proxy
        .request(
            "register_codex_session",
            &[
                ("project_id", str_value("proj-a")),
                ("command", str_value("cargo test")),
                ("execution_id", str_value("exec-mcp-1")),
                ("codex_thread_id", str_value("thread-1")),
                ("cwd", str_value("C:\\work\\a")),
                ("cols", int_value(80)),
                ("rows", int_value(24)),
            ],
        )
        .expect("register");
    let codex_id = termlink_host::protocol::field_str(&registered, "session_id").to_string();
    let token = termlink_host::protocol::field_str(&registered, "token").to_string();
    proxy
        .request(
            "append_chunk",
            &[
                ("session_id", str_value(codex_id.clone())),
                ("token", str_value(token.clone())),
                ("stream", str_value("stdout")),
                (
                    "data_b64",
                    str_value(base64_encode(b"mcp-live-marker\r\nrunning...\r\n")),
                ),
            ],
        )
        .expect("append chunk");

    // The MCP IPC role itself is read-only at the dispatch layer.
    let mut mcp_client = connect_retry(&pipe_name, Role::Mcp);
    assert!(mcp_client.request("list_sessions", &[]).is_ok());
    for method in [
        "input",
        "interrupt",
        "create_human_session",
        "close_session",
        "rename_tab",
        "delete_history",
        "set_tab_state",
        "shutdown",
        "subscribe",
    ] {
        assert!(
            mcp_client.request(method, &[]).is_err(),
            "mcp role reached {method}"
        );
    }
    // And the Proxy role cannot read screens.
    assert!(proxy
        .request("get_screen", &[("session_id", str_value(codex_id.clone()))])
        .is_err());
    drop(mcp_client);

    // MCP tools against live Core.
    let mut server = McpServer::new(McpOptions {
        pipe_name: pipe_name.clone(),
        data_dir: Some(data_dir.clone()),
    });
    let status = tool(&mut server, "get_status", "{}");
    assert_eq!(status.get("source").and_then(|v| v.as_str()), Some("core"));
    let Value::Array(running) = status.get("running").cloned().unwrap() else {
        panic!("running not array")
    };
    assert_eq!(running.len(), 1);
    assert_eq!(
        running[0].get("command").and_then(|v| v.as_str()),
        Some("cargo test")
    );
    assert_eq!(
        running[0].get("project_name").and_then(|v| v.as_str()),
        Some("Alpha")
    );
    let screen_text = running[0]
        .get("screen")
        .and_then(|screen| screen.get("text"))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    assert!(screen_text.contains("mcp-live-marker"), "{screen_text}");

    let screen = tool(
        &mut server,
        "get_tab_screen",
        r#"{"tab_id":"codex:proj-a:thread-1","lines":10}"#,
    );
    assert_eq!(
        screen.get("screen").and_then(|s| s.get("available")),
        Some(&Value::Bool(true))
    );

    // Finish the session; history appears, screen still readable
    // from Core's retained VT state.
    proxy
        .request(
            "finish_session",
            &[
                ("session_id", str_value(codex_id.clone())),
                ("token", str_value(token)),
                ("exit_code", int_value(0)),
            ],
        )
        .expect("finish");
    let history = tool(&mut server, "list_history", r#"{"source":"codex"}"#);
    let Value::Array(list) = history.get("history").cloned().unwrap() else {
        panic!("history not array")
    };
    assert_eq!(list.len(), 1);
    assert_eq!(
        list[0].get("command").and_then(|v| v.as_str()),
        Some("cargo test")
    );
    let screen = tool(
        &mut server,
        "get_tab_screen",
        r#"{"tab_id":"codex:proj-a:thread-1"}"#,
    );
    assert_eq!(
        screen.get("screen").and_then(|s| s.get("available")),
        Some(&Value::Bool(true))
    );
    drop(server);
    drop(proxy);

    gui.request("shutdown", &[]).expect("shutdown");
    let outcome = core_thread.join().expect("core thread").expect("core run");
    assert_eq!(outcome, termlink_host::CoreOutcome::Stopped);
    drop(gui);

    // Core stopped: same tools answer from saved data.
    let mut server = McpServer::new(McpOptions {
        pipe_name: pipe_name.clone(),
        data_dir: Some(data_dir.clone()),
    });
    let tabs = tool(&mut server, "list_tabs", "{}");
    assert_eq!(tabs.get("source").and_then(|v| v.as_str()), Some("files"));
    assert_eq!(tabs.get("core_running"), Some(&Value::Bool(false)));
    let Value::Array(list) = tabs.get("tabs").cloned().unwrap() else {
        panic!("tabs not array")
    };
    assert_eq!(list.len(), 1);
    assert_eq!(
        list[0].get("state").and_then(|v| v.as_str()),
        Some("exited")
    );
    // No output body was recorded (default off), so the screen
    // is explicitly unavailable rather than silently empty.
    let screen = tool(
        &mut server,
        "get_tab_screen",
        r#"{"tab_id":"codex:proj-a:thread-1"}"#,
    );
    assert_eq!(
        screen.get("screen").and_then(|s| s.get("available")),
        Some(&Value::Bool(false))
    );

    let _ = std::fs::remove_dir_all(&data_dir);
}

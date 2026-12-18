//! M4 history end-to-end: shell integration capture through the
//! per-session inbox, Core ingestion, unified manual/Codex
//! history, pin/delete, recording exclusion and tab-state
//! persistence. Unique pipe and temp data dir; never touches a
//! running Core or user data.

#![cfg(windows)]

use std::time::{Duration, Instant};

use termlink_core::json::{base64_encode, JsonValue};
use termlink_host::protocol::{field_str, int_value, str_value};
use termlink_host::{run_core, CoreClient, CoreOptions, Role};

fn unique_pipe() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    format!(
        r"\\.\pipe\termlink-history-test-{}-{nanos}",
        std::process::id()
    )
}

fn connect_retry(pipe_name: &str, role: Role) -> CoreClient {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        match CoreClient::connect(pipe_name, role) {
            Ok(client) => return client,
            Err(error) => {
                assert!(Instant::now() < deadline, "connect: {error}");
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    }
}

fn history_jsonl(gui: &mut CoreClient, query: &str, source: &str) -> String {
    let response = gui
        .request(
            "list_history",
            &[
                ("query", str_value(query)),
                ("source", str_value(source)),
                ("limit", int_value(100)),
            ],
        )
        .expect("list_history");
    field_str(&response, "history_jsonl").to_string()
}

fn wait_history(gui: &mut CoreClient, needle: &str) -> String {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let jsonl = history_jsonl(gui, "", "");
        if jsonl.contains(needle) {
            return jsonl;
        }
        assert!(
            Instant::now() < deadline,
            "history never contained {needle}: {jsonl}"
        );
        std::thread::sleep(Duration::from_millis(250));
    }
}

#[test]
fn history_capture_and_unified_listing() {
    let pipe_name = unique_pipe();
    let data_dir =
        std::env::temp_dir().join(format!("termlink-history-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&data_dir);
    let options = CoreOptions {
        pipe_name: pipe_name.clone(),
        data_dir: Some(data_dir.clone()),
        idle_exit: Duration::from_secs(60),
        lease_ttl: Duration::from_secs(120),
    };
    let core_thread = std::thread::spawn(move || run_core(&options));
    let mut gui = connect_retry(&pipe_name, Role::Gui);

    let created = gui
        .request(
            "create_human_session",
            &[
                ("project_id", str_value("hist-proj")),
                ("cols", int_value(100)),
                ("rows", int_value(30)),
            ],
        )
        .expect("create human session");
    let human_id = field_str(&created, "session_id").to_string();

    let send = |gui: &mut CoreClient, text: &str| {
        gui.request(
            "input",
            &[
                ("session_id", str_value(human_id.clone())),
                ("data_b64", str_value(base64_encode(text.as_bytes()))),
            ],
        )
        .expect("input");
    };
    // Wait for the prompt/init script before typing.
    std::thread::sleep(Duration::from_secs(3));
    send(&mut gui, "Write-Output 'hist-marker-日本語'\r");
    let jsonl = wait_history(&mut gui, "hist-marker");
    assert!(jsonl.contains("日本語"), "{jsonl}");
    assert!(jsonl.contains("\"source\":\"manual\""), "{jsonl}");
    assert!(jsonl.contains("\"project_id\":\"hist-proj\""), "{jsonl}");
    assert!(jsonl.contains("\"exit_code\":0"), "{jsonl}");

    // Native failure then cmdlet success: the stale native exit
    // code must not leak into the cmdlet record.
    send(&mut gui, "cmd.exe /c exit 7\r");
    let jsonl = wait_history(&mut gui, "exit 7");
    assert!(jsonl.contains("\"exit_code\":7"), "{jsonl}");
    send(&mut gui, "Write-Output 'after-native'\r");
    let jsonl = wait_history(&mut gui, "after-native");
    let after_line = jsonl
        .lines()
        .find(|line| line.contains("after-native"))
        .expect("after-native record");
    assert!(after_line.contains("\"exit_code\":0"), "{after_line}");

    // Codex execution joins the same history, source=codex.
    let mut proxy = connect_retry(&pipe_name, Role::Proxy);
    let registered = proxy
        .request(
            "register_codex_session",
            &[
                ("project_id", str_value("hist-proj")),
                ("command", str_value("Write-Output 'codex-hist'")),
                ("execution_id", str_value("exec-hist-1")),
                ("cwd", str_value("")),
            ],
        )
        .expect("register codex");
    let codex_id = field_str(&registered, "session_id").to_string();
    let token = field_str(&registered, "token").to_string();
    proxy
        .request(
            "finish_session",
            &[
                ("session_id", str_value(codex_id)),
                ("token", str_value(token)),
                ("exit_code", int_value(3)),
            ],
        )
        .expect("finish codex");
    let jsonl = history_jsonl(&mut gui, "codex-hist", "codex");
    assert!(jsonl.contains("\"source\":\"codex\""), "{jsonl}");
    assert!(jsonl.contains("\"exit_code\":3"), "{jsonl}");

    // Proxy role cannot reach history APIs.
    assert!(proxy.request("list_history", &[]).is_err());

    // Pin then delete the manual marker record.
    let record_id = history_jsonl(&mut gui, "hist-marker", "")
        .lines()
        .next()
        .and_then(|line| termlink_core::HistoryRecord::from_line(line))
        .expect("marker record")
        .id;
    gui.request(
        "pin_history",
        &[
            ("record_id", str_value(record_id.clone())),
            ("pinned", JsonValue::Bool(true)),
        ],
    )
    .expect("pin");
    let jsonl = history_jsonl(&mut gui, "hist-marker", "");
    assert!(jsonl.contains("\"pinned\":true"), "{jsonl}");
    gui.request("delete_history", &[("record_id", str_value(record_id))])
        .expect("delete");
    assert!(!history_jsonl(&mut gui, "hist-marker", "").contains("hist-marker"));

    // Recording exclusion: paused filter blocks new capture.
    let filter = termlink_core::RecordingFilter {
        paused: true,
        excluded_projects: Vec::new(),
        excluded_substrings: Vec::new(),
    };
    gui.request(
        "set_recording_filter",
        &[("filter", str_value(filter.to_line()))],
    )
    .expect("set filter");
    let got = gui
        .request("get_recording_filter", &[])
        .expect("get filter");
    assert!(field_str(&got, "filter").contains("\"paused\":true"));
    send(&mut gui, "Write-Output 'excluded-marker'\r");
    std::thread::sleep(Duration::from_secs(3));
    assert!(!history_jsonl(&mut gui, "excluded-marker", "").contains("excluded-marker"));

    // Tab-state persistence round trip.
    let state_line =
        "{\"kind\":\"project\",\"project_id\":\"hist-proj\",\"name\":\"hist-proj\",\"cwd\":\"\"}";
    gui.request(
        "set_tab_state",
        &[("tab_state_jsonl", str_value(state_line))],
    )
    .expect("set tab state");
    let got = gui.request("get_tab_state", &[]).expect("get tab state");
    assert_eq!(field_str(&got, "tab_state_jsonl"), state_line);

    gui.request("shutdown", &[]).expect("shutdown");
    let _ = core_thread.join();
    let _ = std::fs::remove_dir_all(&data_dir);
}

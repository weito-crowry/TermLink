//! N2 integration test: the real Proxy registers with Core,
//! streams chunks for the automatic tab, receives a GUI
//! interrupt through control polling, and reports exit codes.
//! Unique pipe name and temporary data directory; never touches
//! a running Core or user data. The real Codex hook path (new
//! definition trust) is X6 and is not exercised here.

#![cfg(windows)]

use std::time::{Duration, Instant};

use termlink_host::protocol::{field_int, field_str, int_value, str_value};
use termlink_host::{run_core, CoreClient, CoreOptions, Role, SnapshotBundle};
use termlink_proxy::runner::{run_proxy, ProxyOptions};

fn unique_pipe(tag: &str) -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    format!(r"\\.\pipe\termlink-n2-{tag}-{}-{nanos}", std::process::id())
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

fn pwsh_available() -> bool {
    std::process::Command::new("pwsh.exe")
        .args(["-NoLogo", "-NoProfile", "-Command", "exit 0"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

#[test]
fn proxy_registers_streams_and_finishes() {
    if !pwsh_available() {
        return;
    }
    let pipe_name = unique_pipe("stream");
    let data_dir = std::env::temp_dir().join(format!("termlink-n2-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&data_dir);
    let options = CoreOptions {
        pipe_name: pipe_name.clone(),
        data_dir: Some(data_dir.clone()),
        idle_exit: Duration::from_secs(60),
        lease_ttl: Duration::from_secs(120),
    };
    let core_thread = std::thread::spawn(move || run_core(&options));
    let mut gui = connect_retry(&pipe_name, Role::Gui);
    // Global lifecycle subscription for automatic tabs.
    gui.request(
        "subscribe",
        &[("session_id", str_value("*")), ("after_seq", int_value(-1))],
    )
    .expect("global subscribe");

    let mut proxy_options =
        ProxyOptions::new("Write-Output 'n2-marker-456'; exit 3", "exec-n2-stream");
    proxy_options.project_id = "test".into();
    proxy_options.data_dir = Some(data_dir.clone());
    proxy_options.relay_stdin = false;
    proxy_options.core_pipe = Some(pipe_name.clone());
    proxy_options.codex_thread_id = "thread-n2".into();
    proxy_options.rewritten_command =
        "termlink proxy --execution-id exec-n2-stream --command marker; exit $LASTEXITCODE".into();
    let outcome = run_proxy(&proxy_options);
    assert_eq!(outcome.exit_code, 3);
    assert!(outcome.core_connected, "proxy should register with Core");

    // GUI sees the session and its aggregated automatic tab.
    let listed = gui.request("list_sessions", &[]).expect("list");
    let sessions = field_str(&listed, "sessions_jsonl").to_string();
    let tabs = field_str(&listed, "tabs_jsonl").to_string();
    assert!(sessions.contains("exec-n2-stream"), "{sessions}");
    assert!(sessions.contains("\"state\":\"exited\""), "{sessions}");
    assert!(sessions.contains("\"exit_code\":3"), "{sessions}");
    assert!(tabs.contains("thread-n2"), "{tabs}");
    assert!(tabs.contains("\"kind\":\"codex\""), "{tabs}");
    // M6: original/rewritten correspondence reaches the ledger
    // and the unified history.
    assert!(sessions.contains("rewritten_command"), "{sessions}");
    assert!(sessions.contains("proxy --execution-id"), "{sessions}");
    let history = gui
        .request(
            "list_history",
            &[
                ("query", str_value("n2-marker-456")),
                ("source", str_value("codex")),
                ("limit", int_value(10)),
            ],
        )
        .expect("history");
    let history_jsonl = field_str(&history, "history_jsonl");
    assert!(
        history_jsonl.contains("rewritten_command"),
        "{history_jsonl}"
    );

    // Mid-join snapshot shows the streamed output.
    let session_id = sessions
        .lines()
        .find(|line| line.contains("exec-n2-stream"))
        .and_then(|line| {
            termlink_core::json::decode_object(line)
                .ok()
                .and_then(|object| {
                    object
                        .get("session_id")
                        .and_then(|value| value.as_str())
                        .map(str::to_string)
                })
        })
        .expect("session id in ledger");
    let subscribed = gui
        .request(
            "subscribe",
            &[
                ("session_id", str_value(session_id)),
                ("after_seq", int_value(-1)),
            ],
        )
        .expect("subscribe");
    let bundle =
        SnapshotBundle::from_text(field_str(&subscribed, "snapshot")).expect("snapshot parses");
    assert!(
        bundle
            .current
            .lines
            .iter()
            .any(|line| line.text.contains("n2-marker-456")),
        "snapshot should contain streamed output"
    );

    gui.request("shutdown", &[]).expect("shutdown");
    let outcome = core_thread.join().expect("core thread").expect("core run");
    assert_eq!(outcome, termlink_host::CoreOutcome::Stopped);
    let _ = std::fs::remove_dir_all(&data_dir);
}

#[test]
fn gui_interrupt_terminates_proxy_child() {
    if !pwsh_available() {
        return;
    }
    let pipe_name = unique_pipe("interrupt");
    let data_dir =
        std::env::temp_dir().join(format!("termlink-n2-int-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&data_dir);
    let options = CoreOptions {
        pipe_name: pipe_name.clone(),
        data_dir: Some(data_dir.clone()),
        idle_exit: Duration::from_secs(60),
        lease_ttl: Duration::from_secs(120),
    };
    let core_thread = std::thread::spawn(move || run_core(&options));
    let mut gui = connect_retry(&pipe_name, Role::Gui);

    let mut proxy_options = ProxyOptions::new(
        "Write-Output 'n2-long-running'; Start-Sleep -Seconds 60",
        "exec-n2-interrupt",
    );
    proxy_options.project_id = "test".into();
    proxy_options.data_dir = Some(data_dir.clone());
    proxy_options.relay_stdin = false;
    proxy_options.core_pipe = Some(pipe_name.clone());
    let proxy_thread = std::thread::spawn(move || run_proxy(&proxy_options));

    // Wait for registration, then interrupt from the GUI role.
    let deadline = Instant::now() + Duration::from_secs(20);
    let session_id = loop {
        let listed = gui.request("list_sessions", &[]).expect("list");
        let sessions = field_str(&listed, "sessions_jsonl").to_string();
        if let Some(id) = sessions
            .lines()
            .find(|line| line.contains("exec-n2-interrupt"))
            .and_then(|line| {
                termlink_core::json::decode_object(line)
                    .ok()
                    .and_then(|object| {
                        object
                            .get("session_id")
                            .and_then(|value| value.as_str())
                            .map(str::to_string)
                    })
            })
        {
            break id;
        }
        assert!(Instant::now() < deadline, "proxy never registered");
        std::thread::sleep(Duration::from_millis(100));
    };
    gui.request(
        "interrupt",
        &[("session_id", str_value(session_id.clone()))],
    )
    .expect("interrupt");

    let outcome = proxy_thread.join().expect("proxy thread");
    assert!(outcome.core_connected);
    assert!(outcome.interrupted, "interrupt should be recorded");
    assert_eq!(outcome.exit_code, 130);

    let listed = gui.request("list_sessions", &[]).expect("list");
    let sessions = field_str(&listed, "sessions_jsonl");
    assert!(sessions.contains("\"exit_code\":130"), "{sessions}");
    let _ = field_int(&listed, "protocol_version");

    gui.request("shutdown", &[]).expect("shutdown");
    let outcome = core_thread.join().expect("core thread").expect("core run");
    assert_eq!(outcome, termlink_host::CoreOutcome::Stopped);
    let _ = std::fs::remove_dir_all(&data_dir);
}

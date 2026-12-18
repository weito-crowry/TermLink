//! N3 GUI reconnect and shared tab space: a human session owned
//! by Core survives the GUI connection dropping, a reconnecting
//! GUI restores it from list + snapshot, and Codex registrations
//! arrive on the global subscription as automatic tabs without
//! focus theft, chunks included.

#![cfg(windows)]

use std::time::{Duration, Instant};

use termlink_core::json::base64_encode;
use termlink_host::protocol::{field_str, int_value, str_value};
use termlink_host::{run_core, CoreClient, CoreOptions, Role, SnapshotBundle, TabGroup};

fn unique_pipe() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    format!(
        r"\\.\\pipe\\termlink-reconnect-test-{}-{nanos}",
        std::process::id()
    )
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

#[test]
fn gui_reconnect_restores_human_tab_and_codex_auto_tab() {
    let pipe_name = unique_pipe();
    let data_dir =
        std::env::temp_dir().join(format!("termlink-reconnect-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&data_dir);
    let options = CoreOptions {
        pipe_name: pipe_name.clone(),
        data_dir: Some(data_dir.clone()),
        idle_exit: Duration::from_secs(60),
        lease_ttl: Duration::from_secs(120),
    };
    let core_thread = std::thread::spawn(move || run_core(&options));

    // First GUI: create a Core-owned human session and produce
    // output, then disconnect (simulating GUI exit).
    let human_id = {
        let mut gui = connect_retry(&pipe_name, Role::Gui);
        let created = gui
            .request(
                "create_human_session",
                &[
                    ("project_id", str_value("test")),
                    ("cols", int_value(80)),
                    ("rows", int_value(24)),
                ],
            )
            .expect("create human session");
        let human_id = field_str(&created, "session_id").to_string();
        gui.request(
            "input",
            &[
                ("session_id", str_value(human_id.clone())),
                (
                    "data_b64",
                    str_value(base64_encode(b"Write-Output 'reconnect-marker-456'\r")),
                ),
            ],
        )
        .expect("input");
        human_id
    };

    // Second GUI: global subscription first, then list + snapshot
    // restore, exactly as the N3 GUI does.
    let mut gui = connect_retry(&pipe_name, Role::Gui);
    let mut events = connect_retry(&pipe_name, Role::Gui);
    events
        .request(
            "subscribe",
            &[("session_id", str_value("*")), ("after_seq", int_value(-1))],
        )
        .expect("global subscribe");

    let deadline = Instant::now() + Duration::from_secs(20);
    let mut restored = false;
    while Instant::now() < deadline {
        let listed = gui.request("list_sessions", &[]).expect("list");
        let tabs: Vec<TabGroup> = field_str(&listed, "tabs_jsonl")
            .lines()
            .filter_map(TabGroup::from_line)
            .collect();
        assert!(
            tabs.iter()
                .any(|tab| tab.latest_session_id == human_id && tab.visible),
            "human tab missing after reconnect: {tabs:?}"
        );
        let subscribed = gui
            .request(
                "subscribe",
                &[
                    ("session_id", str_value(human_id.clone())),
                    ("after_seq", int_value(-1)),
                ],
            )
            .expect("subscribe snapshot");
        let bundle =
            SnapshotBundle::from_text(field_str(&subscribed, "snapshot")).expect("snapshot");
        if bundle
            .current
            .lines
            .iter()
            .any(|line| line.text.contains("reconnect-marker-456"))
        {
            restored = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    assert!(restored, "snapshot after reconnect never showed marker");

    // Codex registration arrives as an automatic tab event with
    // focus:false, and its chunks arrive on the same global
    // subscription.
    let mut proxy = connect_retry(&pipe_name, Role::Proxy);
    let registered = proxy
        .request(
            "register_codex_session",
            &[
                ("project_id", str_value("test")),
                ("codex_thread_id", str_value("thread-1")),
                ("command", str_value("Write-Output 'auto-tab'")),
                ("execution_id", str_value("exec-reconnect-1")),
                ("cols", int_value(80)),
                ("rows", int_value(24)),
            ],
        )
        .expect("register codex");
    let codex_id = field_str(&registered, "session_id").to_string();
    let token = field_str(&registered, "token").to_string();
    proxy
        .request(
            "append_chunk",
            &[
                ("session_id", str_value(codex_id.clone())),
                ("token", str_value(token.clone())),
                ("stream", str_value("stdout")),
                ("data_b64", str_value(base64_encode(b"auto-tab\r\n"))),
            ],
        )
        .expect("append");

    let mut saw_registered = false;
    let mut saw_chunk = false;
    for event in events.drain_events() {
        match field_str(&event, "event") {
            "session_registered" if field_str(&event, "session_id") == codex_id => {
                saw_registered = true;
                assert_eq!(
                    event.get("focus"),
                    Some(&termlink_core::json::JsonValue::Bool(false))
                );
            }
            "chunk" if field_str(&event, "session_id") == codex_id => {
                saw_chunk = true;
            }
            _ => {}
        }
    }
    let deadline = Instant::now() + Duration::from_secs(10);
    while !(saw_registered && saw_chunk) && Instant::now() < deadline {
        match events.read_event() {
            Ok(Some(event)) => match field_str(&event, "event") {
                "session_registered" if field_str(&event, "session_id") == codex_id => {
                    saw_registered = true;
                }
                "chunk" if field_str(&event, "session_id") == codex_id => {
                    saw_chunk = true;
                }
                _ => {}
            },
            _ => break,
        }
    }
    assert!(saw_registered, "automatic tab event not received");
    assert!(saw_chunk, "codex chunk not received on global subscription");

    proxy
        .request(
            "finish_session",
            &[
                ("session_id", str_value(codex_id)),
                ("token", str_value(token)),
                ("exit_code", int_value(0)),
            ],
        )
        .expect("finish");
    gui.request("close_session", &[("session_id", str_value(human_id))])
        .expect("close human");
    gui.request("shutdown", &[]).expect("shutdown");
    let outcome = core_thread.join().expect("core thread").expect("core run");
    assert_eq!(outcome, termlink_host::CoreOutcome::Stopped);
    let _ = std::fs::remove_dir_all(&data_dir);
}

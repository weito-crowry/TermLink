//! End-to-end Core IPC test on real Windows Named Pipes:
//! GUI-role human session ownership, Proxy-role registration with
//! token binding, role separation, snapshot subscription and
//! clean shutdown. Uses a unique pipe name and a temporary data
//! directory so it never touches a running Core or user data.

#![cfg(windows)]

use std::time::{Duration, Instant};

use termlink_core::json::{base64_encode, JsonValue};
use termlink_host::protocol::{field_int, field_str, int_value, str_value};
use termlink_host::{run_core, CoreClient, CoreOptions, Role, SnapshotBundle};

fn unique_pipe() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    format!(
        r"\\.\pipe\termlink-core-test-{}-{nanos}",
        std::process::id()
    )
}

#[test]
fn core_ipc_end_to_end() {
    let pipe_name = unique_pipe();
    let data_dir = std::env::temp_dir().join(format!("termlink-core-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&data_dir);
    let options = CoreOptions {
        pipe_name: pipe_name.clone(),
        data_dir: Some(data_dir.clone()),
        idle_exit: Duration::from_secs(60),
        lease_ttl: Duration::from_secs(120),
    };
    let core_thread = std::thread::spawn(move || run_core(&options));

    // GUI connection (same user) and ping.
    let mut gui = connect_retry(&pipe_name, Role::Gui);
    let pong = gui.request("ping", &[]).expect("ping");
    assert_eq!(field_int(&pong, "protocol_version"), 1);

    // Human session owned by Core.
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
    assert!(!human_id.is_empty());

    gui.request(
        "input",
        &[
            ("session_id", str_value(human_id.clone())),
            (
                "data_b64",
                str_value(base64_encode(b"Write-Output 'core-marker-123'\r")),
            ),
        ],
    )
    .expect("input");

    // Snapshot subscription eventually shows the marker, proving
    // Core pumped the ConPTY output into its VT state.
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut seen = false;
    while Instant::now() < deadline {
        let subscribed = gui
            .request(
                "subscribe",
                &[
                    ("session_id", str_value(human_id.clone())),
                    ("after_seq", int_value(-1)),
                ],
            )
            .expect("subscribe");
        let bundle =
            SnapshotBundle::from_text(field_str(&subscribed, "snapshot")).expect("snapshot parses");
        if bundle
            .current
            .lines
            .iter()
            .any(|line| line.text.contains("core-marker-123"))
        {
            seen = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    assert!(seen, "human session output never reached Core VT state");

    // Proxy connection: register, append, finish with token.
    let mut proxy = connect_retry(&pipe_name, Role::Proxy);
    let registered = proxy
        .request(
            "register_codex_session",
            &[
                ("project_id", str_value("test")),
                ("command", str_value("Write-Output 'codex-marker'")),
                ("execution_id", str_value("exec-test-1")),
                ("cols", int_value(80)),
                ("rows", int_value(24)),
            ],
        )
        .expect("register codex session");
    let codex_id = field_str(&registered, "session_id").to_string();
    let token = field_str(&registered, "token").to_string();
    assert!(!token.is_empty());

    // Role separation: Proxy cannot reach human APIs.
    assert!(proxy
        .request("create_human_session", &[("project_id", str_value("x"))])
        .is_err());
    assert!(proxy.request("list_sessions", &[]).is_err());
    assert!(proxy.request("shutdown", &[]).is_err());

    // Token binding: wrong token is rejected.
    assert!(proxy
        .request(
            "append_chunk",
            &[
                ("session_id", str_value(codex_id.clone())),
                ("token", str_value("wrong-token")),
                ("stream", str_value("stdout")),
                ("data_b64", str_value(base64_encode(b"nope\r\n"))),
            ],
        )
        .is_err());

    let appended = proxy
        .request(
            "append_chunk",
            &[
                ("session_id", str_value(codex_id.clone())),
                ("token", str_value(token.clone())),
                ("stream", str_value("stdout")),
                (
                    "data_b64",
                    str_value(base64_encode("codex-marker\r\n".as_bytes())),
                ),
            ],
        )
        .expect("append chunk");
    assert_eq!(field_int(&appended, "seq"), 1);

    // GUI sees both sessions in the ledger.
    let listed = gui.request("list_sessions", &[]).expect("list");
    let jsonl = field_str(&listed, "sessions_jsonl");
    assert!(jsonl.contains(&human_id), "{jsonl}");
    assert!(jsonl.contains(&codex_id), "{jsonl}");

    // GUI input to a Codex session without the human lease is
    // denied instead of mixing silently.
    assert!(gui
        .request(
            "input",
            &[
                ("session_id", str_value(codex_id.clone())),
                ("data_b64", str_value(base64_encode(b"hello\r"))),
            ],
        )
        .is_err());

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

    gui.request("close_session", &[("session_id", str_value(human_id))])
        .expect("close human session");

    gui.request("shutdown", &[]).expect("shutdown");
    let outcome = core_thread.join().expect("core thread").expect("core run");
    assert_eq!(outcome, termlink_host::CoreOutcome::Stopped);

    // Ledger persisted under the data directory.
    let ledger_text =
        std::fs::read_to_string(data_dir.join("core").join("sessions.jsonl")).expect("ledger");
    assert!(ledger_text.contains(&codex_id));
    let _ = std::fs::remove_dir_all(&data_dir);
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

// Keep JsonValue referenced for the fields slices above.
#[allow(dead_code)]
fn _anchor(value: JsonValue) -> JsonValue {
    value
}

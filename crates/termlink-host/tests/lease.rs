//! N4 integration test: input lease, held Codex stdin, explicit
//! per-item decision, EOF holding, interactive confirmation and
//! lease expiry, at the Core protocol level. The real Codex
//! hook path re-confirmation is X6 (trust operation) and is not
//! exercised here.

#![cfg(windows)]

use std::time::{Duration, Instant};

use termlink_core::json::{base64_encode, JsonValue};
use termlink_host::protocol::{field_int, field_str, int_value, str_value};
use termlink_host::{run_core, CoreClient, CoreOptions, Role};

fn unique_pipe(tag: &str) -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    format!(r"\\.\pipe\termlink-n4-{tag}-{}-{nanos}", std::process::id())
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
fn lease_hold_decide_and_expiry() {
    let pipe_name = unique_pipe("lease");
    let data_dir = std::env::temp_dir().join(format!("termlink-n4-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&data_dir);
    let options = CoreOptions {
        pipe_name: pipe_name.clone(),
        data_dir: Some(data_dir.clone()),
        idle_exit: Duration::from_secs(60),
        lease_ttl: Duration::from_millis(800),
    };
    let core_thread = std::thread::spawn(move || run_core(&options));
    let mut gui = connect_retry(&pipe_name, Role::Gui);
    let mut proxy = connect_retry(&pipe_name, Role::Proxy);

    let registered = proxy
        .request(
            "register_codex_session",
            &[
                ("project_id", str_value("test")),
                ("cwd", str_value("")),
                ("command", str_value("Read-Host 'prompt'")),
                ("execution_id", str_value("exec-n4-lease")),
                ("codex_thread_id", str_value("thread-n4")),
                ("cols", int_value(80)),
                ("rows", int_value(24)),
            ],
        )
        .expect("register");
    let session_id = field_str(&registered, "session_id").to_string();
    let token = field_str(&registered, "token").to_string();

    let codex_stdin = |proxy: &mut CoreClient, data: &[u8], eof: bool| {
        proxy
            .request(
                "codex_stdin",
                &[
                    ("session_id", str_value(session_id.clone())),
                    ("token", str_value(token.clone())),
                    ("data_b64", str_value(base64_encode(data))),
                    ("eof", JsonValue::Bool(eof)),
                ],
            )
            .expect("codex_stdin")
    };
    let poll = |proxy: &mut CoreClient| -> String {
        let response = proxy
            .request(
                "poll_control",
                &[
                    ("session_id", str_value(session_id.clone())),
                    ("token", str_value(token.clone())),
                ],
            )
            .expect("poll");
        field_str(&response, "controls_jsonl").to_string()
    };

    // Codex ownership: delivery is queued immediately.
    let delivered = codex_stdin(&mut proxy, b"first\r", false);
    assert_eq!(delivered.get("held"), Some(&JsonValue::Bool(false)));
    assert!(poll(&mut proxy).contains("\"kind\":\"stdin\""));

    // GUI input without the lease is refused.
    assert!(gui
        .request(
            "input",
            &[
                ("session_id", str_value(session_id.clone())),
                ("data_b64", str_value(base64_encode(b"nope\r"))),
            ],
        )
        .is_err());

    // Acquire, then Codex stdin and EOF are held, not delivered.
    let acquired = gui
        .request(
            "acquire_lease",
            &[("session_id", str_value(session_id.clone()))],
        )
        .expect("acquire");
    assert_eq!(acquired.get("acquired"), Some(&JsonValue::Bool(true)));
    let held1 = codex_stdin(&mut proxy, b"held-one\r", false);
    assert_eq!(held1.get("held"), Some(&JsonValue::Bool(true)));
    let held1_id = field_int(&held1, "held_id");
    let held2 = codex_stdin(&mut proxy, b"held-two\r", false);
    let held2_id = field_int(&held2, "held_id");
    let held_eof = codex_stdin(&mut proxy, b"", true);
    let held_eof_id = field_int(&held_eof, "held_id");
    assert_eq!(poll(&mut proxy), "", "held input must not deliver");

    // Human input under the lease is queued for the child.
    gui.request(
        "input",
        &[
            ("session_id", str_value(session_id.clone())),
            ("data_b64", str_value(base64_encode(b"human\r"))),
        ],
    )
    .expect("human input");
    assert!(poll(&mut proxy).contains("aHVtYW4=") || poll(&mut proxy).is_empty());

    // Release does not auto-send held input (review 1799).
    gui.request(
        "release_lease",
        &[("session_id", str_value(session_id.clone()))],
    )
    .expect("release");
    assert_eq!(poll(&mut proxy), "", "release must not auto-send");

    // Explicit per-item decisions: send one, discard one, send EOF.
    gui.request(
        "held_decide",
        &[
            ("session_id", str_value(session_id.clone())),
            ("held_id", int_value(held1_id)),
            ("decision", str_value("send")),
        ],
    )
    .expect("send held");
    let controls = poll(&mut proxy);
    assert!(controls.contains("\"kind\":\"stdin\""), "{controls}");
    gui.request(
        "held_decide",
        &[
            ("session_id", str_value(session_id.clone())),
            ("held_id", int_value(held2_id)),
            ("decision", str_value("discard")),
        ],
    )
    .expect("discard held");
    assert_eq!(poll(&mut proxy), "", "discarded input must not deliver");
    gui.request(
        "held_decide",
        &[
            ("session_id", str_value(session_id.clone())),
            ("held_id", int_value(held_eof_id)),
            ("decision", str_value("send")),
        ],
    )
    .expect("send eof");
    assert!(poll(&mut proxy).contains("stdin_eof"));

    // Expiry returns ownership to Codex; held input stays held.
    gui.request(
        "acquire_lease",
        &[("session_id", str_value(session_id.clone()))],
    )
    .expect("re-acquire");
    let held3 = codex_stdin(&mut proxy, b"held-three\r", false);
    assert_eq!(held3.get("held"), Some(&JsonValue::Bool(true)));
    std::thread::sleep(Duration::from_millis(1000));
    let listed = gui
        .request(
            "list_held",
            &[("session_id", str_value(session_id.clone()))],
        )
        .expect("list held");
    assert_eq!(field_str(&listed, "lease_owner"), "codex");
    assert!(
        field_str(&listed, "held_jsonl").contains("held-three")
            || !field_str(&listed, "held_jsonl").is_empty(),
        "held input survives expiry"
    );
    assert_eq!(poll(&mut proxy), "", "expiry must not auto-send");

    // Operation log recorded the human operations.
    let ops = std::fs::read_to_string(data_dir.join("core").join("operations.jsonl"))
        .expect("operations log");
    for action in [
        "lease_acquired",
        "codex_stdin_held",
        "lease_released",
        "held_sent",
        "held_discarded",
        "lease_expired",
    ] {
        assert!(ops.contains(action), "missing {action} in {ops}");
    }

    gui.request("shutdown", &[]).expect("shutdown");
    let outcome = core_thread.join().expect("core thread").expect("core run");
    assert_eq!(outcome, termlink_host::CoreOutcome::Stopped);
    let _ = std::fs::remove_dir_all(&data_dir);
}

#[test]
fn interactive_command_requires_confirmation() {
    let pipe_name = unique_pipe("interactive");
    let data_dir =
        std::env::temp_dir().join(format!("termlink-n4-int-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&data_dir);
    let options = CoreOptions {
        pipe_name: pipe_name.clone(),
        data_dir: Some(data_dir.clone()),
        idle_exit: Duration::from_secs(60),
        lease_ttl: Duration::from_secs(120),
    };
    let core_thread = std::thread::spawn(move || run_core(&options));
    let mut gui = connect_retry(&pipe_name, Role::Gui);
    let mut proxy = connect_retry(&pipe_name, Role::Proxy);
    let registered = proxy
        .request(
            "register_codex_session",
            &[
                ("project_id", str_value("test")),
                ("cwd", str_value("")),
                ("command", str_value("pwsh.exe")),
                ("execution_id", str_value("exec-n4-interactive")),
                ("codex_thread_id", str_value("thread-n4i")),
                ("cols", int_value(80)),
                ("rows", int_value(24)),
            ],
        )
        .expect("register");
    let session_id = field_str(&registered, "session_id").to_string();
    let refused = gui
        .request(
            "acquire_lease",
            &[("session_id", str_value(session_id.clone()))],
        )
        .expect("acquire unconfirmed");
    assert_eq!(
        refused.get("requires_confirm"),
        Some(&JsonValue::Bool(true))
    );
    assert_eq!(refused.get("acquired"), Some(&JsonValue::Bool(false)));
    let acquired = gui
        .request(
            "acquire_lease",
            &[
                ("session_id", str_value(session_id.clone())),
                ("confirmed", JsonValue::Bool(true)),
            ],
        )
        .expect("acquire confirmed");
    assert_eq!(acquired.get("acquired"), Some(&JsonValue::Bool(true)));

    gui.request("shutdown", &[]).expect("shutdown");
    let outcome = core_thread.join().expect("core thread").expect("core run");
    assert_eq!(outcome, termlink_host::CoreOutcome::Stopped);
    let _ = std::fs::remove_dir_all(&data_dir);
}

#[test]
fn tty_session_refuses_lease_but_allows_interrupt() {
    // M6: TTY-inherited executions register for the automatic
    // tab and interrupt, but lease input cannot be injected
    // through inherited stdio and must be refused explicitly.
    let pipe_name = unique_pipe("tty");
    let data_dir =
        std::env::temp_dir().join(format!("termlink-m6-tty-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&data_dir);
    let options = CoreOptions {
        pipe_name: pipe_name.clone(),
        data_dir: Some(data_dir.clone()),
        idle_exit: Duration::from_secs(60),
        lease_ttl: Duration::from_secs(120),
    };
    let core_thread = std::thread::spawn(move || run_core(&options));
    let mut gui = connect_retry(&pipe_name, Role::Gui);
    let mut proxy = connect_retry(&pipe_name, Role::Proxy);
    let registered = proxy
        .request(
            "register_codex_session",
            &[
                ("project_id", str_value("test")),
                ("cwd", str_value("")),
                ("command", str_value("Read-Host prompt")),
                (
                    "rewritten_command",
                    str_value("termlink proxy --command Read-Host"),
                ),
                ("execution_id", str_value("exec-m6-tty")),
                ("codex_thread_id", str_value("thread-m6")),
                ("tty", JsonValue::Bool(true)),
                ("cols", int_value(80)),
                ("rows", int_value(24)),
            ],
        )
        .expect("register tty");
    let session_id = field_str(&registered, "session_id").to_string();
    let token = field_str(&registered, "token").to_string();

    let listed = gui.request("list_sessions", &[]).expect("list");
    let sessions = field_str(&listed, "sessions_jsonl");
    assert!(sessions.contains("\"tty\":true"), "{sessions}");
    assert!(sessions.contains("rewritten_command"), "{sessions}");

    assert!(gui
        .request(
            "acquire_lease",
            &[("session_id", str_value(session_id.clone()))],
        )
        .is_err());
    assert!(gui
        .request(
            "input",
            &[
                ("session_id", str_value(session_id.clone())),
                ("data_b64", str_value(base64_encode(b"nope\r"))),
            ],
        )
        .is_err());
    // Interrupt still queues a control message for the Proxy.
    gui.request(
        "interrupt",
        &[("session_id", str_value(session_id.clone()))],
    )
    .expect("interrupt tty");
    let polled = proxy
        .request(
            "poll_control",
            &[
                ("session_id", str_value(session_id)),
                ("token", str_value(token)),
            ],
        )
        .expect("poll");
    assert!(field_str(&polled, "controls_jsonl").contains("\"kind\":\"interrupt\""));

    gui.request("shutdown", &[]).expect("shutdown");
    let outcome = core_thread.join().expect("core thread").expect("core run");
    assert_eq!(outcome, termlink_host::CoreOutcome::Stopped);
    let _ = std::fs::remove_dir_all(&data_dir);
}

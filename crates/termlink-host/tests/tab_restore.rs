//! Tab restore through Core (2026-12-26): a human tab that
//! cd's away and changes its environment reports the diff
//! through the shell-integration inbox, Core persists it
//! per stable tab id, `get_tab_env` serves it to the GUI,
//! and restarting the ended tab recovers the directory and
//! environment. A recorded directory that has been deleted
//! falls back explicitly, and closing the tab deletes the
//! record. Unique pipe and temp data dir; never touches a
//! running Core or user data.

#![cfg(windows)]

use std::path::PathBuf;
use std::time::{Duration, Instant};

use termlink_core::json::base64_encode;
use termlink_host::protocol::{field_str, int_value, str_value};
use termlink_host::{run_core, CoreClient, CoreOptions, Role};

fn unique_pipe() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    format!(
        r"\\.\pipe\termlink-tab-restore-test-{}-{nanos}",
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

fn wait_until(secs: u64, mut check: impl FnMut() -> bool, what: &str) {
    let deadline = Instant::now() + Duration::from_secs(secs);
    while Instant::now() < deadline {
        if check() {
            return;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    panic!("timed out waiting for {what}");
}

#[test]
fn tab_restart_recovers_cwd_and_env_through_core() {
    std::env::set_var("TL_HOST_RESTORE_CHANGED", "parent");
    std::env::set_var("TL_HOST_RESTORE_DELETED", "parent");
    std::env::remove_var("TL_HOST_RESTORE_ADDED");

    let base =
        std::env::temp_dir().join(format!("termlink-host-tab-restore-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let root = base.join("root");
    let sub = root.join("sub");
    let data_dir = base.join("data");
    std::fs::create_dir_all(&sub).unwrap();

    let pipe_name = unique_pipe();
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
                ("project_id", str_value("restore-proj")),
                ("cwd", str_value(root.to_string_lossy().to_string())),
                ("cols", int_value(120)),
                ("rows", int_value(30)),
            ],
        )
        .expect("create human session");
    let session_id = field_str(&created, "session_id").to_string();
    let tab_id = format!("human:{session_id}");

    let send = |gui: &mut CoreClient, session: &str, text: &str| {
        gui.request(
            "input",
            &[
                ("session_id", str_value(session.to_string())),
                ("data_b64", str_value(base64_encode(text.as_bytes()))),
            ],
        )
        .expect("input");
    };
    let tab_env = |gui: &mut CoreClient, session: &str| -> String {
        let response = gui
            .request(
                "get_tab_env",
                &[
                    ("tab_id", str_value(tab_id.clone())),
                    ("session_id", str_value(session.to_string())),
                ],
            )
            .expect("get_tab_env");
        field_str(&response, "restore_jsonl").to_string()
    };
    let session_state = |gui: &mut CoreClient, session: &str| -> String {
        let response = gui.request("list_sessions", &[]).expect("list_sessions");
        for line in field_str(&response, "sessions_jsonl").lines() {
            if line.contains(&format!("\"session_id\":\"{session}\"")) {
                for state in ["running", "exited", "interrupted", "exited_unrecorded"] {
                    if line.contains(&format!("\"state\":\"{state}\"")) {
                        return state.to_string();
                    }
                }
            }
        }
        String::new()
    };
    let probe = |gui: &mut CoreClient, session: &str, path: &PathBuf| {
        let text = path.to_string_lossy().replace('\'', "''");
        send(
            gui,
            session,
            &format!(
                "$lines = @(\"CWD=$((Get-Location).Path)\", \
                 \"ADDED=$(if (Test-Path Env:TL_HOST_RESTORE_ADDED) \
                   {{ (Get-Item Env:TL_HOST_RESTORE_ADDED).Value }} else {{ 'ABSENT' }})\", \
                 \"CHANGED=$env:TL_HOST_RESTORE_CHANGED\", \
                 \"DELETED=$(if (Test-Path Env:TL_HOST_RESTORE_DELETED) \
                   {{ 'PRESENT' }} else {{ 'ABSENT' }})\"); \
                 Set-Content -LiteralPath '{text}' -Value $lines\r"
            ),
        );
        wait_until(20, || path.exists(), "probe file");
        std::fs::read_to_string(path).unwrap()
    };

    // Wait for the prompt/init script before typing.
    std::thread::sleep(Duration::from_secs(3));
    let sub_text = sub.to_string_lossy().replace('\'', "''");
    send(
        &mut gui,
        &session_id,
        &format!(
            "Set-Location -LiteralPath '{sub_text}'; \
             $env:TL_HOST_RESTORE_ADDED = 'added-value'; \
             $env:TL_HOST_RESTORE_CHANGED = 'changed-value'; \
             Remove-Item Env:TL_HOST_RESTORE_DELETED; \
             $env:TL_HOST_RESTORE_TOKEN = 'secret-value-xyz'\r"
        ),
    );
    let mut restore_jsonl = String::new();
    wait_until(
        20,
        || {
            restore_jsonl = tab_env(&mut gui, &session_id);
            restore_jsonl.contains("TL_HOST_RESTORE_ADDED")
        },
        "environment diff report",
    );
    assert!(
        restore_jsonl.contains("TL_HOST_RESTORE_TOKEN"),
        "{restore_jsonl}"
    );
    assert!(
        !restore_jsonl.contains("secret-value-xyz"),
        "{restore_jsonl}"
    );

    // End the shell and restart the tab: directory and
    // environment diff come back.
    send(&mut gui, &session_id, "exit\r");
    wait_until(
        20,
        || session_state(&mut gui, &session_id) == "exited",
        "shell exit",
    );
    let restarted = gui
        .request(
            "restart_human_tab",
            &[
                ("tab_id", str_value(tab_id.clone())),
                ("cols", int_value(120)),
                ("rows", int_value(30)),
            ],
        )
        .expect("restart_human_tab");
    let session2 = field_str(&restarted, "session_id").to_string();
    assert_ne!(session2, session_id);
    assert!(
        !matches!(
            restarted.get("cwd_fallback"),
            Some(termlink_core::json::JsonValue::Bool(true))
        ),
        "recorded directory exists, no fallback expected"
    );
    std::thread::sleep(Duration::from_secs(3));
    let probe1 = probe(&mut gui, &session2, &base.join("probe1.txt"));
    assert!(
        probe1.to_ascii_lowercase().contains(&format!(
            "cwd={}",
            sub.to_string_lossy().to_ascii_lowercase()
        )),
        "{probe1}"
    );
    assert!(probe1.contains("ADDED=added-value"), "{probe1}");
    assert!(probe1.contains("CHANGED=changed-value"), "{probe1}");
    assert!(probe1.contains("DELETED=ABSENT"), "{probe1}");

    // Delete the recorded directory: the next restart falls
    // back to the project root and says so in the response.
    send(&mut gui, &session2, "exit\r");
    wait_until(
        20,
        || session_state(&mut gui, &session2) == "exited",
        "second shell exit",
    );
    std::fs::remove_dir_all(&sub).unwrap();
    let restarted = gui
        .request(
            "restart_human_tab",
            &[
                ("tab_id", str_value(tab_id.clone())),
                ("cols", int_value(120)),
                ("rows", int_value(30)),
            ],
        )
        .expect("restart after deleting recorded directory");
    let session3 = field_str(&restarted, "session_id").to_string();
    assert!(
        matches!(
            restarted.get("cwd_fallback"),
            Some(termlink_core::json::JsonValue::Bool(true))
        ),
        "deleted recorded directory must fall back explicitly"
    );
    assert_eq!(
        field_str(&restarted, "recorded_cwd").to_ascii_lowercase(),
        sub.to_string_lossy().to_ascii_lowercase()
    );
    std::thread::sleep(Duration::from_secs(3));
    let probe2 = probe(&mut gui, &session3, &base.join("probe2.txt"));
    assert!(
        probe2.to_ascii_lowercase().contains(&format!(
            "cwd={}",
            root.to_string_lossy().to_ascii_lowercase()
        )),
        "{probe2}"
    );

    // Closing the tab deletes its restore record; the secret
    // value never reached any persisted file.
    let record_path = termlink_core::tab_restore_path(&data_dir, &tab_id);
    assert!(record_path.exists(), "record persisted before close");
    gui.request(
        "close_session",
        &[("session_id", str_value(session3.clone()))],
    )
    .expect("close_session");
    assert!(!record_path.exists(), "record deleted on close");
    // Command history legitimately contains the typed
    // command line; the restore record and the shell_env
    // inbox reports must never contain the secret value.
    for entry in walk_files(&data_dir.join("tab-env")) {
        if let Ok(text) = std::fs::read_to_string(&entry) {
            assert!(
                !text.contains("secret-value-xyz"),
                "secret value persisted in {}",
                entry.display()
            );
        }
    }
    for entry in walk_files(&data_dir.join("history-inbox")) {
        if let Ok(text) = std::fs::read_to_string(&entry) {
            for line in text.lines() {
                if line.contains("\"kind\":\"shell_env\"") {
                    assert!(
                        !line.contains("secret-value-xyz"),
                        "secret value in shell_env report"
                    );
                }
            }
        }
    }

    let _ = gui.request("shutdown", &[]);
    let _ = core_thread.join();
    std::env::remove_var("TL_HOST_RESTORE_CHANGED");
    std::env::remove_var("TL_HOST_RESTORE_DELETED");
    let _ = std::fs::remove_dir_all(&base);
}

fn walk_files(dir: &PathBuf) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                out.extend(walk_files(&path));
            } else {
                out.push(path);
            }
        }
    }
    out
}

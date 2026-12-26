//! Per-tab startup script through Core (2026-12-26): a
//! registration written to `startup-scripts.jsonl` (the
//! file route; the GUI dialog writes the same file) runs
//! when the tab's next session starts, and closing the
//! tab deletes the registration. Covered for both forms:
//! a .ps1 path and an inline PowerShell body typed in
//! the GUI. Unique pipe and temp data dir; never touches
//! a running Core or user data.

#![cfg(windows)]

use std::time::{Duration, Instant};

use termlink_core::json::base64_encode;
use termlink_core::{set_startup_script, startup_script_for, StartupScript, StartupScriptKind};
use termlink_host::protocol::{field_str, int_value, str_value};
use termlink_host::{run_core, CoreClient, CoreOptions, Role};

fn unique_pipe() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    format!(
        r"\\.\pipe\termlink-startup-script-test-{}-{nanos}",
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
fn startup_script_runs_on_restart_and_close_deletes_registration() {
    run_scenario("path", false);
}

#[test]
fn inline_startup_script_runs_on_restart_and_close_deletes_registration() {
    run_scenario("inline", true);
}

fn run_scenario(tag: &str, inline: bool) {
    let base = std::env::temp_dir().join(format!(
        "termlink-host-startup-script-{tag}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&base);
    let root = base.join("root");
    let data_dir = base.join("data");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir_all(&data_dir).unwrap();
    let marker = base.join("ran.txt");
    let script = base.join("init.ps1");
    std::fs::write(
        &script,
        format!(
            "Set-Content -LiteralPath '{}' -Value 'ran'\n",
            marker.to_string_lossy().replace('\'', "''")
        ),
    )
    .unwrap();

    let pipe_name = unique_pipe();
    let options = CoreOptions {
        pipe_name: pipe_name.clone(),
        data_dir: Some(data_dir.clone()),
        idle_exit: Duration::from_secs(60),
        lease_ttl: Duration::from_secs(120),
    };
    let _core_thread = std::thread::spawn(move || run_core(&options));
    let mut gui = connect_retry(&pipe_name, Role::Gui);

    let created = gui
        .request(
            "create_human_session",
            &[
                ("project_id", str_value("startup-proj")),
                ("cwd", str_value(root.to_string_lossy().to_string())),
                ("cols", int_value(120)),
                ("rows", int_value(30)),
            ],
        )
        .expect("create human session");
    let session_id = field_str(&created, "session_id").to_string();
    let tab_id = format!("human:{session_id}");

    // Register through the file route while the tab runs;
    // it takes effect on the next session start. The
    // inline form stores the body itself, exactly as the
    // GUI dialog writes it.
    let registration = if inline {
        StartupScript::Inline {
            kind: StartupScriptKind::PowerShell,
            body: format!(
                "Set-Content -LiteralPath '{}' -Value 'ran'\n",
                marker.to_string_lossy().replace('\'', "''")
            ),
        }
    } else {
        StartupScript::Path(script.to_string_lossy().to_string())
    };
    set_startup_script(&data_dir, &tab_id, Some(&registration)).unwrap();
    assert_eq!(startup_script_for(&data_dir, &tab_id), Some(registration));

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

    std::thread::sleep(Duration::from_secs(3));
    send(&mut gui, &session_id, "exit\r");
    wait_until(
        20,
        || session_state(&mut gui, &session_id) == "exited",
        "shell exit",
    );
    assert!(!marker.exists(), "script must not run before restart");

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
    wait_until(20, || marker.exists(), "startup script marker");

    // Closing the tab deletes the registration, matching
    // the tab restore record.
    gui.request(
        "close_session",
        &[("session_id", str_value(session2.clone()))],
    )
    .expect("close_session");
    assert!(startup_script_for(&data_dir, &tab_id).is_none());
    if inline {
        // The stored body leaves the file with the tab.
        let text =
            std::fs::read_to_string(data_dir.join("startup-scripts.jsonl")).unwrap_or_default();
        assert!(!text.contains(&tab_id), "{text}");
        assert!(!text.contains("Set-Content"), "{text}");
    }

    let _ = std::fs::remove_dir_all(&base);
}

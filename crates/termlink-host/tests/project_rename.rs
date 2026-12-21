//! Project display-name rename through Core: the name is
//! stored in the Core tab state (so it survives GUI and Core
//! restarts), broadcast to other GUI windows, and never changes
//! the project identity. Proxy connections cannot reach it.
//! Uses a unique pipe name and a temporary data directory, and
//! creates no sessions, so it never touches a running Core, the
//! user's data, or any ConPTY.

#![cfg(windows)]

use std::time::{Duration, Instant};

use termlink_host::protocol::{field_str, int_value, str_value};
use termlink_host::{run_core, CoreClient, CoreOptions, Role};

fn unique_pipe() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    format!(
        r"\\.\pipe\termlink-project-rename-test-{}-{nanos}",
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

fn tab_state(gui: &mut CoreClient) -> String {
    let got = gui.request("get_tab_state", &[]).expect("get tab state");
    field_str(&got, "tab_state_jsonl").to_string()
}

#[test]
fn project_rename_persists_broadcasts_and_keeps_identity() {
    let pipe_name = unique_pipe();
    let data_dir = std::env::temp_dir().join(format!(
        "termlink-project-rename-test-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&data_dir);
    let options = CoreOptions {
        pipe_name: pipe_name.clone(),
        data_dir: Some(data_dir.clone()),
        idle_exit: Duration::from_secs(60),
        lease_ttl: Duration::from_secs(120),
    };
    let core_thread = std::thread::spawn(move || run_core(&options));

    // Two GUI windows; the first subscribes to everything, like
    // a real GUI event connection.
    let mut window_a = connect_retry(&pipe_name, Role::Gui);
    window_a
        .request(
            "subscribe",
            &[("session_id", str_value("*")), ("after_seq", int_value(-1))],
        )
        .expect("subscribe");
    let mut window_b = connect_retry(&pipe_name, Role::Gui);

    // Project definitions as a GUI syncs them.
    let definitions = concat!(
        "{\"kind\":\"project\",\"project_id\":\"proj-a\",\"name\":\"\",",
        "\"cwd\":\"C:\\\\work\\\\a\"}\n",
        "{\"kind\":\"project\",\"project_id\":\"proj-b\",\"name\":\"\",",
        "\"cwd\":\"C:\\\\work\\\\b\"}"
    );
    window_b
        .request(
            "set_tab_state",
            &[("tab_state_jsonl", str_value(definitions))],
        )
        .expect("set tab state");

    // Rename in window B; window A learns via the broadcast.
    let renamed = window_b
        .request(
            "rename_project",
            &[
                ("project_id", str_value("proj-a")),
                ("name", str_value("  Alpha  ")),
                ("cwd", str_value(r"C:\work\a")),
            ],
        )
        .expect("rename project");
    assert_eq!(field_str(&renamed, "name"), "Alpha");
    let event = window_a
        .read_event()
        .expect("read event")
        .expect("project_renamed event");
    assert_eq!(field_str(&event, "event"), "project_renamed");
    assert_eq!(field_str(&event, "project_id"), "proj-a");
    assert_eq!(field_str(&event, "name"), "Alpha");

    // Identity and root are untouched; the other project too.
    let stored = tab_state(&mut window_b);
    assert!(stored.contains("\"project_id\":\"proj-a\""), "{stored}");
    assert!(stored.contains("\"name\":\"Alpha\""), "{stored}");
    assert!(stored.contains(r#""cwd":"C:\\work\\a""#), "{stored}");
    assert!(stored.contains("\"project_id\":\"proj-b\""), "{stored}");

    // A stale window syncing its old structure must not revert
    // the rename or drop projects it does not know.
    window_a
        .request(
            "set_tab_state",
            &[(
                "tab_state_jsonl",
                str_value(
                    "{\"kind\":\"project\",\"project_id\":\"proj-a\",\"name\":\"\",\
                     \"cwd\":\"C:\\\\work\\\\a\"}",
                ),
            )],
        )
        .expect("stale set tab state");
    let stored = tab_state(&mut window_b);
    assert!(stored.contains("\"name\":\"Alpha\""), "{stored}");
    assert!(stored.contains("\"project_id\":\"proj-b\""), "{stored}");

    // Role separation: Proxy cannot rename projects.
    let mut proxy = connect_retry(&pipe_name, Role::Proxy);
    assert!(proxy
        .request(
            "rename_project",
            &[
                ("project_id", str_value("proj-a")),
                ("name", str_value("Hijacked")),
            ],
        )
        .is_err());
    drop(proxy);

    // Clearing the name resets to the default display (stored
    // empty), then a fresh rename is what must survive restart.
    window_b
        .request(
            "rename_project",
            &[
                ("project_id", str_value("proj-a")),
                ("name", str_value("")),
                ("cwd", str_value(r"C:\work\a")),
            ],
        )
        .expect("reset project name");
    let stored = tab_state(&mut window_b);
    assert!(!stored.contains("Alpha"), "{stored}");
    window_b
        .request(
            "rename_project",
            &[
                ("project_id", str_value("proj-a")),
                ("name", str_value("Alpha")),
                ("cwd", str_value(r"C:\work\a")),
            ],
        )
        .expect("rename again");

    window_b.request("shutdown", &[]).expect("shutdown");
    let outcome = core_thread.join().expect("core thread").expect("core run");
    assert_eq!(outcome, termlink_host::CoreOutcome::Stopped);
    drop(window_a);
    drop(window_b);

    // Core restart with the same data directory: the display
    // name is still there, under the same project id.
    let options = CoreOptions {
        pipe_name: pipe_name.clone(),
        data_dir: Some(data_dir.clone()),
        idle_exit: Duration::from_secs(60),
        lease_ttl: Duration::from_secs(120),
    };
    let core_thread = std::thread::spawn(move || run_core(&options));
    let mut gui = connect_retry(&pipe_name, Role::Gui);
    let stored = tab_state(&mut gui);
    assert!(stored.contains("\"project_id\":\"proj-a\""), "{stored}");
    assert!(stored.contains("\"name\":\"Alpha\""), "{stored}");
    gui.request("shutdown", &[]).expect("shutdown");
    let outcome = core_thread.join().expect("core thread").expect("core run");
    assert_eq!(outcome, termlink_host::CoreOutcome::Stopped);

    let _ = std::fs::remove_dir_all(&data_dir);
}

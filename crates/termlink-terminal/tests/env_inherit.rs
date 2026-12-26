//! Environment inheritance regression check (2026-12-22):
//! a shell spawned by TermLink must see the parent process
//! environment exactly. Undefined variables stay undefined
//! (portable-pty's base environment re-read the registry and
//! resurrected a user variable registered with an empty
//! value), empty values stay empty, and explicit overrides
//! apply per session without leaking into other sessions.
//!
//! Ignored by default because it spawns pwsh under ConPTY.
//! Run the built test binary directly:
//!
//!   cargo test -p termlink-terminal --test env_inherit --no-run
//!   <test-binary> --ignored --nocapture

use std::path::PathBuf;
use std::time::{Duration, Instant};
use termlink_terminal::{Session, SessionConfig, TerminalSize};

const WATCH: &[&str] = &[
    "TERMLINK_ENV_TEST_VALUE",
    "TERMLINK_ENV_TEST_EMPTY",
    "TERMLINK_ENV_TEST_ABSENT",
    "TERMLINK_ENV_TEST_OVERRIDE",
    "TERMLINK_ENV_TEST_EXPLICIT_EMPTY",
    "CONTROL_PLANE_TUNNEL_ID",
    "TERM",
];

fn wait_for(session: &mut Session, needle: &str, secs: u64) -> bool {
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(secs) {
        session.pump();
        if session.grid_text().contains(needle) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    session.pump();
    session.grid_text().contains(needle)
}

fn spawn_ready(explicit: Vec<(String, String)>) -> Session {
    let config = SessionConfig {
        cwd: None,
        env: explicit,
        ..Default::default()
    };
    let mut session = Session::spawn(
        TerminalSize {
            columns: 100,
            rows: 30,
        },
        &config,
        || {},
    )
    .expect("spawn pwsh under ConPTY");
    std::thread::sleep(Duration::from_secs(2));
    session.pump();
    session.write_str("Write-Output ('READY'+'OK')\r");
    assert!(wait_for(&mut session, "READYOK", 15), "no prompt");
    session
}

/// Ask the shell to record each watched variable as
/// `NAME=ABSENT` or `NAME=<len>:<value>`, then append the
/// same for a native child process (python).
fn probe(session: &mut Session, out: &PathBuf) {
    let names = WATCH
        .iter()
        .map(|name| format!("'{name}'"))
        .collect::<Vec<_>>()
        .join(",");
    let path = out.to_string_lossy().replace('\'', "''");
    let command = format!(
        "$lines = foreach ($n in @({names})) {{ \
           if (Test-Path \"Env:$n\") {{ $v = (Get-Item \"Env:$n\").Value; \"$n=$($v.Length):$v\" }} \
           else {{ \"$n=ABSENT\" }} }}; \
         Set-Content -LiteralPath '{path}' -Value $lines; \
         python -c \"import os; [print('NATIVE_'+n+'='+(str(len(os.environ[n]))+':'+os.environ[n] if n in os.environ else 'ABSENT')) for n in ['TERMLINK_ENV_TEST_VALUE','TERMLINK_ENV_TEST_EMPTY','TERMLINK_ENV_TEST_ABSENT','CONTROL_PLANE_TUNNEL_ID']]\" \
           | Add-Content -LiteralPath '{path}'; \
         Write-Output ('PROBE'+'DONE')\r"
    );
    session.write_str(&command);
    assert!(wait_for(session, "PROBEDONE", 20), "probe did not finish");
    let start = Instant::now();
    while !out.exists() && start.elapsed() < Duration::from_secs(10) {
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn read_probe(out: &PathBuf) -> Vec<(String, String)> {
    let text = std::fs::read_to_string(out).expect("probe output file");
    text.lines()
        .filter_map(|line| line.split_once('='))
        .map(|(key, value)| (key.trim().to_string(), value.trim().to_string()))
        .collect()
}

fn value<'a>(probe: &'a [(String, String)], name: &str) -> &'a str {
    probe
        .iter()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.as_str())
        .unwrap_or("<missing>")
}

#[test]
#[ignore = "spawns pwsh under ConPTY; run the test binary directly"]
fn shell_environment_matches_parent_process() {
    // Parent process states: defined, empty, undefined. The
    // tunnel variable is removed from the parent even though
    // it may be registered (empty) for the user; the child
    // must not resurrect it.
    let saved_tunnel = std::env::var_os("CONTROL_PLANE_TUNNEL_ID");
    std::env::set_var("TERMLINK_ENV_TEST_VALUE", "hello");
    std::env::set_var("TERMLINK_ENV_TEST_EMPTY", "");
    std::env::set_var("TERMLINK_ENV_TEST_OVERRIDE", "parent");
    std::env::remove_var("TERMLINK_ENV_TEST_ABSENT");
    std::env::remove_var("CONTROL_PLANE_TUNNEL_ID");

    let dir = std::env::temp_dir();
    let out_a = dir.join("termlink_env_probe_a.txt");
    let out_b = dir.join("termlink_env_probe_b.txt");
    let _ = std::fs::remove_file(&out_a);
    let _ = std::fs::remove_file(&out_b);

    // Two sessions with different explicit overrides (ENV-10).
    let mut session_a = spawn_ready(vec![
        (
            "TERMLINK_ENV_TEST_OVERRIDE".to_string(),
            "explicit-a".to_string(),
        ),
        (
            "TERMLINK_ENV_TEST_EXPLICIT_EMPTY".to_string(),
            String::new(),
        ),
    ]);
    let mut session_b = spawn_ready(vec![(
        "TERMLINK_ENV_TEST_OVERRIDE".to_string(),
        "explicit-b".to_string(),
    )]);
    probe(&mut session_a, &out_a);
    probe(&mut session_b, &out_b);
    // Dropping the sessions kills the shells and their ConPTYs.
    drop(session_a);
    drop(session_b);

    let a = read_probe(&out_a);
    let b = read_probe(&out_b);
    // ENV-03 defined, ENV-02 empty, ENV-01/04/08 undefined.
    assert_eq!(value(&a, "TERMLINK_ENV_TEST_VALUE"), "5:hello");
    assert_eq!(value(&a, "TERMLINK_ENV_TEST_EMPTY"), "0:");
    assert_eq!(value(&a, "TERMLINK_ENV_TEST_ABSENT"), "ABSENT");
    assert_eq!(value(&a, "CONTROL_PLANE_TUNNEL_ID"), "ABSENT");
    // ENV-05 explicit empty, ENV-06 explicit override.
    assert_eq!(value(&a, "TERMLINK_ENV_TEST_EXPLICIT_EMPTY"), "0:");
    assert_eq!(value(&a, "TERMLINK_ENV_TEST_OVERRIDE"), "10:explicit-a");
    assert_eq!(value(&b, "TERMLINK_ENV_TEST_OVERRIDE"), "10:explicit-b");
    assert_eq!(value(&b, "TERMLINK_ENV_TEST_EXPLICIT_EMPTY"), "ABSENT");
    assert_eq!(value(&b, "CONTROL_PLANE_TUNNEL_ID"), "ABSENT");
    // TermLink's own explicit setting still applies.
    assert_eq!(value(&a, "TERM"), "14:xterm-256color");
    // ENV-11 native child process sees the same states.
    assert_eq!(value(&a, "NATIVE_TERMLINK_ENV_TEST_VALUE"), "5:hello");
    assert_eq!(value(&a, "NATIVE_TERMLINK_ENV_TEST_EMPTY"), "0:");
    assert_eq!(value(&a, "NATIVE_TERMLINK_ENV_TEST_ABSENT"), "ABSENT");
    assert_eq!(value(&a, "NATIVE_CONTROL_PLANE_TUNNEL_ID"), "ABSENT");

    // ENV-13 (opt-in): run the real tunnel-client doctor
    // inside a TermLink session against a profile whose YAML
    // carries the tunnel id. The parent process has no
    // CONTROL_PLANE_TUNNEL_ID, so doctor must read it from
    // the YAML instead of failing on an empty variable
    // resurrected from the registry. Set
    // TERMLINK_TEST_TUNNEL_EXE and TERMLINK_TEST_TUNNEL_PROFILE
    // to enable; doctor only validates configuration and does
    // not start the tunnel daemon.
    if let (Ok(exe), Ok(profile)) = (
        std::env::var("TERMLINK_TEST_TUNNEL_EXE"),
        std::env::var("TERMLINK_TEST_TUNNEL_PROFILE"),
    ) {
        let out = dir.join("termlink_env_doctor.txt");
        let _ = std::fs::remove_file(&out);
        let mut session = spawn_ready(vec![]);
        let command = format!(
            "& '{}' doctor --profile-file '{}' > '{}' 2>&1; Write-Output ('DOCTOR'+'DONE')\r",
            exe.replace('\'', "''"),
            profile.replace('\'', "''"),
            out.to_string_lossy().replace('\'', "''"),
        );
        session.write_str(&command);
        assert!(
            wait_for(&mut session, "DOCTORDONE", 30),
            "doctor did not finish"
        );
        drop(session);
        let text = std::fs::read_to_string(&out).expect("doctor output file");
        for line in text.lines() {
            if line.to_ascii_lowercase().contains("tunnel_id")
                || line.to_ascii_lowercase().contains("tunnel id")
            {
                println!("doctor: {line}");
            }
        }
        assert!(
            !text.contains("tunnel ID is required"),
            "doctor still fails on tunnel id: {text}"
        );
        let _ = std::fs::remove_file(&out);
    }

    std::env::remove_var("TERMLINK_ENV_TEST_VALUE");
    std::env::remove_var("TERMLINK_ENV_TEST_EMPTY");
    std::env::remove_var("TERMLINK_ENV_TEST_OVERRIDE");
    if let Some(saved) = saved_tunnel {
        std::env::set_var("CONTROL_PLANE_TUNNEL_ID", saved);
    }
    let _ = std::fs::remove_file(&out_a);
    let _ = std::fs::remove_file(&out_b);
}

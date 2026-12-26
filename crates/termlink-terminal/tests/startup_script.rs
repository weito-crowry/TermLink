//! Per-tab startup scripts at the shell level (2026-12-26):
//! a pwsh session under ConPTY with the real shell
//! integration runs the registered script before the
//! first prompt. A .ps1 file (TERMLINK_STARTUP_SCRIPT) is
//! dot-sourced, so its environment and directory changes
//! stay in the tab; a .cmd runs through cmd.exe and its
//! changes do not come back. An inline body
//! (TERMLINK_STARTUP_SCRIPT_BODY with its kind, typed in
//! the GUI) behaves the same per kind: PowerShell as a
//! dot-sourced script block, batch through a temporary
//! .cmd file. A missing or failing script prints an
//! error in the tab and the shell continues, and the
//! inline header never shows the body.
//!
//! Ignored by default because it spawns pwsh under ConPTY.
//! Run the built test binary directly:
//!
//!   cargo test -p termlink-terminal --test startup_script --no-run
//!   <test-binary> --ignored --nocapture

use std::path::PathBuf;
use std::time::{Duration, Instant};

use termlink_core::SECRET_ENV_PATTERNS;
use termlink_terminal::{Session, SessionConfig, TerminalSize};

fn wait_until(secs: u64, mut check: impl FnMut() -> bool) -> bool {
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(secs) {
        if check() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    check()
}

fn spawn_with_startup(
    cwd: PathBuf,
    inbox: &PathBuf,
    startup: &PathBuf,
    session_id: &str,
) -> Session {
    spawn_with_startup_env(
        cwd,
        inbox,
        vec![(
            "TERMLINK_STARTUP_SCRIPT".into(),
            startup.to_string_lossy().to_string(),
        )],
        session_id,
    )
}

fn spawn_with_inline(
    cwd: PathBuf,
    inbox: &PathBuf,
    kind: &str,
    body: &str,
    session_id: &str,
) -> Session {
    spawn_with_startup_env(
        cwd,
        inbox,
        vec![
            ("TERMLINK_STARTUP_SCRIPT_INLINE_KIND".into(), kind.into()),
            ("TERMLINK_STARTUP_SCRIPT_BODY".into(), body.into()),
        ],
        session_id,
    )
}

fn spawn_with_startup_env(
    cwd: PathBuf,
    inbox: &PathBuf,
    startup_env: Vec<(String, String)>,
    session_id: &str,
) -> Session {
    // Not canonicalized: a \\?\ path cannot be dot-sourced
    // by pwsh (AuthorizationManager check fails).
    let init_script = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../shell/pwsh-init.ps1");
    let mut env = vec![
        ("TERMLINK_SESSION_ID".into(), session_id.into()),
        ("TERMLINK_TAB_ID".into(), "human:startup-test".into()),
        ("TERMLINK_PROJECT_ID".into(), "startup-test".into()),
        (
            "TERMLINK_HISTORY_INBOX".into(),
            inbox.to_string_lossy().to_string(),
        ),
        (
            "TERMLINK_ENV_SECRET_PATTERNS".into(),
            SECRET_ENV_PATTERNS.join(","),
        ),
    ];
    env.extend(startup_env);
    let config = SessionConfig {
        cwd: Some(cwd),
        env,
        restore_env: Vec::new(),
        remove_env: Vec::new(),
        init_script: Some(init_script),
    };
    Session::spawn(
        TerminalSize {
            columns: 120,
            rows: 30,
        },
        &config,
        || {},
    )
    .expect("spawn pwsh under ConPTY")
}

/// Type a probe command that writes cwd + one env var to a
/// file, and return the file contents.
fn probe(session: &mut Session, path: &PathBuf, var: &str) -> String {
    let text = path.to_string_lossy().replace('\'', "''");
    session.write_str(&format!(
        "$lines = @(\"CWD=$((Get-Location).Path)\", \
         \"VAR=$(if (Test-Path Env:{var}) {{ (Get-Item Env:{var}).Value }} else {{ 'ABSENT' }})\", \
         \"BODYENV=$(if (Test-Path Env:TERMLINK_STARTUP_SCRIPT_BODY) {{ 'PRESENT' }} else {{ 'ABSENT' }})\"); \
         Set-Content -LiteralPath '{text}' -Value $lines\r"
    ));
    assert!(
        wait_until(20, || {
            session.pump();
            path.exists()
        }),
        "probe file never written"
    );
    std::fs::read_to_string(path).unwrap()
}

#[test]
#[ignore = "spawns pwsh under ConPTY; run the test binary directly"]
fn ps1_startup_script_changes_stay_in_tab() {
    std::env::remove_var("TL_STARTUP_PS1");
    let base = std::env::temp_dir().join(format!("termlink-startup-ps1-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let root = base.join("root");
    let sub = root.join("sub");
    std::fs::create_dir_all(&sub).unwrap();
    let script = base.join("init.ps1");
    std::fs::write(
        &script,
        "$env:TL_STARTUP_PS1 = 'from-ps1'\nSet-Location -LiteralPath $PSScriptRoot\\root\\sub\n",
    )
    .unwrap();
    let inbox = base.join("inbox.jsonl");
    let mut session = spawn_with_startup(root.clone(), &inbox, &script, "startup-ps1-1");
    assert!(
        wait_until(20, || {
            session.pump();
            session.grid_text().contains("起動スクリプト")
        }),
        "startup header never shown: {}",
        session.grid_text()
    );
    // Wait for the first prompt report so typing cannot race
    // the startup script.
    assert!(
        wait_until(20, || {
            session.pump();
            std::fs::read_to_string(&inbox)
                .map(|text| text.contains("\"shell_state\""))
                .unwrap_or(false)
        }),
        "first prompt never arrived"
    );
    let probed = probe(&mut session, &base.join("probe.txt"), "TL_STARTUP_PS1");
    assert!(probed.contains("VAR=from-ps1"), "{probed}");
    assert!(
        probed.to_ascii_lowercase().contains(&format!(
            "cwd={}",
            sub.to_string_lossy().to_ascii_lowercase()
        )),
        "{probed}"
    );
    drop(session);
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
#[ignore = "spawns pwsh under ConPTY; run the test binary directly"]
fn cmd_startup_script_runs_but_changes_do_not_return() {
    std::env::remove_var("TL_STARTUP_CMD");
    let base = std::env::temp_dir().join(format!("termlink-startup-cmd-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).unwrap();
    let marker = base.join("cmd-ran.txt");
    let script = base.join("init.cmd");
    std::fs::write(
        &script,
        format!(
            "@echo off\r\nset TL_STARTUP_CMD=from-cmd\r\necho ran> \"{}\"\r\n",
            marker.to_string_lossy()
        ),
    )
    .unwrap();
    let inbox = base.join("inbox.jsonl");
    let mut session = spawn_with_startup(base.clone(), &inbox, &script, "startup-cmd-1");
    assert!(
        wait_until(20, || {
            session.pump();
            marker.exists()
        }),
        "cmd startup script never ran: {}",
        session.grid_text()
    );
    assert!(
        wait_until(20, || {
            session.pump();
            std::fs::read_to_string(&inbox)
                .map(|text| text.contains("\"shell_state\""))
                .unwrap_or(false)
        }),
        "first prompt never arrived"
    );
    let probed = probe(&mut session, &base.join("probe.txt"), "TL_STARTUP_CMD");
    // The batch ran (marker above) but its set does not
    // come back into pwsh.
    assert!(probed.contains("VAR=ABSENT"), "{probed}");
    drop(session);
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
#[ignore = "spawns pwsh under ConPTY; run the test binary directly"]
fn missing_and_failing_scripts_report_in_tab() {
    let base = std::env::temp_dir().join(format!("termlink-startup-fail-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).unwrap();

    // Missing file: error line in the tab, shell continues.
    let missing = base.join("no-such.ps1");
    let inbox = base.join("inbox.jsonl");
    let mut session = spawn_with_startup(base.clone(), &inbox, &missing, "startup-fail-1");
    assert!(
        wait_until(20, || {
            session.pump();
            session.grid_text().contains("見つかりません")
        }),
        "missing-script error never shown: {}",
        session.grid_text()
    );
    drop(session);

    // Failing ps1: error line in the tab, shell continues.
    let script = base.join("boom.ps1");
    std::fs::write(&script, "throw 'startup boom'\n").unwrap();
    let inbox2 = base.join("inbox2.jsonl");
    let mut session = spawn_with_startup(base.clone(), &inbox2, &script, "startup-fail-2");
    assert!(
        wait_until(20, || {
            session.pump();
            session.grid_text().contains("失敗しました")
        }),
        "failing-script error never shown: {}",
        session.grid_text()
    );
    drop(session);
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
#[ignore = "spawns pwsh under ConPTY; run the test binary directly"]
fn inline_powershell_body_changes_stay_in_tab() {
    std::env::remove_var("TL_STARTUP_INLINE");
    let base =
        std::env::temp_dir().join(format!("termlink-startup-inline-ps-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let root = base.join("root");
    let sub = root.join("sub");
    std::fs::create_dir_all(&sub).unwrap();
    let inbox = base.join("inbox.jsonl");
    let body = format!(
        "$env:TL_STARTUP_INLINE = 'from-inline'\nSet-Location -LiteralPath '{}'\n",
        sub.to_string_lossy().replace('\'', "''")
    );
    let mut session = spawn_with_inline(
        root.clone(),
        &inbox,
        "powershell",
        &body,
        "startup-inline-ps-1",
    );
    assert!(
        wait_until(20, || {
            session.pump();
            session.grid_text().contains("直接入力・PowerShell")
        }),
        "inline header never shown: {}",
        session.grid_text()
    );
    // The header names the kind only; the body itself is
    // not printed into the tab.
    assert!(
        !session.grid_text().contains("from-inline"),
        "body leaked into the tab: {}",
        session.grid_text()
    );
    assert!(
        wait_until(20, || {
            session.pump();
            std::fs::read_to_string(&inbox)
                .map(|text| text.contains("\"shell_state\""))
                .unwrap_or(false)
        }),
        "first prompt never arrived"
    );
    let probed = probe(&mut session, &base.join("probe.txt"), "TL_STARTUP_INLINE");
    assert!(probed.contains("VAR=from-inline"), "{probed}");
    assert!(
        probed.to_ascii_lowercase().contains(&format!(
            "cwd={}",
            sub.to_string_lossy().to_ascii_lowercase()
        )),
        "{probed}"
    );
    // The body variable was removed before running, so it
    // does not linger in the tab (or its children).
    assert!(probed.contains("BODYENV=ABSENT"), "{probed}");
    drop(session);
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
#[ignore = "spawns pwsh under ConPTY; run the test binary directly"]
fn inline_batch_body_runs_but_changes_do_not_return() {
    std::env::remove_var("TL_STARTUP_INLINE_CMD");
    let base = std::env::temp_dir().join(format!(
        "termlink-startup-inline-cmd-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).unwrap();
    let marker = base.join("cmd-ran.txt");
    let bad = base.join("cmd-bad.txt");
    let inbox = base.join("inbox.jsonl");
    // Bare LF line endings and a goto label: the shell
    // integration normalises to CRLF for the temporary
    // .cmd file. Japanese text goes through the OEM code
    // page, which is what cmd.exe reads batch files in.
    let body = format!(
        "@echo off\nset TL_STARTUP_INLINE_CMD=from-inline-cmd\ngoto :skip\necho bad> \"{}\"\n:skip\necho 日本語> \"{}\"\n",
        bad.to_string_lossy(),
        marker.to_string_lossy()
    );
    let mut session =
        spawn_with_inline(base.clone(), &inbox, "batch", &body, "startup-inline-cmd-1");
    assert!(
        wait_until(20, || {
            session.pump();
            marker.exists()
        }),
        "inline cmd body never ran: {}",
        session.grid_text()
    );
    assert!(
        session.grid_text().contains("直接入力・cmd/bat"),
        "inline header never shown: {}",
        session.grid_text()
    );
    assert!(!bad.exists(), "goto label was not honoured");
    // 日本語 in Shift_JIS (the OEM code page on a Japanese
    // system), not UTF-8 bytes cmd.exe would misread.
    let marker_bytes = std::fs::read(&marker).unwrap();
    assert!(
        marker_bytes.windows(2).any(|pair| pair == [0x93, 0xFA]),
        "marker is not OEM-encoded Japanese: {marker_bytes:?}"
    );
    assert!(
        wait_until(20, || {
            session.pump();
            std::fs::read_to_string(&inbox)
                .map(|text| text.contains("\"shell_state\""))
                .unwrap_or(false)
        }),
        "first prompt never arrived"
    );
    let probed = probe(
        &mut session,
        &base.join("probe.txt"),
        "TL_STARTUP_INLINE_CMD",
    );
    assert!(probed.contains("VAR=ABSENT"), "{probed}");
    assert!(probed.contains("BODYENV=ABSENT"), "{probed}");
    drop(session);
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
#[ignore = "spawns pwsh under ConPTY; run the test binary directly"]
fn failing_inline_bodies_report_in_tab() {
    let base = std::env::temp_dir().join(format!(
        "termlink-startup-inline-fail-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).unwrap();

    // Throwing PowerShell body: error line, shell continues.
    let inbox = base.join("inbox.jsonl");
    let mut session = spawn_with_inline(
        base.clone(),
        &inbox,
        "powershell",
        "throw 'inline boom'\n",
        "startup-inline-fail-1",
    );
    assert!(
        wait_until(20, || {
            session.pump();
            session.grid_text().contains("直接入力・PowerShell")
                && session.grid_text().contains("失敗しました")
        }),
        "failing inline body never reported: {}",
        session.grid_text()
    );
    drop(session);

    // Batch body exiting non-zero: error line with the
    // exit code, shell continues.
    let inbox2 = base.join("inbox2.jsonl");
    let mut session = spawn_with_inline(
        base.clone(),
        &inbox2,
        "batch",
        "@echo off\nexit /b 3\n",
        "startup-inline-fail-2",
    );
    assert!(
        wait_until(20, || {
            session.pump();
            session.grid_text().contains("直接入力・cmd/bat")
                && session.grid_text().contains("終了コード 3")
        }),
        "non-zero inline batch never reported: {}",
        session.grid_text()
    );
    drop(session);
    let _ = std::fs::remove_dir_all(&base);
}

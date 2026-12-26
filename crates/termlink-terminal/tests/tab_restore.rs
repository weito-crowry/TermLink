//! Tab restore end-to-end at the shell level (2026-12-26):
//! a pwsh session under ConPTY with the real shell
//! integration reports its working directory and environment
//! diff through the inbox; a second session started with
//! that recorded diff applied recovers the directory and
//! the three environment states (undefined / empty /
//! defined), secret-looking values are never written to the
//! inbox or the record, and the diff is reported again by
//! the restored session instead of vanishing.
//!
//! Ignored by default because it spawns pwsh under ConPTY.
//! Run the built test binary directly:
//!
//!   cargo test -p termlink-terminal --test tab_restore --no-run
//!   <test-binary> --ignored --nocapture

use std::path::PathBuf;
use std::time::{Duration, Instant};

use termlink_core::{
    load_tab_restore, resolve_restore_cwd, save_tab_restore, EnvChangeKind, TabRestoreState,
    SECRET_ENV_PATTERNS,
};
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

/// Latest shell_env report in an inbox file, if any.
fn latest_report(inbox: &PathBuf) -> Option<TabRestoreState> {
    let text = std::fs::read_to_string(inbox).ok()?;
    text.lines()
        .filter_map(TabRestoreState::from_inbox_line)
        .last()
}

fn spawn_tab(
    cwd: PathBuf,
    inbox: &PathBuf,
    restore_path: &PathBuf,
    restore: Option<&TabRestoreState>,
    session_id: &str,
) -> Session {
    // Not canonicalized: a \\?\ path cannot be dot-sourced
    // by pwsh (AuthorizationManager check fails).
    let init_script = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../shell/pwsh-init.ps1");
    let (restore_env, remove_env) = restore
        .map(|state| state.restore_lists())
        .unwrap_or_default();
    let config = SessionConfig {
        cwd: Some(cwd),
        env: vec![
            ("TERMLINK_SESSION_ID".into(), session_id.into()),
            ("TERMLINK_TAB_ID".into(), "human:restore-test".into()),
            ("TERMLINK_PROJECT_ID".into(), "restore-test".into()),
            (
                "TERMLINK_HISTORY_INBOX".into(),
                inbox.to_string_lossy().to_string(),
            ),
            (
                "TERMLINK_RESTORE_STATE".into(),
                restore_path.to_string_lossy().to_string(),
            ),
            (
                "TERMLINK_ENV_SECRET_PATTERNS".into(),
                SECRET_ENV_PATTERNS.join(","),
            ),
        ],
        restore_env,
        remove_env,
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

#[test]
#[ignore = "spawns pwsh under ConPTY; run the test binary directly"]
fn tab_restart_recovers_cwd_and_environment_diff() {
    // Parent environment states the diff is measured against.
    std::env::set_var("TL_RESTORE_CHANGED", "parent");
    std::env::set_var("TL_RESTORE_DELETED", "parent");
    std::env::set_var("TL_RESTORE_EMPTIED", "parent");
    std::env::set_var("TL_RESTORE_TOKEN", "parent-secret-value");
    std::env::remove_var("TL_RESTORE_ADDED");
    std::env::remove_var("TL_RESTORE_NEW_TOKEN");

    let base = std::env::temp_dir().join(format!("termlink-tab-restore-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let root = base.join("root");
    let sub = root.join("sub");
    let data_dir = base.join("data");
    std::fs::create_dir_all(&sub).unwrap();
    std::fs::create_dir_all(&data_dir).unwrap();
    let inbox1 = base.join("inbox1.jsonl");
    let inbox2 = base.join("inbox2.jsonl");
    let restore_path = termlink_core::tab_restore_path(&data_dir, "human:restore-test");

    // First session: cd away from the start directory and
    // change the environment in every state.
    let mut first = spawn_tab(
        root.clone(),
        &inbox1,
        &restore_path,
        None,
        "restore-session-1",
    );
    assert!(
        wait_until(20, || {
            first.pump();
            latest_report(&inbox1).is_some()
        }),
        "first prompt report never arrived"
    );
    let sub_text = sub.to_string_lossy().replace('\'', "''");
    first.write_str(&format!(
        "Set-Location -LiteralPath '{sub_text}'; \
         $env:TL_RESTORE_ADDED = 'added-value'; \
         $env:TL_RESTORE_CHANGED = 'changed-value'; \
         Remove-Item Env:TL_RESTORE_DELETED; \
         $env:TL_RESTORE_EMPTIED = ''; \
         $env:TL_RESTORE_NEW_TOKEN = 'added-secret-value'; \
         $env:TL_RESTORE_TOKEN = 'changed-secret-value'\r"
    ));
    let reported = wait_until(20, || {
        first.pump();
        latest_report(&inbox1).is_some_and(|state| {
            state
                .entries
                .iter()
                .any(|entry| entry.name == "TL_RESTORE_ADDED")
        })
    });
    assert!(reported, "environment diff never reported");
    let state = latest_report(&inbox1).unwrap();
    assert_eq!(
        state.cwd.to_ascii_lowercase(),
        sub.to_string_lossy().to_ascii_lowercase()
    );
    let find = |name: &str| state.entries.iter().find(|entry| entry.name == name);
    assert_eq!(
        find("TL_RESTORE_ADDED").map(|e| (e.kind, e.value.as_deref())),
        Some((EnvChangeKind::Added, Some("added-value")))
    );
    assert_eq!(
        find("TL_RESTORE_CHANGED").map(|e| (e.kind, e.value.as_deref())),
        Some((EnvChangeKind::Changed, Some("changed-value")))
    );
    assert_eq!(
        find("TL_RESTORE_DELETED").map(|e| (e.kind, e.value.as_deref())),
        Some((EnvChangeKind::Removed, None))
    );
    assert_eq!(
        find("TL_RESTORE_EMPTIED").map(|e| (e.kind, e.value.as_deref())),
        Some((EnvChangeKind::Changed, Some("")))
    );
    // Secret-looking variables: name and kind only.
    let excluded: Vec<(&str, EnvChangeKind)> = state
        .excluded
        .iter()
        .map(|entry| (entry.name.as_str(), entry.kind))
        .collect();
    assert!(
        excluded.contains(&("TL_RESTORE_NEW_TOKEN", EnvChangeKind::Added)),
        "{excluded:?}"
    );
    assert!(
        excluded.contains(&("TL_RESTORE_TOKEN", EnvChangeKind::Changed)),
        "{excluded:?}"
    );
    // No secret value reaches a shell_env report or the
    // record file. (The typed command itself is in the
    // history records sharing the inbox, as before.)
    let inbox_text = std::fs::read_to_string(&inbox1).unwrap();
    for line in inbox_text.lines() {
        if line.contains("\"kind\":\"shell_env\"") {
            for secret in [
                "parent-secret-value",
                "added-secret-value",
                "changed-secret-value",
            ] {
                assert!(!line.contains(secret), "shell_env leaked {secret}");
            }
        }
    }
    save_tab_restore(&data_dir, "human:restore-test", &state).unwrap();
    let record_text = std::fs::read_to_string(&restore_path).unwrap();
    assert!(!record_text.contains("secret-value"), "{record_text}");
    // Dropping the session kills the shell and its ConPTY.
    drop(first);

    // Second session: restart from the persisted record.
    let loaded = load_tab_restore(&data_dir, "human:restore-test").unwrap();
    let resolution = resolve_restore_cwd(&loaded.cwd, &root.to_string_lossy());
    assert!(!resolution.fell_back);
    let mut second = spawn_tab(
        resolution.cwd.clone().unwrap(),
        &inbox2,
        &restore_path,
        Some(&loaded),
        "restore-session-2",
    );
    assert!(
        wait_until(20, || {
            second.pump();
            latest_report(&inbox2).is_some()
        }),
        "restored session never reported"
    );
    // The restored diff is reported again (baseline folding),
    // so the next restart keeps it.
    let second_state = latest_report(&inbox2).unwrap();
    assert_eq!(
        second_state.cwd.to_ascii_lowercase(),
        sub.to_string_lossy().to_ascii_lowercase()
    );
    assert!(
        second_state
            .entries
            .iter()
            .any(|entry| entry.name == "TL_RESTORE_ADDED"),
        "{second_state:?}"
    );

    // Probe the actual shell environment and directory.
    let probe = base.join("probe.txt");
    let probe_text = probe.to_string_lossy().replace('\'', "''");
    second.write_str(&format!(
        "$names = @('TL_RESTORE_ADDED','TL_RESTORE_CHANGED','TL_RESTORE_DELETED',\
         'TL_RESTORE_EMPTIED','TL_RESTORE_NEW_TOKEN','TL_RESTORE_TOKEN'); \
         $lines = @(\"CWD=$((Get-Location).Path)\") + \
         ($names | ForEach-Object {{ if (Test-Path \"Env:$_\") \
           {{ \"$_=$((Get-Item \"Env:$_\").Value.Length):$((Get-Item \"Env:$_\").Value)\" }} \
           else {{ \"$_=ABSENT\" }} }}); \
         Set-Content -LiteralPath '{probe_text}' -Value $lines\r"
    ));
    assert!(
        wait_until(20, || {
            second.pump();
            probe.exists()
        }),
        "probe file never written"
    );
    drop(second);
    let probe_text = std::fs::read_to_string(&probe).unwrap();
    let value = |name: &str| {
        probe_text
            .lines()
            .find_map(|line| line.strip_prefix(&format!("{name}=")))
            .unwrap_or("<missing>")
            .to_string()
    };
    assert_eq!(
        value("CWD").to_ascii_lowercase(),
        sub.to_string_lossy().to_ascii_lowercase()
    );
    assert_eq!(value("TL_RESTORE_ADDED"), "11:added-value");
    assert_eq!(value("TL_RESTORE_CHANGED"), "13:changed-value");
    assert_eq!(value("TL_RESTORE_DELETED"), "ABSENT");
    assert_eq!(value("TL_RESTORE_EMPTIED"), "0:");
    // Secret-looking changes are not restored.
    assert_eq!(value("TL_RESTORE_NEW_TOKEN"), "ABSENT");
    assert_eq!(value("TL_RESTORE_TOKEN"), "19:parent-secret-value");

    for name in [
        "TL_RESTORE_CHANGED",
        "TL_RESTORE_DELETED",
        "TL_RESTORE_EMPTIED",
        "TL_RESTORE_TOKEN",
    ] {
        std::env::remove_var(name);
    }
    let _ = std::fs::remove_dir_all(&base);
}

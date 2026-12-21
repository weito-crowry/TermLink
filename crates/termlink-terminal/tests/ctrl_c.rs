//! ConPTY Ctrl+C regression check (2026-12-21): writing the
//! ETX byte to a human session interrupts the foreground
//! program. Ignored by default because it spawns pwsh and
//! takes ~20s, and because the result depends on the parent
//! process not having CTRL+C ignored: the ignore attribute
//! is inherited by children, and cargo sets it while running
//! tests, which makes every case fail for an unrelated
//! reason. Run the built test binary directly from a shell
//! (or clear the ignore flag in a wrapper first):
//!
//!   cargo test -p termlink-terminal --test ctrl_c --no-run
//!   <test-binary> --ignored --nocapture

use std::time::{Duration, Instant};
use termlink_terminal::{Session, SessionConfig, TerminalSize};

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

fn spawn_ready() -> Session {
    let mut session = Session::spawn(
        TerminalSize {
            columns: 100,
            rows: 30,
        },
        &SessionConfig::default(),
        || {},
    )
    .expect("spawn pwsh under ConPTY");
    std::thread::sleep(Duration::from_secs(2));
    session.pump();
    session.write_str("Write-Output ('READY'+'OK')\r");
    assert!(wait_for(&mut session, "READYOK", 15), "no prompt");
    session
}

fn interrupt_case(command: &str, seen: Option<&str>, marker: &str) {
    let mut session = spawn_ready();
    session.write_str(command);
    match seen {
        Some(needle) => assert!(wait_for(&mut session, needle, 15), "no output"),
        None => {
            std::thread::sleep(Duration::from_secs(2));
            session.pump();
        }
    }
    session.write_bytes(&[0x03]);
    std::thread::sleep(Duration::from_millis(800));
    session.pump();
    session.write_str(&format!("Write-Output ('AFTER'+'{marker}')\r"));
    assert!(
        wait_for(&mut session, &format!("AFTER{marker}"), 8),
        "Ctrl+C did not interrupt: {command}"
    );
    // Session drop kills the shell and its ConPTY.
}

#[test]
#[ignore = "spawns pwsh; run the test binary directly, cargo inherits CTRL+C ignore"]
fn ctrl_c_byte_interrupts_foreground_programs() {
    // pwsh cmdlet.
    interrupt_case(
        "Start-Sleep 30; Write-Output ('SLEPT'+'DONE')\r",
        None,
        "AOK",
    );
    // Native program with a default Ctrl+C handler.
    interrupt_case("ping -t 127.0.0.1\r", Some("TTL="), "BOK");
    // Native program translating CTRL_C_EVENT to an exception.
    let script = std::env::temp_dir().join("termlink_ctrlc_loop.py");
    std::fs::write(
        &script,
        "import time\nwhile True:\n    print('tick', flush=True)\n    time.sleep(0.5)\n",
    )
    .unwrap();
    interrupt_case(
        &format!("python -u '{}'\r", script.display()),
        Some("tick"),
        "COK",
    );
    let _ = std::fs::remove_file(&script);
}

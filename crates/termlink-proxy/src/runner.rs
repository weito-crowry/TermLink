//! The proxy process: run one shell command, relay its I/O
//! byte-wise, record observation metadata and output chunks, and
//! exit with the child's exit code.
//!
//! Transparency rules (design review item 3):
//! - stdout/stderr are relayed as separate byte streams, unmodified,
//!   in arrival order per stream. Recording happens after relay via
//!   the bounded chunk queue, so recording can never block or alter
//!   the relayed bytes.
//! - The exit code is the inner shell's exit code, unmodified. In
//!   particular an external program's non-zero code that the inner
//!   shell itself collapses (measured in Phase 0: `cmd.exe /c
//!   exit 7` surfaces as 1) is reported as the shell reported it;
//!   the proxy never guesses a "real" code.
//! - Recording failures (disk full, unwritable data directory, GUI
//!   not running) never fail the command. They are counted and
//!   dropped on the recording side only.
//! - stdin is relayed until EOF, then the child's stdin is closed
//!   so the child observes end-of-input. When stdin/stdout are a
//!   real terminal, stdio is inherited instead of piped so
//!   interactive input keeps working; chunk recording is skipped
//!   in that case (observation metadata is still recorded).
//! - TTY-inherited runs still register with Core (M6) so the
//!   automatic tab, exit notification and GUI interrupt work;
//!   output cannot be relayed to the tab and lease input cannot
//!   be injected through inherited stdio, which Core and the GUI
//!   surface explicitly instead of pretending otherwise.

use std::io::{self, IsTerminal, Read, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use termlink_core::chunk_queue::{ChunkQueue, ChunkQueueConfig};
use termlink_core::store::{DataStore, ObservationEvent};

use crate::core_link::{Control, CoreLink, RegisterInfo};
use crate::job::JobGuard;

/// Provisional per-run recorded-body cap (design log policy values
/// are not finalised yet). Chunk files are temporary display data
/// and are reclaimed by retention cleanup.
pub const DEFAULT_PER_RUN_CAP_BYTES: u64 = 1024 * 1024;

#[derive(Debug, Clone)]
pub struct ProxyOptions {
    pub command: String,
    pub execution_id: String,
    pub project_id: String,
    /// `None` disables recording entirely (relay only).
    pub data_dir: Option<PathBuf>,
    pub shell: String,
    pub cwd: Option<PathBuf>,
    /// Record output chunks (temporary display data). Metadata is
    /// recorded regardless when `data_dir` is set.
    pub record_body: bool,
    pub per_run_cap_bytes: u64,
    /// Relay this process's stdin to the child. Tests disable it
    /// so parallel test cases never compete for the harness stdin.
    pub relay_stdin: bool,
    /// Core pipe to register with for the automatic tab (N2).
    /// `None` disables the Core link; connection failure also
    /// degrades to file observation only (fail-open).
    pub core_pipe: Option<String>,
    /// Codex thread identity for tab aggregation, when known.
    pub codex_thread_id: String,
    /// Hook-rewritten command for original/rewritten display
    /// correspondence (M6). Empty when unknown (manual runs).
    pub rewritten_command: String,
}

impl ProxyOptions {
    pub fn new(command: impl Into<String>, execution_id: impl Into<String>) -> Self {
        ProxyOptions {
            command: command.into(),
            execution_id: execution_id.into(),
            project_id: String::new(),
            data_dir: None,
            shell: "pwsh.exe".to_string(),
            cwd: None,
            record_body: true,
            per_run_cap_bytes: DEFAULT_PER_RUN_CAP_BYTES,
            relay_stdin: true,
            core_pipe: None,
            codex_thread_id: String::new(),
            rewritten_command: String::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProxyOutcome {
    pub exit_code: i32,
    pub duration_ms: i64,
    pub stdout_bytes: u64,
    pub stderr_bytes: u64,
    pub recorded_bytes: u64,
    pub dropped_records: u64,
    pub recording_failures: u64,
    /// True when stdio was inherited from a terminal.
    pub tty_inherited: bool,
    /// True when the session registered with Core (automatic
    /// tab). False means file observation only.
    pub core_connected: bool,
    /// Display chunks dropped because Core/GUI could not keep
    /// up or Core went away. Relay and recording are unaffected.
    pub core_dropped_chunks: u64,
    /// True when a GUI interrupt terminated the child tree.
    pub interrupted: bool,
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// UTF-8 console prefix Codex itself prepends; mirroring it in the
/// inner shell keeps output bytes identical to the non-hook
/// baseline on Japanese Windows (Phase 0 measurement).
pub const UTF8_PREFIX: &str =
    "try { [Console]::OutputEncoding=[System.Text.Encoding]::UTF8 } catch {}\n";

/// Run the command and relay I/O. Returns the outcome; the caller
/// exits with `outcome.exit_code`.
pub fn run_proxy(options: &ProxyOptions) -> ProxyOutcome {
    let started = Instant::now();
    let cwd_string = options
        .cwd
        .clone()
        .or_else(|| std::env::current_dir().ok())
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();

    let store = options
        .data_dir
        .as_ref()
        .map(|dir| DataStore::new(dir.clone(), format!("proxy-{}", std::process::id())));
    let mut recording_failures: u64 = 0;
    if let Some(store) = &store {
        let event = ObservationEvent::Start {
            execution_id: options.execution_id.clone(),
            ts_ms: now_ms(),
            command: options.command.clone(),
            cwd: cwd_string.clone(),
            project_id: options.project_id.clone(),
            shell: options.shell.clone(),
        };
        if store.append_observation(&event).is_err() {
            recording_failures += 1;
        }
    }

    let tty = io::stdin().is_terminal() && io::stdout().is_terminal();
    // Register with Core before spawning so the automatic tab
    // exists from the first output. TTY-inherited runs register
    // too (M6): the tab, exit notification and GUI interrupt
    // work, while output relay and lease input stay unavailable
    // through inherited stdio. Failure degrades to file
    // observation and never delays the command beyond the
    // bounded connect attempt.
    let (core_link, control_receiver) = match &options.core_pipe {
        Some(pipe_name) => {
            let info = RegisterInfo {
                project_id: options.project_id.clone(),
                cwd: cwd_string.clone(),
                command: options.command.clone(),
                rewritten_command: options.rewritten_command.clone(),
                execution_id: options.execution_id.clone(),
                codex_thread_id: options.codex_thread_id.clone(),
                tty,
            };
            match CoreLink::connect(pipe_name, &info) {
                Some((link, receiver)) => (Some(Arc::new(link)), Some(receiver)),
                None => (None, None),
            }
        }
        None => (None, None),
    };
    let core_connected = core_link.is_some();
    let effective = format!("{UTF8_PREFIX}{}", options.command);
    let mut command = Command::new(&options.shell);
    command
        .args(["-NoLogo", "-NoProfile", "-Command"])
        .arg(&effective);
    if let Some(cwd) = &options.cwd {
        command.current_dir(cwd);
    }
    if tty {
        command
            .stdin(Stdio::inherit())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit());
    } else if options.relay_stdin || core_link.is_some() {
        // Piped stdin also when only GUI control injection may
        // write to it (Core connected, Codex stdin not relayed).
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
    } else {
        command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
    }

    let mut child: Child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            eprintln!("termlink proxy: failed to spawn {}: {error}", options.shell);
            let outcome = ProxyOutcome {
                exit_code: 127,
                duration_ms: started.elapsed().as_millis() as i64,
                stdout_bytes: 0,
                stderr_bytes: 0,
                recorded_bytes: 0,
                dropped_records: 0,
                recording_failures,
                tty_inherited: tty,
                core_connected: core_link.is_some(),
                core_dropped_chunks: 0,
                interrupted: false,
            };
            record_end(store.as_ref(), options, &outcome, &mut recording_failures);
            if let Some(link) = core_link {
                if let Ok(link) = Arc::try_unwrap(link) {
                    link.finish(outcome.exit_code);
                }
            }
            return ProxyOutcome {
                recording_failures,
                ..outcome
            };
        }
    };

    // Contain the child tree: if this proxy is terminated, the OS
    // terminates the inner shell and its descendants.
    let job = Arc::new(JobGuard::contain(child.id()));

    let queue = if !tty && options.record_body {
        store.as_ref().map(|store| {
            Arc::new(Mutex::new(ChunkQueue::start(
                store.clone(),
                options.execution_id.clone(),
                ChunkQueueConfig {
                    capacity: 1024,
                    per_run_cap_bytes: Some(options.per_run_cap_bytes),
                },
            )))
        })
    } else {
        None
    };

    // Child stdin is shared between the Codex stdin relay and
    // GUI control injection. Writes are serialised by the mutex
    // so the two sources never interleave byte-wise; which
    // source may write at all is the lease rule (N4), enforced
    // by Core before queueing a control message.
    let child_stdin: Arc<Mutex<Option<ChildStdin>>> = Arc::new(Mutex::new(child.stdin.take()));
    if !tty && options.relay_stdin {
        let child_stdin = Arc::clone(&child_stdin);
        let core_link = core_link.clone();
        thread::spawn(move || {
            // With Core connected, Codex stdin goes through Core
            // so the lease rule can hold it under a human lease
            // (N4); Core queues deliveries back as control
            // messages. Without Core (or on Core failure) input
            // is delivered directly: relay never stops.
            let direct = |child_stdin: &Arc<Mutex<Option<ChildStdin>>>, data: &[u8]| -> bool {
                let mut guard = child_stdin.lock().unwrap();
                match guard.as_mut() {
                    Some(target) => target.write_all(data).is_ok() && target.flush().is_ok(),
                    None => false,
                }
            };
            let mut stdin = io::stdin().lock();
            let mut buf = [0u8; 8192];
            loop {
                match stdin.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        let routed = core_link
                            .as_ref()
                            .map(|link| link.submit_codex_stdin(&buf[..n], false))
                            .unwrap_or(false);
                        if !routed && !direct(&child_stdin, &buf[..n]) {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
            // Codex stdin EOF: held under a human lease until a
            // human explicitly sends it; otherwise closes now.
            let routed = core_link
                .as_ref()
                .map(|link| link.submit_codex_stdin(&[], true))
                .unwrap_or(false);
            if !routed {
                *child_stdin.lock().unwrap() = None;
            }
        });
    }
    let interrupted = Arc::new(std::sync::atomic::AtomicBool::new(false));
    if let Some(control_receiver) = control_receiver {
        let child_stdin = Arc::clone(&child_stdin);
        let job = Arc::clone(&job);
        let interrupted = Arc::clone(&interrupted);
        thread::spawn(move || {
            while let Ok(control) = control_receiver.recv() {
                match control {
                    Control::StdinEof => {
                        *child_stdin.lock().unwrap() = None;
                    }
                    Control::Stdin(data) | Control::TerminalReply(data) => {
                        let mut guard = child_stdin.lock().unwrap();
                        if let Some(target) = guard.as_mut() {
                            let _ = target.write_all(&data);
                            let _ = target.flush();
                        }
                    }
                    Control::Interrupt => {
                        interrupted.store(true, std::sync::atomic::Ordering::Relaxed);
                        if let Some(job) = job.as_ref() {
                            // X2: normalise the interrupted exit
                            // to 130; the raw code and cause are
                            // recorded through the outcome.
                            job.terminate(130);
                        }
                    }
                }
            }
        });
    }

    let stdout_handle = if tty {
        None
    } else {
        child.stdout.take().map(|src| {
            relay(
                src,
                io::stdout(),
                "stdout",
                queue.clone(),
                core_link.clone(),
            )
        })
    };
    let stderr_handle = if tty {
        None
    } else {
        child.stderr.take().map(|src| {
            relay(
                src,
                io::stderr(),
                "stderr",
                queue.clone(),
                core_link.clone(),
            )
        })
    };

    let status = child.wait();
    let stdout_bytes = stdout_handle.and_then(|h| h.join().ok()).unwrap_or(0);
    let stderr_bytes = stderr_handle.and_then(|h| h.join().ok()).unwrap_or(0);

    let (recorded_bytes, dropped_records, queue_failures) = match queue {
        Some(queue) => {
            let queue = Arc::try_unwrap(queue)
                .ok()
                .and_then(|mutex| mutex.into_inner().ok());
            match queue {
                Some(queue) => {
                    let stats = queue.finish();
                    (
                        stats
                            .recorded_bytes
                            .load(std::sync::atomic::Ordering::Relaxed),
                        stats
                            .dropped_records
                            .load(std::sync::atomic::Ordering::Relaxed),
                        stats
                            .write_failures
                            .load(std::sync::atomic::Ordering::Relaxed),
                    )
                }
                None => (0, 0, 0),
            }
        }
        None => (0, 0, 0),
    };
    recording_failures += queue_failures;

    let interrupted = interrupted.load(std::sync::atomic::Ordering::Relaxed);
    let exit_code = match status {
        Ok(status) => status.code().unwrap_or(1),
        Err(_) => 1,
    };
    // All relay threads have joined, so every chunk was offered.
    // Finishing waits for the Core worker to flush the queue and
    // send the exit notification.
    let core_dropped_chunks = match core_link {
        Some(link) => {
            let dropped = link.dropped_chunks();
            match Arc::try_unwrap(link) {
                Ok(link) => {
                    link.finish(exit_code);
                    dropped
                }
                Err(link) => link.dropped_chunks(),
            }
        }
        None => 0,
    };
    let outcome = ProxyOutcome {
        exit_code,
        duration_ms: started.elapsed().as_millis() as i64,
        stdout_bytes,
        stderr_bytes,
        recorded_bytes,
        dropped_records,
        recording_failures,
        tty_inherited: tty,
        core_connected,
        core_dropped_chunks,
        interrupted,
    };
    record_end(store.as_ref(), options, &outcome, &mut recording_failures);
    ProxyOutcome {
        recording_failures,
        ..outcome
    }
}

fn record_end(
    store: Option<&DataStore>,
    options: &ProxyOptions,
    outcome: &ProxyOutcome,
    recording_failures: &mut u64,
) {
    if let Some(store) = store {
        let total = outcome.stdout_bytes + outcome.stderr_bytes;
        let event = ObservationEvent::End {
            execution_id: options.execution_id.clone(),
            ts_ms: now_ms(),
            exit_code: Some(outcome.exit_code),
            duration_ms: outcome.duration_ms,
            total_output_bytes: total as i64,
            saved_output_bytes: outcome.recorded_bytes as i64,
            truncated: outcome.dropped_records > 0,
        };
        if store.append_observation(&event).is_err() {
            *recording_failures += 1;
        }
    }
}

/// Relay one stream byte-wise. Recording is offered after the bytes
/// have been written to the real destination, and `offer` never
/// blocks, so relay order and timing are unaffected by recording.
fn relay<R: Read + Send + 'static, W: Write + Send + 'static>(
    mut src: R,
    mut dst: W,
    stream: &'static str,
    queue: Option<Arc<Mutex<ChunkQueue>>>,
    core_link: Option<Arc<CoreLink>>,
) -> thread::JoinHandle<u64> {
    thread::spawn(move || {
        let mut total: u64 = 0;
        let mut buf = [0u8; 8192];
        loop {
            match src.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    total += n as u64;
                    if dst.write_all(&buf[..n]).is_err() {
                        break;
                    }
                    let _ = dst.flush();
                    if let Some(queue) = &queue {
                        if let Ok(mut queue) = queue.lock() {
                            queue.offer(stream, buf[..n].to_vec());
                        }
                    }
                    if let Some(link) = &core_link {
                        link.offer(stream, &buf[..n]);
                    }
                }
                Err(_) => break,
            }
        }
        let _ = dst.flush();
        total
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn pwsh_available() -> bool {
        Command::new("pwsh.exe")
            .args(["-NoLogo", "-NoProfile", "-Command", "exit 0"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "termlink-m5-{tag}-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn exit_code_and_recording() {
        if !pwsh_available() {
            return;
        }
        let dir = temp_dir("exit");
        let mut options = ProxyOptions::new("Write-Output 'hello'; exit 3", "exec-test-1");
        options.data_dir = Some(dir.clone());
        options.relay_stdin = false;
        let outcome = run_proxy(&options);
        assert_eq!(outcome.exit_code, 3);
        assert!(outcome.stdout_bytes >= 5);
        let store = DataStore::new(&dir, "reader");
        let chunks = store.read_chunks("exec-test-1").unwrap();
        assert!(!chunks.is_empty());
        let index = dir
            .join("observations")
            .join("index")
            .join("exec-test-1.jsonl");
        let text = std::fs::read_to_string(index).unwrap();
        assert!(text.contains("\"kind\":\"start\""));
        assert!(text.contains("\"kind\":\"end\""));
        assert!(text.contains("\"exit_code\":3"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn external_exit_code_matches_inner_shell_baseline() {
        if !pwsh_available() {
            return;
        }
        // Non-hook baseline: the exact same command string through
        // a plain shell, as Codex would run it without the hook.
        // The inner shell collapses the external code (Phase 0:
        // exit 7 surfaces as 1); the proxy must report exactly
        // what the shell reports, never a guessed correction.
        let baseline = Command::new("pwsh.exe")
            .args(["-NoLogo", "-NoProfile", "-Command", "cmd.exe /c exit 7"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .unwrap()
            .code()
            .unwrap();
        let mut options = ProxyOptions::new("cmd.exe /c exit 7", "exec-test-ext");
        options.relay_stdin = false;
        let outcome = run_proxy(&options);
        assert_eq!(outcome.exit_code, baseline);
    }

    #[test]
    fn recording_failure_does_not_fail_command() {
        if !pwsh_available() {
            return;
        }
        // Data dir under a regular file: every recording write
        // fails, simulating disk-full / unwritable storage.
        let dir = temp_dir("diskfull");
        let blocker = dir.join("blocker");
        std::fs::write(&blocker, b"x").unwrap();
        let mut options = ProxyOptions::new("Write-Output 'ok'; exit 0", "exec-test-full");
        options.data_dir = Some(blocker.join("data"));
        options.relay_stdin = false;
        let outcome = run_proxy(&options);
        assert_eq!(outcome.exit_code, 0);
        assert!(outcome.recording_failures > 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn absent_core_degrades_to_file_observation() {
        if !pwsh_available() {
            return;
        }
        let dir = temp_dir("nocore");
        let mut options = ProxyOptions::new("Write-Output 'ok'; exit 0", "exec-test-nocore");
        options.data_dir = Some(dir.clone());
        options.relay_stdin = false;
        options.core_pipe = Some(r"\\.\pipe\termlink-core-absent-runner-test".to_string());
        let outcome = run_proxy(&options);
        assert_eq!(outcome.exit_code, 0);
        assert!(!outcome.core_connected);
        let store = DataStore::new(&dir, "reader");
        assert!(!store.read_chunks("exec-test-nocore").unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn body_recording_off_still_records_metadata() {
        if !pwsh_available() {
            return;
        }
        let dir = temp_dir("nobody");
        let mut options = ProxyOptions::new("Write-Output 'hello'", "exec-test-nobody");
        options.data_dir = Some(dir.clone());
        options.record_body = false;
        options.relay_stdin = false;
        let outcome = run_proxy(&options);
        assert_eq!(outcome.exit_code, 0);
        assert_eq!(outcome.recorded_bytes, 0);
        assert!(!Path::new(&dir)
            .join("observations")
            .join("chunks")
            .join("exec-test-nobody.jsonl")
            .exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}

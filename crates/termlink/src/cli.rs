//! Argument handling for the `core`, `proxy`, `hook` and `mcp`
//! roles.
//!
//! These roles are invoked by Codex hooks, not typed by hand, so
//! the interface favours explicit named arguments that survive
//! PowerShell single-quoting unchanged.

use std::path::PathBuf;

use termlink_core::{load_settings, DataStore};
use termlink_proxy::hook::{rewrite_command, run_post, run_pre, HookOptions};
use termlink_proxy::registration::{check, register, unregister, RegistrationOptions};
use termlink_proxy::runner::{run_proxy, ProxyOptions};

struct Args {
    values: Vec<String>,
}

impl Args {
    fn new(values: &[String]) -> Self {
        Args {
            values: values.to_vec(),
        }
    }

    fn flag(&self, name: &str) -> Option<String> {
        self.values
            .iter()
            .position(|arg| arg == name)
            .and_then(|index| self.values.get(index + 1))
            .cloned()
    }

    fn has(&self, name: &str) -> bool {
        self.values.iter().any(|arg| arg == name)
    }
}

/// Default data directory: explicit flag, then environment, then
/// the per-user local app data folder. `None` means relay-only.
fn data_dir(args: &Args) -> Option<PathBuf> {
    if args.has("--no-record") {
        return None;
    }
    if let Some(dir) = args.flag("--data-dir") {
        return Some(PathBuf::from(dir));
    }
    if let Ok(dir) = std::env::var("TERMLINK_DATA_DIR") {
        if !dir.is_empty() {
            return Some(PathBuf::from(dir));
        }
    }
    if std::env::var("TERMLINK_RECORDING").as_deref() == Ok("off") {
        return None;
    }
    std::env::var("LOCALAPPDATA")
        .ok()
        .filter(|dir| !dir.is_empty())
        .map(|dir| PathBuf::from(dir).join("TermLink").join("data"))
}

fn record_body(args: &Args) -> bool {
    args.flag("--record-body").as_deref() != Some("off")
}

fn exe_path(args: &Args) -> PathBuf {
    args.flag("--exe")
        .map(PathBuf::from)
        .or_else(|| std::env::current_exe().ok())
        .unwrap_or_else(|| PathBuf::from("termlink.exe"))
}

pub fn run_core_role(args: &[String]) -> i32 {
    let args = Args::new(args);
    let mut options = termlink_host::CoreOptions {
        data_dir: data_dir(&args),
        ..Default::default()
    };
    if let Some(pipe) = args.flag("--pipe") {
        options.pipe_name = pipe;
    }
    if let Some(idle_ms) = args.flag("--idle-exit-ms") {
        if let Ok(idle_ms) = idle_ms.parse::<u64>() {
            options.idle_exit = std::time::Duration::from_millis(idle_ms);
        }
    } else if let Some(dir) = &options.data_dir {
        // M7: resident Core setting disables idle exit. The
        // settings file is re-read by Core itself for lease TTL,
        // aggregation and retention.
        if load_settings(dir).0.core_resident {
            options.idle_exit = std::time::Duration::ZERO;
        }
    }
    match termlink_host::run_core(&options) {
        Ok(_) => 0,
        Err(error) => {
            eprintln!("termlink core: {error}");
            1
        }
    }
}

pub fn run_proxy_role(args: &[String]) -> i32 {
    let args = Args::new(args);
    let Some(command) = args.flag("--command") else {
        eprintln!("termlink proxy: --command is required");
        return 2;
    };
    let execution_id = args
        .flag("--execution-id")
        .unwrap_or_else(|| format!("exec-manual-{}", std::process::id()));
    let mut options = ProxyOptions::new(command, execution_id);
    options.project_id = args.flag("--project-id").unwrap_or_default();
    options.data_dir = data_dir(&args);
    options.record_body = record_body(&args);
    // M7 settings: per-run body cap from settings, and the
    // recording exclusion filter also gates observation/chunk
    // recording in the proxy (history is filtered again in Core).
    if let Some(dir) = options.data_dir.clone() {
        let settings = load_settings(&dir).0;
        options.per_run_cap_bytes = settings.output_body_per_run_bytes.max(0) as u64;
        let filter = DataStore::new(dir, "proxy").load_recording_filter();
        if !filter.should_record(&options.project_id, &options.command) {
            options.data_dir = None;
        }
    }
    if let Some(shell) = args.flag("--shell") {
        options.shell = shell;
    }
    if let Some(cwd) = args.flag("--cwd") {
        options.cwd = Some(PathBuf::from(cwd));
    }
    // Core link (N2): on by default so Codex executions register
    // as automatic tabs when Core is running; absence degrades
    // to file observation. The hook rewrite does not pass these
    // flags, keeping the trusted definition stable.
    options.core_pipe =
        if args.has("--no-core") || std::env::var("TERMLINK_CORE").as_deref() == Ok("off") {
            None
        } else if let Some(pipe) = args.flag("--core-pipe") {
            Some(pipe)
        } else if let Ok(pipe) = std::env::var("TERMLINK_CORE_PIPE") {
            if pipe.is_empty() {
                Some(termlink_proxy::core_link::DEFAULT_CORE_PIPE.to_string())
            } else {
                Some(pipe)
            }
        } else {
            Some(termlink_proxy::core_link::DEFAULT_CORE_PIPE.to_string())
        };
    options.codex_thread_id = args
        .flag("--codex-thread-id")
        .or_else(|| std::env::var("CODEX_THREAD_ID").ok())
        .unwrap_or_default();
    // Reconstruct the hook-rewritten command from the arguments
    // the hook actually passed (M6), so the ledger can show the
    // original/rewritten correspondence without changing the
    // trusted hook definition. Only flags present on this
    // command line are reproduced.
    options.rewritten_command = rewrite_command(
        &options.command,
        &options.execution_id,
        &HookOptions {
            exe_path: exe_path(&args),
            project_id: options.project_id.clone(),
            project_root: None,
            data_dir: args.flag("--data-dir").map(PathBuf::from),
            record_body: options.record_body,
        },
    );
    let outcome = run_proxy(&options);
    outcome.exit_code
}

fn hook_options(args: &Args) -> HookOptions {
    HookOptions {
        exe_path: exe_path(args),
        project_id: args.flag("--project-id").unwrap_or_default(),
        project_root: args.flag("--project-root").map(PathBuf::from),
        data_dir: data_dir(args),
        record_body: record_body(args),
    }
}

fn registration_options(args: &Args) -> RegistrationOptions {
    RegistrationOptions {
        exe_path: exe_path(args),
        project_id: args.flag("--project-id").unwrap_or_default(),
        project_root: args.flag("--project-root").map(PathBuf::from),
        data_dir: data_dir(args),
        record_body: record_body(args),
    }
}

pub fn run_hook_role(args: &[String]) -> i32 {
    let Some(sub) = args.first().map(String::as_str) else {
        eprintln!("termlink hook: subcommand required (pre|post|register|unregister|check)");
        return 2;
    };
    let rest = Args::new(&args[1..]);
    match sub {
        "pre" => run_pre(&hook_options(&rest)),
        "post" => run_post(&hook_options(&rest)),
        "register" | "unregister" | "check" => {
            let Some(hooks_file) = rest.flag("--hooks-file").map(PathBuf::from) else {
                eprintln!("termlink hook {sub}: --hooks-file is required");
                return 2;
            };
            let options = registration_options(&rest);
            match sub {
                "register" => match register(&hooks_file, &options) {
                    Ok(_) => {
                        println!("registered: {}", hooks_file.display());
                        println!("next: review and trust the definitions in Codex (/hooks)");
                        0
                    }
                    Err(error) => {
                        eprintln!("termlink hook register: {error}");
                        1
                    }
                },
                "unregister" => match unregister(&hooks_file) {
                    Ok(removed) => {
                        println!(
                            "{}: {}",
                            if removed {
                                "unregistered"
                            } else {
                                "nothing to remove"
                            },
                            hooks_file.display()
                        );
                        0
                    }
                    Err(error) => {
                        eprintln!("termlink hook unregister: {error}");
                        1
                    }
                },
                _ => {
                    let report = check(&hooks_file, &options);
                    println!("{}", report.to_json());
                    if report.ok() {
                        0
                    } else {
                        1
                    }
                }
            }
        }
        other => {
            eprintln!("termlink hook: unknown subcommand {other}");
            2
        }
    }
}

/// Read-only MCP server role. Stdout is the MCP channel, so
/// nothing here may print to it; diagnostics go to stderr. The
/// data directory resolves exactly like the other roles, and
/// `--pipe` / `TERMLINK_CORE_PIPE` select a non-default Core
/// (tests, side-by-side instances).
pub fn run_mcp_role(args: &[String]) -> i32 {
    let args = Args::new(args);
    let mut options = termlink_host::McpOptions {
        data_dir: data_dir(&args),
        ..Default::default()
    };
    if let Some(pipe) = args.flag("--pipe").or_else(|| args.flag("--core-pipe")) {
        options.pipe_name = pipe;
    } else if let Ok(pipe) = std::env::var("TERMLINK_CORE_PIPE") {
        if !pipe.is_empty() {
            options.pipe_name = pipe;
        }
    }
    match termlink_host::run_mcp(&options) {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("termlink mcp: {error}");
            1
        }
    }
}

//! TermLink single-executable entry point.
//!
//! One executable serves three roles, selected by the first argument:
//!
//! - no argument, or `gui`: the terminal GUI (M2)
//! - `core`: the session-owning Core host (N1), started on demand
//! - `proxy`: the command proxy used by the Codex hook rewrite (M5)
//! - `hook`: the Codex `PreToolUse` / `PostToolUse` handler (M5)
//! - `mcp`: read-only MCP server over stdio for LLM clients
//!
//! Keeping one executable at a stable path matters: hook trust is
//! recorded against the exact hook definition, so a moving path or a
//! changing definition forces re-trust. Unimplemented roles fail
//! loudly instead of pretending to succeed.
//!
//! The executable uses the Windows (GUI) subsystem so launching
//! it from Explorer opens only the GUI, with no console window
//! alongside. CLI roles attach to the parent console at startup
//! (see `termlink_host::console`) so terminal launches still get
//! working stdin/stdout/stderr; pipe-based hook/proxy launches
//! are unaffected.

// GUI subsystem: no console window on Explorer launch. CLI
// roles re-attach to the parent console in `main`.
#![cfg_attr(windows, windows_subsystem = "windows")]

mod cli;
mod core_gui;
mod gui;

use std::env;
use std::path::PathBuf;
use std::process::ExitCode;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Role {
    Gui,
    Core,
    Proxy,
    Hook,
    Mcp,
    Help,
    Version,
}

fn parse_role(args: &[String]) -> Result<Role, String> {
    match args.first().map(String::as_str) {
        None | Some("gui") => Ok(Role::Gui),
        Some("core") => Ok(Role::Core),
        Some("proxy") => Ok(Role::Proxy),
        Some("hook") => Ok(Role::Hook),
        Some("mcp") => Ok(Role::Mcp),
        Some("--help" | "-h" | "help") => Ok(Role::Help),
        Some("--version" | "-V" | "version") => Ok(Role::Version),
        Some(other) => Err(format!("unknown role: {other}")),
    }
}

fn print_help() {
    println!("TermLink - lightweight Windows terminal with Codex command relay");
    println!();
    println!("Usage:");
    println!("  termlink          start the GUI");
    println!("  termlink gui      start the GUI");
    println!("  termlink core     run the Core host (started on demand)");
    println!("  termlink proxy    run as the command proxy (used by hooks)");
    println!("  termlink hook     Codex hook handler (pre|post|register|unregister|check)");
    println!("  termlink mcp      read-only MCP server over stdio (for LLM clients)");
    println!("  termlink --help   show this help");
    println!("  termlink --version");
}

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    let role = parse_role(&args);
    if !matches!(role, Ok(Role::Gui)) {
        // GUI-subsystem executable: CLI roles need the parent
        // console attached before any stdio use. Pipe/null
        // stdio (hook, proxy, Core) is left untouched.
        termlink_host::console::attach_parent_console_for_cli();
    }
    match role {
        Ok(Role::Help) => {
            print_help();
            ExitCode::SUCCESS
        }
        Ok(Role::Version) => {
            println!("termlink {}", env!("CARGO_PKG_VERSION"));
            ExitCode::SUCCESS
        }
        Ok(Role::Gui) => {
            let selftest = args
                .iter()
                .position(|arg| arg == "--selftest")
                .and_then(|index| args.get(index + 1))
                .map(PathBuf::from);
            match gui::run(gui::GuiOptions { selftest }) {
                Ok(()) => ExitCode::SUCCESS,
                Err(message) => {
                    eprintln!("termlink: {message}");
                    ExitCode::from(1)
                }
            }
        }
        Ok(Role::Core) => {
            let code = cli::run_core_role(&args[1..]);
            std::process::exit(code);
        }
        Ok(Role::Proxy) => {
            let code = cli::run_proxy_role(&args[1..]);
            // Preserve the full child exit code, including values
            // ExitCode (u8) cannot carry.
            std::process::exit(code);
        }
        Ok(Role::Hook) => {
            let code = cli::run_hook_role(&args[1..]);
            std::process::exit(code);
        }
        Ok(Role::Mcp) => {
            let code = cli::run_mcp_role(&args[1..]);
            std::process::exit(code);
        }
        Err(message) => {
            eprintln!("termlink: {message}");
            print_help();
            ExitCode::from(2)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| value.to_string()).collect()
    }

    #[test]
    fn no_argument_is_gui() {
        assert_eq!(parse_role(&args(&[])), Ok(Role::Gui));
    }

    #[test]
    fn roles_parse() {
        assert_eq!(parse_role(&args(&["core"])), Ok(Role::Core));
        assert_eq!(parse_role(&args(&["proxy"])), Ok(Role::Proxy));
        assert_eq!(parse_role(&args(&["hook"])), Ok(Role::Hook));
        assert_eq!(parse_role(&args(&["mcp"])), Ok(Role::Mcp));
    }

    #[test]
    fn unknown_role_is_an_error() {
        assert!(parse_role(&args(&["bogus"])).is_err());
    }
}

//! Codex hook handling (`termlink hook pre` / `hook post`).
//!
//! Phase 0 verified the contract on the real path:
//! - PreToolUse receives a JSON payload on stdin (`tool_name`,
//!   `tool_use_id`, `cwd`, `tool_input.command`, ...). Returning
//!   `permissionDecision="allow"` together with
//!   `updatedInput.command` rewrites the command; the approval
//!   check then applies to the rewritten command (P0-09), and the
//!   hook's allow does not exempt approval.
//! - Returning nothing (empty stdout, exit 0) passes the command
//!   through unchanged. Every non-target case and every internal
//!   error takes this fail-open path so TermLink can never block
//!   or break Codex execution.
//! - PostToolUse is observation only. The proxy records start/end
//!   itself; the post hook records that Codex observed completion,
//!   in a separate per-execution file so the single-writer rule
//!   for observation files is kept.
//!
//! The rewritten command invokes this same executable's `proxy`
//! role with the original command as a single-quoted argument
//! (single quotes doubled, PowerShell escaping) plus the
//! exit-code propagation suffix measured in Phase 0.

use std::fs::OpenOptions;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::json::{parse, Value};
use crate::{decode_hook_input, with_exit_code_propagation};

#[derive(Debug, Clone, Default)]
pub struct HookOptions {
    /// Absolute path of this executable, used in the rewrite.
    pub exe_path: PathBuf,
    pub project_id: String,
    /// When set, only commands whose cwd is inside this root are
    /// rewritten (project gate).
    pub project_root: Option<PathBuf>,
    pub data_dir: Option<PathBuf>,
    pub record_body: bool,
}

/// Deterministic execution id from the tool call identity, so the
/// pre hook, the proxy and the post hook all agree on it without
/// a shared state file.
pub fn execution_id_for(session_id: &str, tool_use_id: &str) -> String {
    // FNV-1a 64-bit; ids only need to be unique per tool call, not
    // cryptographic.
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in session_id.bytes().chain([0]).chain(tool_use_id.bytes()) {
        hash ^= byte as u64;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("exec-{hash:016x}")
}

/// PowerShell single-quote a string argument.
pub fn ps_single_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

/// Build the rewritten command for one original command.
pub fn rewrite_command(original: &str, execution_id: &str, options: &HookOptions) -> String {
    let mut parts: Vec<String> = vec![
        "&".to_string(),
        ps_single_quote(&options.exe_path.to_string_lossy()),
        "proxy".to_string(),
        "--execution-id".to_string(),
        ps_single_quote(execution_id),
    ];
    if !options.project_id.is_empty() {
        parts.push("--project-id".to_string());
        parts.push(ps_single_quote(&options.project_id));
    }
    if let Some(data_dir) = &options.data_dir {
        parts.push("--data-dir".to_string());
        parts.push(ps_single_quote(&data_dir.to_string_lossy()));
    }
    if !options.record_body {
        parts.push("--record-body".to_string());
        parts.push("off".to_string());
    }
    parts.push("--command".to_string());
    parts.push(ps_single_quote(original));
    with_exit_code_propagation(&parts.join(" "))
}

/// True when the command already runs through the TermLink proxy;
/// rewriting again would nest proxies.
pub fn already_proxied(command: &str) -> bool {
    command.contains("proxy --execution-id") || command.contains("proxy '--execution-id'")
}

fn cwd_inside(cwd: &str, root: &Path) -> bool {
    let cwd_norm = cwd.replace('/', "\\").to_lowercase();
    let root_norm = root
        .to_string_lossy()
        .replace('/', "\\")
        .trim_end_matches('\\')
        .to_lowercase();
    cwd_norm == root_norm || cwd_norm.starts_with(&format!("{root_norm}\\"))
}

/// Decide the PreToolUse response for one payload. `None` means
/// pass through unchanged.
pub fn pre_response(payload: &Value, options: &HookOptions) -> Option<Value> {
    if payload.get("tool_name").and_then(Value::as_str) != Some("Bash") {
        return None;
    }
    let command = payload
        .get("tool_input")
        .and_then(|input| input.get("command"))
        .and_then(Value::as_str)?;
    if command.trim().is_empty() || already_proxied(command) {
        return None;
    }
    if let Some(root) = &options.project_root {
        let cwd = payload.get("cwd").and_then(Value::as_str).unwrap_or("");
        if !cwd_inside(cwd, root) {
            return None;
        }
    }
    let session_id = payload
        .get("session_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let tool_use_id = payload
        .get("tool_use_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let execution_id = if tool_use_id.is_empty() {
        // No stable identity: fall back to time+pid uniqueness.
        format!(
            "exec-{:x}-{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_millis())
                .unwrap_or(0),
            std::process::id()
        )
    } else {
        execution_id_for(session_id, tool_use_id)
    };
    let rewritten = rewrite_command(command, &execution_id, options);
    Some(Value::Object(vec![(
        "hookSpecificOutput".to_string(),
        Value::Object(vec![
            (
                "hookEventName".to_string(),
                Value::Str("PreToolUse".to_string()),
            ),
            (
                "permissionDecision".to_string(),
                Value::Str("allow".to_string()),
            ),
            (
                "updatedInput".to_string(),
                Value::Object(vec![("command".to_string(), Value::Str(rewritten))]),
            ),
        ]),
    )]))
}

/// Record a PostToolUse observation. Best-effort: failures are
/// ignored so the hook never disturbs Codex.
pub fn record_post(payload: &Value, options: &HookOptions) {
    let Some(data_dir) = &options.data_dir else {
        return;
    };
    if payload.get("tool_name").and_then(Value::as_str) != Some("Bash") {
        return;
    }
    let session_id = payload
        .get("session_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let tool_use_id = payload
        .get("tool_use_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    if tool_use_id.is_empty() {
        return;
    }
    let execution_id = execution_id_for(session_id, tool_use_id);
    let dir = data_dir.join("observations").join("post");
    if std::fs::create_dir_all(&dir).is_err() {
        return;
    }
    let line = Value::Object(vec![
        ("kind".to_string(), Value::Str("post".to_string())),
        ("execution_id".to_string(), Value::Str(execution_id.clone())),
        (
            "ts".to_string(),
            Value::Num(
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map(|d| d.as_millis().to_string())
                    .unwrap_or_else(|_| "0".to_string()),
            ),
        ),
        (
            "tool_use_id".to_string(),
            Value::Str(tool_use_id.to_string()),
        ),
    ])
    .to_compact();
    let path = dir.join(format!("{execution_id}.jsonl"));
    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(file, "{line}");
    }
}

fn read_payload() -> Option<Value> {
    let mut bytes = Vec::new();
    io::stdin().lock().read_to_end(&mut bytes).ok()?;
    // Explicit UTF-8 decode: the Phase 0 mojibake fix.
    let text = decode_hook_input(&bytes);
    parse(&text).ok()
}

/// `termlink hook pre`: read payload, maybe emit rewrite JSON.
/// Always exits 0 (fail-open).
pub fn run_pre(options: &HookOptions) -> i32 {
    if let Some(payload) = read_payload() {
        if let Some(response) = pre_response(&payload, options) {
            let mut stdout = io::stdout().lock();
            let _ = writeln!(stdout, "{}", response.to_compact());
            let _ = stdout.flush();
        }
    }
    0
}

/// `termlink hook post`: record observation, emit nothing.
pub fn run_post(options: &HookOptions) -> i32 {
    if let Some(payload) = read_payload() {
        record_post(&payload, options);
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn options() -> HookOptions {
        HookOptions {
            exe_path: PathBuf::from("C:\\TermLink\\termlink.exe"),
            project_id: "proj-1".to_string(),
            project_root: None,
            data_dir: Some(PathBuf::from("C:\\TermLink\\data")),
            record_body: true,
        }
    }

    fn payload(command: &str) -> Value {
        parse(&format!(
            r#"{{"session_id":"s1","cwd":"C:\\work\\proj","hook_event_name":"PreToolUse","tool_name":"Bash","tool_use_id":"t1","tool_input":{{"command":{}}}}}"#,
            Value::Str(command.to_string()).to_compact()
        ))
        .unwrap()
    }

    #[test]
    fn rewrites_with_proxy_and_exit_propagation() {
        let response = pre_response(&payload("Write-Output '日本語テスト'"), &options()).unwrap();
        let command = response
            .get("hookSpecificOutput")
            .and_then(|o| o.get("updatedInput"))
            .and_then(|u| u.get("command"))
            .and_then(Value::as_str)
            .unwrap();
        assert!(command.contains("proxy --execution-id"));
        assert!(command.contains("Write-Output ''日本語テスト''"));
        assert!(command.ends_with("; exit $LASTEXITCODE"));
        let decision = response
            .get("hookSpecificOutput")
            .and_then(|o| o.get("permissionDecision"))
            .and_then(Value::as_str);
        assert_eq!(decision, Some("allow"));
    }

    #[test]
    fn execution_id_is_deterministic() {
        assert_eq!(execution_id_for("s", "t"), execution_id_for("s", "t"));
        assert_ne!(execution_id_for("s", "t1"), execution_id_for("s", "t2"));
    }

    #[test]
    fn non_bash_and_empty_pass_through() {
        let mut value = payload("ls");
        value.set("tool_name", Value::Str("Read".to_string()));
        assert!(pre_response(&value, &options()).is_none());
        assert!(pre_response(&payload("  "), &options()).is_none());
    }

    #[test]
    fn already_proxied_is_not_rewritten_again() {
        let once = rewrite_command("ls", "exec-x", &options());
        assert!(pre_response(&payload(&once), &options()).is_none());
    }

    #[test]
    fn cwd_gate_limits_to_project_root() {
        let mut opts = options();
        opts.project_root = Some(PathBuf::from("C:\\work\\proj"));
        assert!(pre_response(&payload("ls"), &opts).is_some());
        let mut outside = payload("ls");
        outside.set("cwd", Value::Str("C:\\elsewhere".to_string()));
        assert!(pre_response(&outside, &opts).is_none());
        // Sibling prefix must not match.
        let mut sibling = payload("ls");
        sibling.set("cwd", Value::Str("C:\\work\\proj2".to_string()));
        assert!(pre_response(&sibling, &opts).is_none());
    }

    #[test]
    fn single_quote_escaping() {
        assert_eq!(ps_single_quote("a'b"), "'a''b'");
        assert_eq!(ps_single_quote("plain"), "'plain'");
    }
}

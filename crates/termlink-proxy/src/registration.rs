//! Hook definition generation, non-destructive registration and
//! removal, and self-check.
//!
//! Lessons encoded here:
//! - Definition generation is deterministic: same inputs produce
//!   byte-identical `hooks.json` content, so an unchanged
//!   registration never forces re-trust (P0-09 follow-up: one
//!   non-firing round was suspected to come from a definition
//!   detail difference).
//! - Registration merges into an existing `hooks.json` without
//!   touching other tools' entries, and removal deletes only
//!   TermLink's entries. Other hooks keep their order; TermLink's
//!   entries are appended after them.
//! - `check` verifies the definition on disk and simulates a
//!   rewrite, so a broken registration is visible before relying
//!   on it (firing self-check at the definition level; real-path
//!   firing still needs Codex trust, which only the user grants).

use std::io;
use std::path::{Path, PathBuf};

use termlink_core::store::atomic_write;

use crate::hook::{pre_response, ps_single_quote, HookOptions};
use crate::json::{parse, Value};

pub const PRE_STATUS: &str = "TermLink proxy rewrite";
pub const POST_STATUS: &str = "TermLink observation";
pub const HOOK_TIMEOUT_SECS: u32 = 30;

#[derive(Debug, Clone, Default)]
pub struct RegistrationOptions {
    pub exe_path: PathBuf,
    pub project_id: String,
    pub project_root: Option<PathBuf>,
    pub data_dir: Option<PathBuf>,
    pub record_body: bool,
}

fn hook_command(role: &str, options: &RegistrationOptions) -> String {
    let mut parts: Vec<String> = vec![
        "&".to_string(),
        ps_single_quote(&options.exe_path.to_string_lossy()),
        "hook".to_string(),
        role.to_string(),
    ];
    if !options.project_id.is_empty() {
        parts.push("--project-id".to_string());
        parts.push(ps_single_quote(&options.project_id));
    }
    if let Some(root) = &options.project_root {
        parts.push("--project-root".to_string());
        parts.push(ps_single_quote(&root.to_string_lossy()));
    }
    if let Some(data_dir) = &options.data_dir {
        parts.push("--data-dir".to_string());
        parts.push(ps_single_quote(&data_dir.to_string_lossy()));
    }
    if !options.record_body {
        parts.push("--record-body".to_string());
        parts.push("off".to_string());
    }
    parts.join(" ")
}

fn entry(role: &str, status: &str, options: &RegistrationOptions) -> Value {
    Value::Object(vec![
        ("matcher".to_string(), Value::Str("Bash".to_string())),
        (
            "hooks".to_string(),
            Value::Array(vec![Value::Object(vec![
                ("type".to_string(), Value::Str("command".to_string())),
                (
                    "command".to_string(),
                    Value::Str(hook_command(role, options)),
                ),
                (
                    "timeout".to_string(),
                    Value::Num(HOOK_TIMEOUT_SECS.to_string()),
                ),
                ("statusMessage".to_string(), Value::Str(status.to_string())),
            ])]),
        ),
    ])
}

/// Is this matcher entry one of TermLink's?
fn is_termlink_entry(entry: &Value) -> bool {
    let Some(hooks) = entry.get("hooks").and_then(Value::as_array) else {
        return false;
    };
    hooks.iter().any(|hook| {
        let status = hook.get("statusMessage").and_then(Value::as_str);
        let command = hook.get("command").and_then(Value::as_str).unwrap_or("");
        matches!(status, Some(PRE_STATUS) | Some(POST_STATUS))
            && (command.contains(" hook pre") || command.contains(" hook post"))
    })
}

fn load_hooks_file(path: &Path) -> io::Result<Value> {
    if !path.exists() {
        return Ok(Value::Object(vec![]));
    }
    let text = std::fs::read_to_string(path)?;
    parse(&text).map_err(|error| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("existing hooks file is not valid JSON, refusing to modify: {error}"),
        )
    })
}

fn ensure_hooks_object(root: &mut Value) -> io::Result<&mut Vec<(String, Value)>> {
    if root.get("hooks").is_none() {
        root.set("hooks", Value::Object(vec![]));
    }
    root.get_mut("hooks")
        .and_then(Value::as_object_mut)
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "existing hooks file: \"hooks\" is not an object, refusing to modify",
            )
        })
}

fn set_event_entries(
    hooks: &mut Vec<(String, Value)>,
    event: &str,
    new_entry: Option<Value>,
) -> io::Result<()> {
    let slot = hooks.iter_mut().find(|(name, _)| name == event);
    match slot {
        Some((_, value)) => {
            let entries = value.as_array_mut().ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("existing hooks file: \"{event}\" is not an array, refusing to modify"),
                )
            })?;
            entries.retain(|entry| !is_termlink_entry(entry));
            if let Some(entry) = new_entry {
                entries.push(entry);
            }
        }
        None => {
            if let Some(entry) = new_entry {
                hooks.push((event.to_string(), Value::Array(vec![entry])));
            }
        }
    }
    Ok(())
}

/// Register (or refresh) TermLink's Pre/Post entries in
/// `hooks_file`, preserving everything else. Returns the exact
/// content written; identical inputs produce identical bytes.
pub fn register(hooks_file: &Path, options: &RegistrationOptions) -> io::Result<String> {
    let mut root = load_hooks_file(hooks_file)?;
    {
        let hooks = ensure_hooks_object(&mut root)?;
        set_event_entries(hooks, "PreToolUse", Some(entry("pre", PRE_STATUS, options)))?;
        set_event_entries(
            hooks,
            "PostToolUse",
            Some(entry("post", POST_STATUS, options)),
        )?;
    }
    let content = root.to_pretty();
    atomic_write(hooks_file, content.as_bytes())?;
    Ok(content)
}

/// Remove TermLink's entries, preserving everything else. When
/// nothing but an empty hooks object remains, the file is deleted
/// so unregistration leaves no residue.
pub fn unregister(hooks_file: &Path) -> io::Result<bool> {
    if !hooks_file.exists() {
        return Ok(false);
    }
    let mut root = load_hooks_file(hooks_file)?;
    let mut removed_any = false;
    if root.get("hooks").is_some() {
        let hooks = ensure_hooks_object(&mut root)?;
        for event in ["PreToolUse", "PostToolUse"] {
            if let Some((_, value)) = hooks.iter_mut().find(|(name, _)| name == event) {
                if let Some(entries) = value.as_array_mut() {
                    let before = entries.len();
                    entries.retain(|entry| !is_termlink_entry(entry));
                    removed_any |= entries.len() != before;
                }
            }
        }
        // Drop event keys left empty by our removal.
        hooks.retain(|(_, value)| !matches!(value, Value::Array(items) if items.is_empty()));
    }
    let only_empty_hooks = match root.as_object() {
        Some(fields) => fields.iter().all(|(name, value)| {
            name == "hooks" && matches!(value, Value::Object(inner) if inner.is_empty())
        }),
        None => false,
    };
    if only_empty_hooks {
        std::fs::remove_file(hooks_file)?;
    } else {
        atomic_write(hooks_file, root.to_pretty().as_bytes())?;
    }
    Ok(removed_any)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckReport {
    pub hooks_file_exists: bool,
    pub pre_registered: bool,
    pub post_registered: bool,
    pub exe_exists: bool,
    /// A simulated PreToolUse payload rewrites through the proxy
    /// with exit-code propagation.
    pub rewrite_simulation_ok: bool,
    /// Registered entries byte-match the definition generated
    /// from the current options. When false after a registration
    /// exists, the definition changed (exe path, project, data
    /// directory, ...) and Codex trust must be granted again
    /// for the new definition (M6 registration UX).
    pub definition_current: bool,
    /// Exe path named by the registered PreToolUse entry, when
    /// one is registered. Lets the GUI show that registration
    /// points at a different (e.g. moved or stale) exe.
    pub registered_exe_path: String,
    /// Existing hooks.json could not be parsed; registration
    /// refuses to modify it (non-destructive rule).
    pub hooks_file_invalid: bool,
}

impl CheckReport {
    pub fn ok(&self) -> bool {
        self.hooks_file_exists
            && self.pre_registered
            && self.post_registered
            && self.exe_exists
            && self.rewrite_simulation_ok
    }

    pub fn to_json(&self) -> String {
        Value::Object(vec![
            (
                "hooks_file_exists".to_string(),
                Value::Bool(self.hooks_file_exists),
            ),
            (
                "pre_registered".to_string(),
                Value::Bool(self.pre_registered),
            ),
            (
                "post_registered".to_string(),
                Value::Bool(self.post_registered),
            ),
            ("exe_exists".to_string(), Value::Bool(self.exe_exists)),
            (
                "rewrite_simulation_ok".to_string(),
                Value::Bool(self.rewrite_simulation_ok),
            ),
            (
                "definition_current".to_string(),
                Value::Bool(self.definition_current),
            ),
            (
                "registered_exe_path".to_string(),
                Value::Str(self.registered_exe_path.clone()),
            ),
            (
                "hooks_file_invalid".to_string(),
                Value::Bool(self.hooks_file_invalid),
            ),
            ("ok".to_string(), Value::Bool(self.ok())),
        ])
        .to_compact()
    }
}

fn event_termlink_entry<'a>(root: &'a Value, event: &str) -> Option<&'a Value> {
    root.get("hooks")
        .and_then(|hooks| hooks.get(event))
        .and_then(Value::as_array)
        .and_then(|entries| entries.iter().find(|entry| is_termlink_entry(entry)))
}

/// Extract the exe path from a generated hook command of the
/// form `& '<exe>' hook pre ...` (single quotes doubled).
fn exe_from_hook_command(command: &str) -> String {
    let Some(rest) = command.trim_start().strip_prefix("& '") else {
        return String::new();
    };
    let mut out = String::new();
    let mut chars = rest.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\'' {
            if chars.peek() == Some(&'\'') {
                chars.next();
                out.push('\'');
            } else {
                return out;
            }
        } else {
            out.push(ch);
        }
    }
    String::new()
}

fn registered_exe_path(root: &Value) -> String {
    event_termlink_entry(root, "PreToolUse")
        .and_then(|entry| entry.get("hooks"))
        .and_then(Value::as_array)
        .and_then(|hooks| hooks.first())
        .and_then(|hook| hook.get("command"))
        .and_then(Value::as_str)
        .map(exe_from_hook_command)
        .unwrap_or_default()
}

fn event_has_termlink(root: &Value, event: &str) -> bool {
    root.get("hooks")
        .and_then(|hooks| hooks.get(event))
        .and_then(Value::as_array)
        .map(|entries| entries.iter().any(is_termlink_entry))
        .unwrap_or(false)
}

/// Definition-level self-check. Does not prove Codex trust or
/// real-path firing; those need the user's `/hooks` trust step.
pub fn check(hooks_file: &Path, options: &RegistrationOptions) -> CheckReport {
    let loaded = load_hooks_file(hooks_file);
    let hooks_file_invalid = loaded.is_err();
    let root = loaded.unwrap_or(Value::Object(vec![]));
    let simulation = {
        let payload = parse(
            r#"{"session_id":"check","cwd":"C:\\check","tool_name":"Bash","tool_use_id":"check-1","tool_input":{"command":"Write-Output 'check'"}}"#,
        )
        .unwrap_or(Value::Null);
        let hook_options = HookOptions {
            exe_path: options.exe_path.clone(),
            project_id: options.project_id.clone(),
            project_root: None,
            data_dir: options.data_dir.clone(),
            record_body: options.record_body,
        };
        pre_response(&payload, &hook_options)
            .and_then(|response| {
                response
                    .get("hookSpecificOutput")
                    .and_then(|o| o.get("updatedInput"))
                    .and_then(|u| u.get("command"))
                    .and_then(Value::as_str)
                    .map(|command| {
                        command.contains("proxy --execution-id")
                            && command.ends_with("; exit $LASTEXITCODE")
                    })
            })
            .unwrap_or(false)
    };
    let definition_current = event_termlink_entry(&root, "PreToolUse")
        == Some(&entry("pre", PRE_STATUS, options))
        && event_termlink_entry(&root, "PostToolUse") == Some(&entry("post", POST_STATUS, options));
    CheckReport {
        hooks_file_exists: hooks_file.exists(),
        pre_registered: event_has_termlink(&root, "PreToolUse"),
        post_registered: event_has_termlink(&root, "PostToolUse"),
        exe_exists: options.exe_path.exists(),
        rewrite_simulation_ok: simulation,
        definition_current,
        registered_exe_path: registered_exe_path(&root),
        hooks_file_invalid,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn options() -> RegistrationOptions {
        RegistrationOptions {
            exe_path: PathBuf::from("C:\\TermLink\\termlink.exe"),
            project_id: "proj-1".to_string(),
            project_root: Some(PathBuf::from("C:\\work\\proj")),
            data_dir: Some(PathBuf::from("C:\\TermLink\\data")),
            record_body: true,
        }
    }

    fn temp_file(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("termlink-m5-reg-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("hooks.json")
    }

    #[test]
    fn registration_is_deterministic_and_idempotent() {
        let file = temp_file("deterministic");
        let first = register(&file, &options()).unwrap();
        let second = register(&file, &options()).unwrap();
        assert_eq!(first, second);
        let root = parse(&first).unwrap();
        let pre = root
            .get("hooks")
            .and_then(|h| h.get("PreToolUse"))
            .and_then(Value::as_array)
            .unwrap();
        assert_eq!(pre.len(), 1);
    }

    #[test]
    fn merge_preserves_other_hooks_and_unregister_restores() {
        let file = temp_file("merge");
        let original = "{\n  \"description\": \"mine\",\n  \"hooks\": {\n    \"PreToolUse\": [\n      {\n        \"matcher\": \"Bash\",\n        \"hooks\": [\n          {\n            \"type\": \"command\",\n            \"command\": \"other-tool check\",\n            \"timeout\": 5\n          }\n        ]\n      }\n    ],\n    \"SessionStart\": [\n      {\n        \"hooks\": [\n          {\n            \"type\": \"command\",\n            \"command\": \"other-tool start\"\n          }\n        ]\n      }\n    ]\n  }\n}\n";
        std::fs::write(&file, original).unwrap();
        register(&file, &options()).unwrap();
        let merged = std::fs::read_to_string(&file).unwrap();
        assert!(merged.contains("other-tool check"));
        assert!(merged.contains("other-tool start"));
        assert!(merged.contains(PRE_STATUS));
        assert!(merged.contains(POST_STATUS));
        // Other hook keeps its position before TermLink's entry.
        assert!(merged.find("other-tool check").unwrap() < merged.find(PRE_STATUS).unwrap());

        assert!(unregister(&file).unwrap());
        let restored = std::fs::read_to_string(&file).unwrap();
        assert!(restored.contains("other-tool check"));
        assert!(restored.contains("other-tool start"));
        assert!(!restored.contains(PRE_STATUS));
        assert!(!restored.contains(POST_STATUS));
    }

    #[test]
    fn unregister_deletes_file_when_nothing_remains() {
        let file = temp_file("delete");
        register(&file, &options()).unwrap();
        assert!(file.exists());
        assert!(unregister(&file).unwrap());
        assert!(!file.exists());
        // Second unregister is a no-op.
        assert!(!unregister(&file).unwrap());
    }

    #[test]
    fn invalid_existing_file_is_refused() {
        let file = temp_file("invalid");
        std::fs::write(&file, "{not json").unwrap();
        assert!(register(&file, &options()).is_err());
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "{not json");
    }

    #[test]
    fn check_reports_registration_state() {
        let file = temp_file("check");
        let before = check(&file, &options());
        assert!(!before.ok());
        assert!(before.rewrite_simulation_ok);
        register(&file, &options()).unwrap();
        let after = check(&file, &options());
        assert!(after.pre_registered && after.post_registered);
        // exe path is fictional in this test.
        assert!(!after.exe_exists);
        assert!(after.definition_current);
        assert_eq!(after.registered_exe_path, "C:\\TermLink\\termlink.exe");
        assert!(!after.hooks_file_invalid);
        // A changed exe path is a changed definition: trust must
        // be granted again, and check must say so.
        let mut moved = options();
        moved.exe_path = PathBuf::from("C:\\elsewhere\\termlink.exe");
        let stale = check(&file, &moved);
        assert!(stale.pre_registered);
        assert!(!stale.definition_current);
    }

    #[test]
    fn check_flags_invalid_hooks_file() {
        let file = temp_file("check-invalid");
        std::fs::write(&file, "{not json").unwrap();
        let report = check(&file, &options());
        assert!(report.hooks_file_invalid);
        assert!(!report.pre_registered);
        assert!(!report.ok());
    }
}

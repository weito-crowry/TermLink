//! Per-tab startup scripts (2026-12-26 request; inline
//! bodies added the same day after the GUI turned out to
//! offer path entry only).
//!
//! A human tab may have one startup script registered
//! against its stable tab id. The script runs inside the
//! tab's shell when a new session starts for that tab
//! (tab restart; a brand-new tab has no registration yet
//! because its id derives from its first session, so in
//! practice registration happens on an existing tab and
//! takes effect from the next session start).
//!
//! One tab has exactly one registration, in one of two
//! forms:
//!
//! - Path: a `.ps1` / `.cmd` / `.bat` file on disk.
//! - Inline: the script body itself, typed in the GUI
//!   (or written into the file by hand), with an explicit
//!   PowerShell / batch kind. The body is stored as-is in
//!   the registration file, so a secret written into the
//!   body stays in that file; the GUI says so next to the
//!   input. Bodies are capped at
//!   `MAX_STARTUP_SCRIPT_BODY_BYTES`.
//!
//! Registration routes all land in the same file so they
//! never disagree:
//!
//! - File: `<data_dir>/startup-scripts.jsonl`, one flat
//!   JSON object per line:
//!   `{"kind":"startup_script","tab_id":"human:...","path":"C:\\path\\to\\init.ps1"}`
//!   or, for an inline body,
//!   `{"kind":"startup_script","tab_id":"human:...","script_kind":"powershell","body":"$env:X = '1'\n"}`
//!   (`script_kind` is `powershell` or `batch`.) Lines
//!   starting with `#` are comments and unknown or torn
//!   lines are ignored, so the file is safe to edit by
//!   hand. A later line for the same tab wins, whichever
//!   form it is; a line carrying both `path` and `body`
//!   is invalid and ignored. The path form is unchanged
//!   from the first version, so existing files keep
//!   working; an older build ignores inline lines (the
//!   `path` it requires is absent) instead of misreading
//!   them.
//! - GUI: the tab context menu edits the same file
//!   through `set_startup_script`, which rewrites only
//!   the target tab's lines and preserves every other
//!   line (comments included) verbatim.
//!
//! There is deliberately no IPC method for this: Proxy
//! and MCP connections cannot read or change startup
//! scripts, inline bodies included. Core and the GUI
//! read the file fresh at spawn time and pass the
//! registration to the shell integration through
//! environment variables (`StartupScript::spawn_env`),
//! which executes it after the working-directory /
//! environment restore has been applied and before the
//! first prompt. Closing a tab with the x button deletes
//! its registration, matching the tab restore record;
//! command history and the PSReadLine file keep their
//! existing handling.
//!
//! Execution, same for both forms: PowerShell is
//! dot-sourced into the tab's pwsh session (an inline
//! body as a script block), so environment and directory
//! changes stay in the tab. Batch runs through
//! `cmd.exe /d /c` (an inline body via a temporary
//! `.cmd` file that is deleted afterwards); it inherits
//! the restored directory and environment, but changes
//! it makes do not come back into pwsh. `.sh` is not
//! supported: on Windows it depends on WSL or Git Bash
//! being installed and on which one `sh` resolves to, so
//! TermLink does not guess.

use std::path::{Path, PathBuf};

use crate::json::{decode_object, encode_object, JsonValue};
use crate::store::atomic_write;

/// Startup-script registration file name in the data
/// directory.
pub const STARTUP_SCRIPTS_FILE_NAME: &str = "startup-scripts.jsonl";

/// Largest inline body that may be registered, in UTF-8
/// bytes. The body travels to the shell in an environment
/// variable, and Windows caps the whole environment block
/// (about 32K characters), so the cap leaves room for the
/// rest of the inherited environment. A startup snippet
/// larger than this belongs in a file registered by path.
pub const MAX_STARTUP_SCRIPT_BODY_BYTES: usize = 16 * 1024;

/// How a registered script is executed. For a path it is
/// decided by the extension (case-insensitive); for an
/// inline body the user picks it in the GUI and it is
/// stored as `script_kind` in the file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartupScriptKind {
    /// `.ps1` / inline PowerShell: dot-sourced into the
    /// tab's pwsh session.
    PowerShell,
    /// `.cmd` / `.bat` / inline batch: run via
    /// `cmd.exe /d /c`.
    Batch,
}

impl StartupScriptKind {
    pub fn from_path(path: &str) -> Option<StartupScriptKind> {
        let extension = Path::new(path.trim())
            .extension()
            .map(|ext| ext.to_string_lossy().to_ascii_lowercase())?;
        match extension.as_str() {
            "ps1" => Some(StartupScriptKind::PowerShell),
            "cmd" | "bat" => Some(StartupScriptKind::Batch),
            _ => None,
        }
    }

    /// The `script_kind` value stored in the file and
    /// passed to the shell integration.
    pub fn as_str(&self) -> &'static str {
        match self {
            StartupScriptKind::PowerShell => "powershell",
            StartupScriptKind::Batch => "batch",
        }
    }

    pub fn from_name(name: &str) -> Option<StartupScriptKind> {
        match name {
            "powershell" => Some(StartupScriptKind::PowerShell),
            "batch" => Some(StartupScriptKind::Batch),
            _ => None,
        }
    }

    /// Japanese label for the GUI and the tab header.
    pub fn label(&self) -> &'static str {
        match self {
            StartupScriptKind::PowerShell => "PowerShell",
            StartupScriptKind::Batch => "cmd/bat",
        }
    }
}

/// One tab's startup-script registration: a file path or
/// an inline body, never both.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StartupScript {
    Path(String),
    Inline {
        kind: StartupScriptKind,
        body: String,
    },
}

impl StartupScript {
    pub fn kind(&self) -> Option<StartupScriptKind> {
        match self {
            StartupScript::Path(path) => StartupScriptKind::from_path(path),
            StartupScript::Inline { kind, .. } => Some(*kind),
        }
    }

    /// One-line description for the dialog's current
    /// registration display. An inline body is described
    /// by kind and size only; the body itself is shown in
    /// the edit field, not repeated in a label.
    pub fn describe(&self) -> String {
        match self {
            StartupScript::Path(path) => format!("ファイル {path}"),
            StartupScript::Inline { kind, body } => format!(
                "直接入力（{}、{}行・{}バイト）",
                kind.label(),
                body.lines().count().max(1),
                body.len()
            ),
        }
    }

    /// Environment pairs the spawner (Core, or the GUI in
    /// local fallback) sets for the shell integration.
    /// `TERMLINK_*` names keep the body out of the
    /// environment diff record, and the shell integration
    /// removes the inline variables before running the
    /// body so child processes do not inherit it.
    pub fn spawn_env(&self) -> Vec<(String, String)> {
        match self {
            StartupScript::Path(path) => {
                vec![("TERMLINK_STARTUP_SCRIPT".to_string(), path.clone())]
            }
            StartupScript::Inline { kind, body } => vec![
                (
                    "TERMLINK_STARTUP_SCRIPT_INLINE_KIND".to_string(),
                    kind.as_str().to_string(),
                ),
                ("TERMLINK_STARTUP_SCRIPT_BODY".to_string(), body.clone()),
            ],
        }
    }
}

/// Validate a path the user wants to register. Returns
/// the execution kind, or a Japanese message the GUI can
/// show as-is. Existence is required at registration
/// time so a typo is caught in the dialog; a file that
/// disappears later is reported in the tab at spawn
/// time instead of failing silently.
pub fn validate_startup_script_path(path: &str) -> Result<StartupScriptKind, String> {
    let path = path.trim();
    if path.is_empty() {
        return Err("スクリプトのパスを入力してください".into());
    }
    if path.chars().any(|ch| ch.is_control()) {
        return Err("パスに制御文字が含まれています".into());
    }
    let Some(kind) = StartupScriptKind::from_path(path) else {
        return Err(
            "対応する拡張子は .ps1 / .cmd / .bat です（.sh はWSLやGit Bash依存のため未対応）"
                .into(),
        );
    };
    if !Path::new(path).is_file() {
        return Err("ファイルが見つかりません".into());
    }
    Ok(kind)
}

/// Validate an inline body the user wants to register.
/// Returns a Japanese message the GUI can show as-is.
/// The same rules decide whether a hand-written inline
/// line in the file counts as a registration at all, so
/// an oversized or empty body is never executed.
pub fn validate_startup_script_body(body: &str) -> Result<(), String> {
    if body.trim().is_empty() {
        return Err("スクリプト本文を入力してください".into());
    }
    if body.len() > MAX_STARTUP_SCRIPT_BODY_BYTES {
        return Err(format!(
            "本文が上限を超えています（{}バイト / 上限{}バイト）。大きいスクリプトはファイルに書いてパスで登録してください",
            body.len(),
            MAX_STARTUP_SCRIPT_BODY_BYTES
        ));
    }
    if body
        .chars()
        .any(|ch| ch.is_control() && !matches!(ch, '\n' | '\r' | '\t'))
    {
        return Err("本文に制御文字が含まれています".into());
    }
    Ok(())
}

/// Registration file path inside the data directory.
pub fn startup_scripts_path(data_dir: &Path) -> PathBuf {
    data_dir.join(STARTUP_SCRIPTS_FILE_NAME)
}

/// Parse one registration line. Comments (`#...`), blank
/// lines, unknown kinds and torn lines yield `None`, as
/// do lines that carry both forms or an invalid body.
fn parse_line(line: &str) -> Option<(String, StartupScript)> {
    let line = line.trim();
    if line.is_empty() || line.starts_with('#') {
        return None;
    }
    let object = decode_object(line).ok()?;
    if object.get("kind").and_then(|value| value.as_str()) != Some("startup_script") {
        return None;
    }
    let tab_id = object
        .get("tab_id")
        .and_then(|value| value.as_str())
        .unwrap_or("")
        .to_string();
    if tab_id.is_empty() {
        return None;
    }
    let path = object.get("path").and_then(|value| value.as_str());
    let body = object.get("body").and_then(|value| value.as_str());
    match (path, body) {
        (Some(path), None) => {
            let path = path.trim().to_string();
            if path.is_empty() || path.chars().any(|ch| ch.is_control()) {
                return None;
            }
            Some((tab_id, StartupScript::Path(path)))
        }
        (None, Some(body)) => {
            let kind = object
                .get("script_kind")
                .and_then(|value| value.as_str())
                .and_then(StartupScriptKind::from_name)?;
            validate_startup_script_body(body).ok()?;
            Some((
                tab_id,
                StartupScript::Inline {
                    kind,
                    body: body.to_string(),
                },
            ))
        }
        // Both forms at once, or neither: not a
        // registration. The two forms are exclusive.
        _ => None,
    }
}

/// The tab a line belongs to, for rewrite purposes.
/// Broader than `parse_line`: a line that names this tab
/// and carries a `path` or `body` string is that tab's
/// registration line even when the registration itself
/// is invalid (oversized body, both forms), so clearing
/// or closing the tab removes the stored body instead of
/// leaving it in the file. Comments and other kinds of
/// lines are never claimed.
fn line_tab_id(line: &str) -> Option<String> {
    let line = line.trim();
    if line.is_empty() || line.starts_with('#') {
        return None;
    }
    let object = decode_object(line).ok()?;
    if object.get("kind").and_then(|value| value.as_str()) != Some("startup_script") {
        return None;
    }
    let tab_id = object
        .get("tab_id")
        .and_then(|value| value.as_str())
        .unwrap_or("");
    if tab_id.is_empty() {
        return None;
    }
    let carries = object
        .get("path")
        .and_then(|value| value.as_str())
        .is_some()
        || object
            .get("body")
            .and_then(|value| value.as_str())
            .is_some();
    carries.then(|| tab_id.to_string())
}

/// All registrations in file order. A later line for the
/// same tab wins over an earlier one, whichever form
/// each line is.
pub fn parse_startup_scripts(text: &str) -> Vec<(String, StartupScript)> {
    let mut entries: Vec<(String, StartupScript)> = Vec::new();
    for line in text.lines() {
        if let Some((tab_id, script)) = parse_line(line) {
            entries.retain(|(existing, _)| existing != &tab_id);
            entries.push((tab_id, script));
        }
    }
    entries
}

/// The script registered for one tab, if any. Read fresh
/// at spawn time so hand edits take effect on the next
/// session start without restarting anything.
pub fn startup_script_for(data_dir: &Path, tab_id: &str) -> Option<StartupScript> {
    let text = std::fs::read_to_string(startup_scripts_path(data_dir)).ok()?;
    parse_startup_scripts(&text)
        .into_iter()
        .find(|(existing, _)| existing == tab_id)
        .map(|(_, script)| script)
}

/// Register (`Some(script)`) or clear (`None`) one tab's
/// startup script. Registering replaces whichever form
/// was there before; the two forms never coexist. Only
/// that tab's lines are rewritten; comments and other
/// tabs' lines are preserved verbatim, so hand edits and
/// GUI edits coexist. Clearing a tab with no registration
/// does not create the file.
pub fn set_startup_script(
    data_dir: &Path,
    tab_id: &str,
    script: Option<&StartupScript>,
) -> std::io::Result<()> {
    let file = startup_scripts_path(data_dir);
    let existing = std::fs::read_to_string(&file).unwrap_or_default();
    let mut lines: Vec<String> = Vec::new();
    let mut removed = false;
    for line in existing.lines() {
        if line_tab_id(line).as_deref() == Some(tab_id) {
            removed = true;
            continue;
        }
        lines.push(line.to_string());
    }
    if script.is_none() && !removed {
        return Ok(());
    }
    if let Some(script) = script {
        let line = match script {
            StartupScript::Path(path) => encode_object(&[
                ("kind", JsonValue::Str("startup_script".into())),
                ("tab_id", JsonValue::Str(tab_id.to_string())),
                ("path", JsonValue::Str(path.trim().to_string())),
            ]),
            StartupScript::Inline { kind, body } => encode_object(&[
                ("kind", JsonValue::Str("startup_script".into())),
                ("tab_id", JsonValue::Str(tab_id.to_string())),
                ("script_kind", JsonValue::Str(kind.as_str().into())),
                ("body", JsonValue::Str(body.clone())),
            ]),
        };
        lines.push(line);
    }
    let mut text = lines.join("\n");
    if !text.is_empty() {
        text.push('\n');
    }
    atomic_write(&file, text.as_bytes())
}

/// Forget a closed tab's registration. Missing file or
/// registration is not an error.
pub fn delete_startup_script(data_dir: &Path, tab_id: &str) {
    let _ = set_startup_script(data_dir, tab_id, None);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "termlink-startup-script-{tag}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn path_script(path: &str) -> StartupScript {
        StartupScript::Path(path.to_string())
    }

    fn inline_script(kind: StartupScriptKind, body: &str) -> StartupScript {
        StartupScript::Inline {
            kind,
            body: body.to_string(),
        }
    }

    #[test]
    fn kind_decided_by_extension_case_insensitively() {
        assert_eq!(
            StartupScriptKind::from_path("C:\\init.PS1"),
            Some(StartupScriptKind::PowerShell)
        );
        assert_eq!(
            StartupScriptKind::from_path("C:\\init.cmd"),
            Some(StartupScriptKind::Batch)
        );
        assert_eq!(
            StartupScriptKind::from_path("C:\\init.BAT"),
            Some(StartupScriptKind::Batch)
        );
        assert_eq!(StartupScriptKind::from_path("C:\\init.sh"), None);
        assert_eq!(StartupScriptKind::from_path("C:\\init"), None);
        assert_eq!(StartupScriptKind::from_path(""), None);
        assert_eq!(
            StartupScriptKind::from_name("powershell"),
            Some(StartupScriptKind::PowerShell)
        );
        assert_eq!(
            StartupScriptKind::from_name("batch"),
            Some(StartupScriptKind::Batch)
        );
        assert_eq!(StartupScriptKind::from_name("sh"), None);
    }

    #[test]
    fn validation_requires_supported_existing_file() {
        let dir = temp_dir("validate");
        let script = dir.join("init.ps1");
        std::fs::write(&script, "$env:TL_X = '1'\n").unwrap();
        let script_text = script.to_string_lossy().to_string();
        assert_eq!(
            validate_startup_script_path(&script_text),
            Ok(StartupScriptKind::PowerShell)
        );
        assert!(validate_startup_script_path("").is_err());
        assert!(validate_startup_script_path("C:\\no\\such\\init.ps1").is_err());
        let shell = dir.join("init.sh");
        std::fs::write(&shell, "echo hi\n").unwrap();
        assert!(validate_startup_script_path(&shell.to_string_lossy()).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn body_validation_empty_oversized_and_control() {
        assert!(validate_startup_script_body("$env:TL_X = '1'\n").is_ok());
        assert!(validate_startup_script_body("@echo off\r\nset TL_X=1\t\r\n").is_ok());
        assert!(validate_startup_script_body("").is_err());
        assert!(validate_startup_script_body("  \n\t\n").is_err());
        let at_limit = "a".repeat(MAX_STARTUP_SCRIPT_BODY_BYTES);
        assert!(validate_startup_script_body(&at_limit).is_ok());
        let over_limit = "a".repeat(MAX_STARTUP_SCRIPT_BODY_BYTES + 1);
        let message = validate_startup_script_body(&over_limit).unwrap_err();
        assert!(message.contains("上限"), "{message}");
        assert!(validate_startup_script_body("echo \u{0007}").is_err());
        assert!(validate_startup_script_body("echo \u{0000}").is_err());
    }

    #[test]
    fn file_format_comments_unknown_lines_and_last_wins() {
        // The path form exactly as the first version wrote
        // it; existing files must keep parsing.
        let text = "\
# hand-written comment
{\"kind\":\"startup_script\",\"tab_id\":\"human:a\",\"path\":\"C:\\\\old.ps1\"}
{\"kind\":\"something_else\",\"tab_id\":\"human:a\",\"path\":\"C:\\\\ignored.ps1\"}
not json at all
{\"kind\":\"startup_script\",\"tab_id\":\"human:b\",\"path\":\"C:\\\\b.cmd\"}
{\"kind\":\"startup_script\",\"tab_id\":\"human:a\",\"path\":\"C:\\\\new.ps1\"}
{\"kind\":\"startup_script\",\"tab_id\":\"\",\"path\":\"C:\\\\no-tab.ps1\"}
{\"kind\":\"startup_script\",\"tab_id\":\"human:c\",\"path\":\"\"}
";
        let entries = parse_startup_scripts(text);
        assert_eq!(
            entries,
            vec![
                ("human:b".to_string(), path_script("C:\\b.cmd")),
                ("human:a".to_string(), path_script("C:\\new.ps1")),
            ]
        );
    }

    #[test]
    fn inline_format_parses_and_last_wins_across_forms() {
        let text = "\
{\"kind\":\"startup_script\",\"tab_id\":\"human:a\",\"path\":\"C:\\\\a.ps1\"}
{\"kind\":\"startup_script\",\"tab_id\":\"human:a\",\"script_kind\":\"powershell\",\"body\":\"$env:TL_X = '1'\\nSet-Location C:\\\\work\\n\"}
{\"kind\":\"startup_script\",\"tab_id\":\"human:b\",\"script_kind\":\"batch\",\"body\":\"@echo off\\r\\nset TL_Y=2\\r\\n\"}
{\"kind\":\"startup_script\",\"tab_id\":\"human:b\",\"path\":\"C:\\\\b.cmd\"}
{\"kind\":\"startup_script\",\"tab_id\":\"human:c\",\"script_kind\":\"sh\",\"body\":\"echo hi\"}
{\"kind\":\"startup_script\",\"tab_id\":\"human:d\",\"body\":\"echo hi\"}
{\"kind\":\"startup_script\",\"tab_id\":\"human:e\",\"path\":\"C:\\\\e.ps1\",\"script_kind\":\"powershell\",\"body\":\"echo both\"}
{\"kind\":\"startup_script\",\"tab_id\":\"human:f\",\"script_kind\":\"powershell\",\"body\":\"  \\n\"}
";
        let entries = parse_startup_scripts(text);
        assert_eq!(
            entries,
            vec![
                (
                    "human:a".to_string(),
                    inline_script(
                        StartupScriptKind::PowerShell,
                        "$env:TL_X = '1'\nSet-Location C:\\work\n"
                    )
                ),
                ("human:b".to_string(), path_script("C:\\b.cmd")),
            ]
        );
    }

    #[test]
    fn oversized_inline_line_is_not_a_registration() {
        let body = "a".repeat(MAX_STARTUP_SCRIPT_BODY_BYTES + 1);
        let line = encode_object(&[
            ("kind", JsonValue::Str("startup_script".into())),
            ("tab_id", JsonValue::Str("human:a".into())),
            ("script_kind", JsonValue::Str("powershell".into())),
            ("body", JsonValue::Str(body)),
        ]);
        assert!(parse_startup_scripts(&line).is_empty());
    }

    #[test]
    fn set_preserves_other_lines_and_clear_removes_only_target() {
        let dir = temp_dir("set");
        // Hand-edited file with a comment and another tab.
        std::fs::write(
            startup_scripts_path(&dir),
            "# my registrations\n\
             {\"kind\":\"startup_script\",\"tab_id\":\"human:other\",\"path\":\"C:\\\\other.ps1\"}\n",
        )
        .unwrap();
        set_startup_script(&dir, "human:a", Some(&path_script("C:\\a.ps1"))).unwrap();
        assert_eq!(
            startup_script_for(&dir, "human:a"),
            Some(path_script("C:\\a.ps1"))
        );
        assert_eq!(
            startup_script_for(&dir, "human:other"),
            Some(path_script("C:\\other.ps1"))
        );
        let text = std::fs::read_to_string(startup_scripts_path(&dir)).unwrap();
        assert!(text.contains("# my registrations"), "{text}");

        // Re-registering replaces, never duplicates.
        set_startup_script(&dir, "human:a", Some(&path_script("C:\\a2.cmd"))).unwrap();
        assert_eq!(
            startup_script_for(&dir, "human:a"),
            Some(path_script("C:\\a2.cmd"))
        );
        let text = std::fs::read_to_string(startup_scripts_path(&dir)).unwrap();
        assert_eq!(text.matches("human:a").count(), 1, "{text}");

        // Clearing removes only the target; the comment and
        // the other tab survive.
        set_startup_script(&dir, "human:a", None).unwrap();
        assert!(startup_script_for(&dir, "human:a").is_none());
        assert_eq!(
            startup_script_for(&dir, "human:other"),
            Some(path_script("C:\\other.ps1"))
        );
        let text = std::fs::read_to_string(startup_scripts_path(&dir)).unwrap();
        assert!(text.contains("# my registrations"), "{text}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn inline_round_trips_and_replaces_path_and_back() {
        let dir = temp_dir("inline-set");
        std::fs::write(
            startup_scripts_path(&dir),
            "# keep me\n\
             {\"kind\":\"startup_script\",\"tab_id\":\"human:other\",\"script_kind\":\"batch\",\"body\":\"echo other\"}\n",
        )
        .unwrap();
        // Japanese, quotes and newlines survive the file.
        let body = "$env:TL_X = '日本語 \"quoted\"'\nSet-Location 'C:\\作業'\n";
        set_startup_script(
            &dir,
            "human:a",
            Some(&inline_script(StartupScriptKind::PowerShell, body)),
        )
        .unwrap();
        assert_eq!(
            startup_script_for(&dir, "human:a"),
            Some(inline_script(StartupScriptKind::PowerShell, body))
        );
        let text = std::fs::read_to_string(startup_scripts_path(&dir)).unwrap();
        assert!(text.contains("# keep me"), "{text}");
        assert_eq!(
            startup_script_for(&dir, "human:other"),
            Some(inline_script(StartupScriptKind::Batch, "echo other"))
        );

        // Switching to a path replaces the inline body;
        // nothing of the body stays in the file.
        set_startup_script(&dir, "human:a", Some(&path_script("C:\\a.ps1"))).unwrap();
        assert_eq!(
            startup_script_for(&dir, "human:a"),
            Some(path_script("C:\\a.ps1"))
        );
        let text = std::fs::read_to_string(startup_scripts_path(&dir)).unwrap();
        assert!(!text.contains("日本語"), "{text}");
        assert_eq!(text.matches("human:a").count(), 1, "{text}");

        // And back to inline, then clear removes it.
        set_startup_script(
            &dir,
            "human:a",
            Some(&inline_script(StartupScriptKind::Batch, "set TL_Y=2\r\n")),
        )
        .unwrap();
        assert_eq!(
            startup_script_for(&dir, "human:a"),
            Some(inline_script(StartupScriptKind::Batch, "set TL_Y=2\r\n"))
        );
        delete_startup_script(&dir, "human:a");
        assert!(startup_script_for(&dir, "human:a").is_none());
        let text = std::fs::read_to_string(startup_scripts_path(&dir)).unwrap();
        assert!(!text.contains("TL_Y"), "{text}");
        assert!(text.contains("# keep me"), "{text}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn clear_removes_invalid_inline_line_for_the_tab() {
        // An oversized hand-written body never executes,
        // but clearing (or closing the tab) must still
        // remove the stored body from the file.
        let dir = temp_dir("clear-invalid");
        let body = "a".repeat(MAX_STARTUP_SCRIPT_BODY_BYTES + 1);
        let line = encode_object(&[
            ("kind", JsonValue::Str("startup_script".into())),
            ("tab_id", JsonValue::Str("human:a".into())),
            ("script_kind", JsonValue::Str("powershell".into())),
            ("body", JsonValue::Str(body)),
        ]);
        std::fs::write(
            startup_scripts_path(&dir),
            format!("# keep\n{line}\n{{\"kind\":\"startup_script\",\"tab_id\":\"human:other\",\"path\":\"C:\\\\o.ps1\"}}\n"),
        )
        .unwrap();
        assert!(startup_script_for(&dir, "human:a").is_none());
        delete_startup_script(&dir, "human:a");
        let text = std::fs::read_to_string(startup_scripts_path(&dir)).unwrap();
        assert!(!text.contains("human:a"), "{text}");
        assert!(text.contains("# keep"), "{text}");
        assert!(text.contains("human:other"), "{text}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn clear_without_registration_creates_no_file() {
        let dir = temp_dir("clear");
        delete_startup_script(&dir, "human:missing");
        assert!(!startup_scripts_path(&dir).exists());
        assert!(startup_script_for(&dir, "human:missing").is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn spawn_env_and_describe_never_repeat_the_body() {
        assert_eq!(
            path_script("C:\\a.ps1").spawn_env(),
            vec![(
                "TERMLINK_STARTUP_SCRIPT".to_string(),
                "C:\\a.ps1".to_string()
            )]
        );
        let inline = inline_script(StartupScriptKind::Batch, "set SECRET_LIKE=1\r\necho hi\r\n");
        assert_eq!(
            inline.spawn_env(),
            vec![
                (
                    "TERMLINK_STARTUP_SCRIPT_INLINE_KIND".to_string(),
                    "batch".to_string()
                ),
                (
                    "TERMLINK_STARTUP_SCRIPT_BODY".to_string(),
                    "set SECRET_LIKE=1\r\necho hi\r\n".to_string()
                ),
            ]
        );
        let described = inline.describe();
        assert!(described.contains("直接入力"), "{described}");
        assert!(described.contains("cmd/bat"), "{described}");
        assert!(!described.contains("SECRET_LIKE"), "{described}");
        assert_eq!(path_script("C:\\a.ps1").describe(), "ファイル C:\\a.ps1");
    }
}

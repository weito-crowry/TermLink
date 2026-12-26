//! Per-tab startup scripts (2026-12-26 request).
//!
//! A human tab may have one startup script registered
//! against its stable tab id. The script runs inside the
//! tab's shell when a new session starts for that tab
//! (tab restart; a brand-new tab has no registration yet
//! because its id derives from its first session, so in
//! practice registration happens on an existing tab and
//! takes effect from the next session start).
//!
//! Registration has two equivalent routes, both landing
//! in the same file so they never disagree:
//!
//! - File: `<data_dir>/startup-scripts.jsonl`, one flat
//!   JSON object per line:
//!   `{"kind":"startup_script","tab_id":"human:...","path":"C:\\path\\to\\init.ps1"}`
//!   Lines starting with `#` are comments and unknown or
//!   torn lines are ignored, so the file is safe to edit
//!   by hand. A later line for the same tab wins.
//! - GUI: the tab context menu edits the same file
//!   through `set_startup_script`, which rewrites only
//!   the target tab's lines and preserves every other
//!   line (comments included) verbatim.
//!
//! There is deliberately no IPC method for this: Proxy
//! and MCP connections cannot read or change startup
//! scripts. Core and the GUI read the file fresh at
//! spawn time and pass the path to the shell integration
//! (`TERMLINK_STARTUP_SCRIPT`), which executes it after
//! the working-directory / environment restore has been
//! applied and before the first prompt. Closing a tab
//! with the x button deletes its registration, matching
//! the tab restore record; command history and the
//! PSReadLine file keep their existing handling.
//!
//! Supported scripts: `.ps1` (dot-sourced into the tab's
//! pwsh session, so environment and directory changes
//! stay in the tab) and `.cmd` / `.bat` (run through
//! `cmd.exe /d /c`; the batch inherits the restored
//! directory and environment, but changes it makes do
//! not come back into pwsh). `.sh` is not supported:
//! on Windows it depends on WSL or Git Bash being
//! installed and on which one `sh` resolves to, so
//! TermLink does not guess.

use std::path::{Path, PathBuf};

use crate::json::{decode_object, encode_object, JsonValue};
use crate::store::atomic_write;

/// Startup-script registration file name in the data
/// directory.
pub const STARTUP_SCRIPTS_FILE_NAME: &str = "startup-scripts.jsonl";

/// How a registered script is executed, decided by its
/// extension (case-insensitive).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartupScriptKind {
    /// `.ps1`: dot-sourced into the tab's pwsh session.
    PowerShell,
    /// `.cmd` / `.bat`: run via `cmd.exe /d /c`.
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

/// Registration file path inside the data directory.
pub fn startup_scripts_path(data_dir: &Path) -> PathBuf {
    data_dir.join(STARTUP_SCRIPTS_FILE_NAME)
}

/// Parse one registration line. Comments (`#...`), blank
/// lines, unknown kinds and torn lines yield `None`.
fn parse_line(line: &str) -> Option<(String, String)> {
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
    let path = object
        .get("path")
        .and_then(|value| value.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    if tab_id.is_empty() || path.is_empty() || path.chars().any(|ch| ch.is_control()) {
        return None;
    }
    Some((tab_id, path))
}

/// All registrations in file order. A later line for the
/// same tab wins over an earlier one.
pub fn parse_startup_scripts(text: &str) -> Vec<(String, String)> {
    let mut entries: Vec<(String, String)> = Vec::new();
    for line in text.lines() {
        if let Some((tab_id, path)) = parse_line(line) {
            entries.retain(|(existing, _)| existing != &tab_id);
            entries.push((tab_id, path));
        }
    }
    entries
}

/// The script registered for one tab, if any. Read fresh
/// at spawn time so hand edits take effect on the next
/// session start without restarting anything.
pub fn startup_script_for(data_dir: &Path, tab_id: &str) -> Option<String> {
    let text = std::fs::read_to_string(startup_scripts_path(data_dir)).ok()?;
    parse_startup_scripts(&text)
        .into_iter()
        .find(|(existing, _)| existing == tab_id)
        .map(|(_, path)| path)
}

/// Register (`Some(path)`) or clear (`None`) one tab's
/// startup script. Only that tab's lines are rewritten;
/// comments and other tabs' lines are preserved
/// verbatim, so hand edits and GUI edits coexist.
/// Clearing a tab with no registration does not create
/// the file.
pub fn set_startup_script(
    data_dir: &Path,
    tab_id: &str,
    path: Option<&str>,
) -> std::io::Result<()> {
    let file = startup_scripts_path(data_dir);
    let existing = std::fs::read_to_string(&file).unwrap_or_default();
    let mut lines: Vec<String> = Vec::new();
    let mut removed = false;
    for line in existing.lines() {
        if let Some((existing_tab, _)) = parse_line(line) {
            if existing_tab == tab_id {
                removed = true;
                continue;
            }
        }
        lines.push(line.to_string());
    }
    if path.is_none() && !removed {
        return Ok(());
    }
    if let Some(path) = path {
        lines.push(encode_object(&[
            ("kind", JsonValue::Str("startup_script".into())),
            ("tab_id", JsonValue::Str(tab_id.to_string())),
            ("path", JsonValue::Str(path.trim().to_string())),
        ]));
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
    fn file_format_comments_unknown_lines_and_last_wins() {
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
                ("human:b".to_string(), "C:\\b.cmd".to_string()),
                ("human:a".to_string(), "C:\\new.ps1".to_string()),
            ]
        );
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
        set_startup_script(&dir, "human:a", Some("C:\\a.ps1")).unwrap();
        assert_eq!(
            startup_script_for(&dir, "human:a").as_deref(),
            Some("C:\\a.ps1")
        );
        assert_eq!(
            startup_script_for(&dir, "human:other").as_deref(),
            Some("C:\\other.ps1")
        );
        let text = std::fs::read_to_string(startup_scripts_path(&dir)).unwrap();
        assert!(text.contains("# my registrations"), "{text}");

        // Re-registering replaces, never duplicates.
        set_startup_script(&dir, "human:a", Some("C:\\a2.cmd")).unwrap();
        assert_eq!(
            startup_script_for(&dir, "human:a").as_deref(),
            Some("C:\\a2.cmd")
        );
        let text = std::fs::read_to_string(startup_scripts_path(&dir)).unwrap();
        assert_eq!(text.matches("human:a").count(), 1, "{text}");

        // Clearing removes only the target; the comment and
        // the other tab survive.
        set_startup_script(&dir, "human:a", None).unwrap();
        assert!(startup_script_for(&dir, "human:a").is_none());
        assert_eq!(
            startup_script_for(&dir, "human:other").as_deref(),
            Some("C:\\other.ps1")
        );
        let text = std::fs::read_to_string(startup_scripts_path(&dir)).unwrap();
        assert!(text.contains("# my registrations"), "{text}");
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
}

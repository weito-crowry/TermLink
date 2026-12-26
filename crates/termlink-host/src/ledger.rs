//! Session ledger: the unified human/Codex session registry
//! (design v2.1 section 5.1), persisted by Core as the single
//! writer on top of the M1 data foundation.
//!
//! The ledger file is JSONL of flat objects, rewritten atomically
//! on change. On Core start, sessions still marked running belong
//! to a previous Core that died; they are restored as
//! `exited_unrecorded` for display instead of pretending to live
//! (experiment X3).

use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use termlink_core::json::{decode_object, encode_object, JsonValue};
use termlink_core::store::atomic_write;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionKind {
    Human,
    Codex,
}

impl SessionKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            SessionKind::Human => "human",
            SessionKind::Codex => "codex",
        }
    }

    pub fn parse(text: &str) -> Option<SessionKind> {
        match text {
            "human" => Some(SessionKind::Human),
            "codex" => Some(SessionKind::Codex),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionState {
    Running,
    Exited,
    Interrupted,
    ExitedUnrecorded,
}

impl SessionState {
    pub fn as_str(&self) -> &'static str {
        match self {
            SessionState::Running => "running",
            SessionState::Exited => "exited",
            SessionState::Interrupted => "interrupted",
            SessionState::ExitedUnrecorded => "exited_unrecorded",
        }
    }

    pub fn parse(text: &str) -> Option<SessionState> {
        match text {
            "running" => Some(SessionState::Running),
            "exited" => Some(SessionState::Exited),
            "interrupted" => Some(SessionState::Interrupted),
            "exited_unrecorded" => Some(SessionState::ExitedUnrecorded),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionRecord {
    pub session_id: String,
    pub kind: SessionKind,
    pub project_id: String,
    pub state: SessionState,
    pub cwd: String,
    /// Codex command line; empty for human sessions. The rewritten
    /// form is kept separately so the GUI can show the
    /// original/rewritten correspondence (P0-09 follow-up).
    pub command: String,
    pub rewritten_command: String,
    pub execution_id: String,
    /// Codex thread identity for automatic-tab aggregation
    /// (design section 5.1). Empty for human sessions and when
    /// the Proxy could not determine it.
    pub codex_thread_id: String,
    pub created_ms: i64,
    pub finished_ms: i64,
    pub exit_code: Option<i64>,
    /// Input lease owner: "human" or "codex" (design section 5.3).
    /// Lease transitions themselves are N4; the field lives here so
    /// the ledger shape is stable.
    pub lease_owner: String,
    /// True for Codex TTY-inherited executions (M6): registered
    /// with Core for the automatic tab and interrupt, but output
    /// goes straight to the terminal and lease input cannot be
    /// injected through the inherited stdio.
    pub tty: bool,
    /// User-chosen tab title (rename). Empty means the default
    /// title for the kind. Stored per session; Codex groups
    /// share the title across their sessions (see tabs.rs).
    pub title: String,
    /// Stable tab identity for human tabs. A restarted tab gets
    /// a new session but keeps this id, so the tab name, history
    /// linkage and GUI identity survive Core restarts. Empty on
    /// records written before tab restart existed (and on Codex
    /// records, whose tab id derives from project/thread).
    pub tab_id: String,
    /// Human shell is sitting at its prompt waiting for the
    /// next command, as reported by shell integration
    /// (prompt wrapper vs command-accept handler). Live
    /// state only: Core updates it in memory and broadcasts
    /// changes; a persisted true is meaningless after a Core
    /// restart because running records restore as
    /// exited_unrecorded. Always false for Codex records.
    pub awaiting_input: bool,
}

impl SessionRecord {
    pub fn to_line(&self) -> String {
        encode_object(&[
            ("session_id", JsonValue::Str(self.session_id.clone())),
            ("kind", JsonValue::Str(self.kind.as_str().into())),
            ("project_id", JsonValue::Str(self.project_id.clone())),
            ("state", JsonValue::Str(self.state.as_str().into())),
            ("cwd", JsonValue::Str(self.cwd.clone())),
            ("command", JsonValue::Str(self.command.clone())),
            (
                "rewritten_command",
                JsonValue::Str(self.rewritten_command.clone()),
            ),
            ("execution_id", JsonValue::Str(self.execution_id.clone())),
            (
                "codex_thread_id",
                JsonValue::Str(self.codex_thread_id.clone()),
            ),
            ("created_ms", JsonValue::Int(self.created_ms)),
            ("finished_ms", JsonValue::Int(self.finished_ms)),
            (
                "exit_code",
                self.exit_code
                    .map(JsonValue::Int)
                    .unwrap_or(JsonValue::Null),
            ),
            ("lease_owner", JsonValue::Str(self.lease_owner.clone())),
            ("tty", JsonValue::Bool(self.tty)),
            ("title", JsonValue::Str(self.title.clone())),
            ("tab_id", JsonValue::Str(self.tab_id.clone())),
            ("awaiting_input", JsonValue::Bool(self.awaiting_input)),
        ])
    }

    pub fn from_line(line: &str) -> Option<SessionRecord> {
        let object = decode_object(line).ok()?;
        let get_str = |key: &str| {
            object
                .get(key)
                .and_then(|value| value.as_str())
                .unwrap_or("")
                .to_string()
        };
        let get_int = |key: &str| {
            object
                .get(key)
                .and_then(|value| value.as_int())
                .unwrap_or(0)
        };
        Some(SessionRecord {
            session_id: get_str("session_id"),
            kind: SessionKind::parse(&get_str("kind"))?,
            project_id: get_str("project_id"),
            state: SessionState::parse(&get_str("state"))?,
            cwd: get_str("cwd"),
            command: get_str("command"),
            rewritten_command: get_str("rewritten_command"),
            execution_id: get_str("execution_id"),
            codex_thread_id: get_str("codex_thread_id"),
            created_ms: get_int("created_ms"),
            finished_ms: get_int("finished_ms"),
            exit_code: object.get("exit_code").and_then(|value| value.as_int()),
            lease_owner: get_str("lease_owner"),
            tty: matches!(object.get("tty"), Some(JsonValue::Bool(true))),
            title: get_str("title"),
            tab_id: get_str("tab_id"),
            awaiting_input: matches!(object.get("awaiting_input"), Some(JsonValue::Bool(true))),
        })
    }
}

pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0)
}

/// Persisted ledger under the data directory. Core is the single
/// writer; a missing or corrupt file degrades to an empty ledger
/// rather than blocking startup.
#[derive(Debug, Clone)]
pub struct Ledger {
    path: Option<PathBuf>,
    pub records: Vec<SessionRecord>,
}

impl Ledger {
    pub fn load(data_dir: Option<&std::path::Path>) -> Ledger {
        let path = data_dir.map(|dir| dir.join("core").join("sessions.jsonl"));
        let mut records = Vec::new();
        if let Some(path) = &path {
            if let Ok(text) = std::fs::read_to_string(path) {
                for line in text.lines() {
                    if line.trim().is_empty() {
                        continue;
                    }
                    if let Some(mut record) = SessionRecord::from_line(line) {
                        if record.state == SessionState::Running {
                            // Previous Core died with this session
                            // open; restore for display only.
                            record.state = SessionState::ExitedUnrecorded;
                        }
                        records.push(record);
                    }
                }
            }
        }
        Ledger { path, records }
    }

    pub fn save(&self) {
        if let Some(path) = &self.path {
            let mut text = String::new();
            for record in &self.records {
                text.push_str(&record.to_line());
                text.push('\n');
            }
            // Ledger persistence failure must not kill sessions;
            // the in-memory registry stays authoritative.
            let _ = atomic_write(path, text.as_bytes());
        }
    }

    pub fn upsert(&mut self, record: SessionRecord) {
        match self
            .records
            .iter_mut()
            .find(|existing| existing.session_id == record.session_id)
        {
            Some(existing) => *existing = record,
            None => self.records.push(record),
        }
        self.save();
    }

    /// Forget a session entirely (tab closed by the user).
    /// Keeping the record made aggregate_tabs report the human
    /// tab as visible forever, so it revived on every list
    /// refresh/reconnect after being closed with the x button.
    pub fn remove(&mut self, session_id: &str) -> bool {
        let before = self.records.len();
        self.records
            .retain(|record| record.session_id != session_id);
        if self.records.len() != before {
            self.save();
            true
        } else {
            false
        }
    }

    pub fn get_mut(&mut self, session_id: &str) -> Option<&mut SessionRecord> {
        self.records
            .iter_mut()
            .find(|record| record.session_id == session_id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(state: SessionState) -> SessionRecord {
        SessionRecord {
            session_id: "s-1".into(),
            kind: SessionKind::Codex,
            project_id: "proj".into(),
            state,
            cwd: "C:\\work".into(),
            command: "Write-Output '日本語'".into(),
            rewritten_command: "termlink proxy --command ...".into(),
            execution_id: "exec-1".into(),
            codex_thread_id: "thread-1".into(),
            created_ms: 100,
            finished_ms: 0,
            exit_code: None,
            lease_owner: "codex".into(),
            tty: true,
            title: "作業タブ".into(),
            tab_id: "human:s-1".into(),
            awaiting_input: true,
        }
    }

    #[test]
    fn record_line_round_trips() {
        let original = record(SessionState::Running);
        let restored = SessionRecord::from_line(&original.to_line()).unwrap();
        assert_eq!(restored, original);
    }

    #[test]
    fn running_sessions_restore_as_unrecorded() {
        let dir = std::env::temp_dir().join(format!("termlink-ledger-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut ledger = Ledger::load(Some(&dir));
        ledger.upsert(record(SessionState::Running));
        let reloaded = Ledger::load(Some(&dir));
        assert_eq!(reloaded.records.len(), 1);
        assert_eq!(reloaded.records[0].state, SessionState::ExitedUnrecorded);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn remove_forgets_closed_session() {
        let mut ledger = Ledger {
            path: None,
            records: vec![record(SessionState::ExitedUnrecorded)],
        };
        assert!(ledger.remove("s-1"));
        assert!(ledger.records.is_empty());
        assert!(!ledger.remove("s-1"));
    }
}

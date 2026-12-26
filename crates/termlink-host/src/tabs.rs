//! Automatic tab aggregation for Codex sessions (design v2.1
//! section 5.1, review 1788 finding 5).
//!
//! Codex executions register themselves as sessions; turning every
//! short-lived command into its own tab would flood the tab bar
//! and steal attention. Aggregation is therefore a pure function
//! over the ledger:
//!
//! - Human sessions are always their own tab.
//! - Codex sessions group by (project, Codex thread). When the
//!   thread id is unknown they group by project alone.
//! - A group with a running session is always visible; running
//!   sessions are never folded away.
//! - A finished-only group whose latest session was short-lived
//!   is folded into history (counted, not shown as a tab), unless
//!   it is among the most recent finished tabs kept visible.
//! - Session ids listed per tab are capped; the rest are counted
//!   as folded.
//!
//! The GUI (N3) renders these groups and must not move focus when
//! a group appears. Numeric defaults are provisional (not yet
//! finalised with the user) and live in `TabConfig` so M7 settings
//! can expose them later.

use std::collections::BTreeMap;

use termlink_core::json::{decode_object, encode_object, JsonValue};

use crate::ledger::{SessionKind, SessionRecord, SessionState};

#[derive(Debug, Clone, Copy)]
pub struct TabConfig {
    /// Finished sessions shorter than this count as short-lived.
    /// Provisional default: 5 seconds.
    pub short_lived_ms: i64,
    /// Finished-only tabs kept visible, most recent first.
    /// Provisional default: 20.
    pub max_finished_tabs: usize,
    /// Session ids listed per tab; older ones fold into a count.
    /// Provisional default: 50.
    pub max_sessions_per_tab: usize,
}

impl Default for TabConfig {
    fn default() -> Self {
        TabConfig {
            short_lived_ms: 5_000,
            max_finished_tabs: 20,
            max_sessions_per_tab: 50,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TabGroup {
    pub tab_id: String,
    pub kind: SessionKind,
    pub project_id: String,
    pub codex_thread_id: String,
    /// Visible session ids, oldest first, capped by config.
    pub session_ids: Vec<String>,
    pub running_count: usize,
    pub latest_session_id: String,
    /// Sessions folded into history instead of listed.
    pub folded_count: usize,
    /// True when this group should appear as a tab. Folded
    /// finished-only groups are reported with `visible=false` so
    /// the GUI can show a history count without a tab.
    pub visible: bool,
    pub latest_activity_ms: i64,
    /// User-chosen tab title; empty means the default title.
    pub title: String,
}

impl TabGroup {
    pub fn to_line(&self) -> String {
        encode_object(&[
            ("tab_id", JsonValue::Str(self.tab_id.clone())),
            ("kind", JsonValue::Str(self.kind.as_str().into())),
            ("project_id", JsonValue::Str(self.project_id.clone())),
            (
                "codex_thread_id",
                JsonValue::Str(self.codex_thread_id.clone()),
            ),
            ("session_ids", JsonValue::Str(self.session_ids.join(","))),
            ("running_count", JsonValue::Int(self.running_count as i64)),
            (
                "latest_session_id",
                JsonValue::Str(self.latest_session_id.clone()),
            ),
            ("folded_count", JsonValue::Int(self.folded_count as i64)),
            ("visible", JsonValue::Bool(self.visible)),
            (
                "latest_activity_ms",
                JsonValue::Int(self.latest_activity_ms),
            ),
            ("title", JsonValue::Str(self.title.clone())),
        ])
    }
}

impl TabGroup {
    pub fn from_line(line: &str) -> Option<TabGroup> {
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
        let session_ids = get_str("session_ids");
        Some(TabGroup {
            tab_id: get_str("tab_id"),
            kind: SessionKind::parse(&get_str("kind"))?,
            project_id: get_str("project_id"),
            codex_thread_id: get_str("codex_thread_id"),
            session_ids: if session_ids.is_empty() {
                Vec::new()
            } else {
                session_ids.split(',').map(|id| id.to_string()).collect()
            },
            running_count: get_int("running_count").max(0) as usize,
            latest_session_id: get_str("latest_session_id"),
            folded_count: get_int("folded_count").max(0) as usize,
            visible: matches!(object.get("visible"), Some(JsonValue::Bool(true))),
            latest_activity_ms: get_int("latest_activity_ms"),
            title: get_str("title"),
        })
    }
}

fn activity_ms(record: &SessionRecord) -> i64 {
    if record.finished_ms > 0 {
        record.finished_ms
    } else {
        record.created_ms
    }
}

fn is_short_lived(record: &SessionRecord, config: &TabConfig) -> bool {
    record.state != SessionState::Running
        && record.finished_ms > 0
        && record.finished_ms - record.created_ms < config.short_lived_ms
}

/// Aggregate ledger records into tab groups, most recently active
/// first. Pure: the same ledger always yields the same tabs, so
/// GUI reconnects see a stable tab space.
pub fn aggregate_tabs(records: &[SessionRecord], config: &TabConfig) -> Vec<TabGroup> {
    // BTreeMap keeps group iteration deterministic.
    let mut groups: BTreeMap<String, Vec<&SessionRecord>> = BTreeMap::new();
    for record in records {
        let key = match record.kind {
            // Human sessions group by their stable tab id so a
            // restarted tab (new session, same tab) stays one
            // tab. Legacy records without a tab id are their
            // own tab, keyed by session as before.
            SessionKind::Human => tab_id_for(record),
            SessionKind::Codex => {
                if record.codex_thread_id.is_empty() {
                    format!("codex:{}:", record.project_id)
                } else {
                    format!("codex:{}:{}", record.project_id, record.codex_thread_id)
                }
            }
        };
        groups.entry(key).or_default().push(record);
    }

    let mut tabs: Vec<TabGroup> = groups
        .into_iter()
        .map(|(tab_id, mut sessions)| {
            sessions.sort_by_key(|record| record.created_ms);
            let first = sessions[0];
            let latest = sessions
                .iter()
                .max_by_key(|record| activity_ms(record))
                .copied()
                .unwrap_or(first);
            let running_count = sessions
                .iter()
                .filter(|record| record.state == SessionState::Running)
                .count();
            // Running sessions are always listed; finished ones
            // fill the remaining slots from the most recent side.
            let mut listed: Vec<&SessionRecord> = sessions
                .iter()
                .filter(|record| record.state == SessionState::Running)
                .copied()
                .collect();
            let mut finished: Vec<&SessionRecord> = sessions
                .iter()
                .filter(|record| record.state != SessionState::Running)
                .copied()
                .collect();
            finished.sort_by_key(|record| std::cmp::Reverse(activity_ms(record)));
            for record in finished {
                if listed.len() >= config.max_sessions_per_tab {
                    break;
                }
                listed.push(record);
            }
            listed.sort_by_key(|record| record.created_ms);
            let folded_count = sessions.len() - listed.len();
            // Renamed title: the most recently created session
            // carrying one wins, so a new Codex execution in the
            // same thread keeps the group's name even though its
            // own record starts untitled.
            let title = sessions
                .iter()
                .rev()
                .find(|record| !record.title.is_empty())
                .map(|record| record.title.clone())
                .unwrap_or_default();
            TabGroup {
                tab_id,
                kind: first.kind,
                project_id: first.project_id.clone(),
                codex_thread_id: first.codex_thread_id.clone(),
                session_ids: listed
                    .iter()
                    .map(|record| record.session_id.clone())
                    .collect(),
                running_count,
                latest_session_id: latest.session_id.clone(),
                folded_count,
                // Provisional visibility; finished-only short-lived
                // groups are folded below once recency is known.
                visible: true,
                latest_activity_ms: activity_ms(latest),
                title,
            }
        })
        .collect();

    // Fold finished-only short-lived Codex groups beyond the most
    // recent finished tabs. Human tabs and groups with a running
    // or long-lived latest session always stay visible.
    let mut finished_visible = 0usize;
    let mut by_recency: Vec<usize> = (0..tabs.len()).collect();
    by_recency.sort_by_key(|&index| std::cmp::Reverse(tabs[index].latest_activity_ms));
    for index in by_recency {
        let tab = &tabs[index];
        if tab.kind != SessionKind::Codex || tab.running_count > 0 {
            continue;
        }
        let latest_short = records
            .iter()
            .find(|record| record.session_id == tab.latest_session_id)
            .map(|record| is_short_lived(record, config))
            .unwrap_or(false);
        if !latest_short {
            continue;
        }
        finished_visible += 1;
        if finished_visible > config.max_finished_tabs {
            tabs[index].visible = false;
            tabs[index].folded_count += tabs[index].session_ids.len();
            tabs[index].session_ids.clear();
        }
    }

    tabs.sort_by_key(|tab| std::cmp::Reverse(tab.latest_activity_ms));
    tabs
}

/// Tab group id a session belongs to (same keying as
/// `aggregate_tabs`).
pub fn tab_id_for(record: &SessionRecord) -> String {
    match record.kind {
        SessionKind::Human => {
            if record.tab_id.is_empty() {
                format!("human:{}", record.session_id)
            } else {
                record.tab_id.clone()
            }
        }
        SessionKind::Codex => format!("codex:{}:{}", record.project_id, record.codex_thread_id),
    }
}

/// Resolve a tab restart request: the latest human session of
/// the tab, whose project/cwd/title the new session inherits.
/// Restarting is refused while any session of the tab is still
/// running, and for Codex/unknown tabs.
pub fn restart_source(records: &[SessionRecord], tab_id: &str) -> Result<SessionRecord, String> {
    let mut sessions: Vec<&SessionRecord> = records
        .iter()
        .filter(|record| tab_id_for(record) == tab_id)
        .collect();
    if sessions.is_empty() {
        return Err(format!("unknown tab {tab_id}"));
    }
    if sessions
        .iter()
        .any(|record| record.kind != SessionKind::Human)
    {
        return Err("only human tabs can be restarted".into());
    }
    if sessions
        .iter()
        .any(|record| record.state == SessionState::Running)
    {
        return Err("tab is already running".into());
    }
    sessions.sort_by_key(|record| record.created_ms);
    let latest = sessions[sessions.len() - 1];
    // Title may live on an older session of the tab.
    let title = sessions
        .iter()
        .rev()
        .find(|record| !record.title.is_empty())
        .map(|record| record.title.clone())
        .unwrap_or_default();
    let mut source = latest.clone();
    source.title = title;
    Ok(source)
}

/// Apply a user-chosen title to every session in a tab group.
/// An empty title clears the rename back to the default.
/// Returns how many records matched the group.
pub fn apply_tab_title(records: &mut [SessionRecord], tab_id: &str, title: &str) -> usize {
    let mut matched = 0;
    for record in records.iter_mut() {
        if tab_id_for(record) == tab_id {
            record.title = title.to_string();
            matched += 1;
        }
    }
    matched
}

#[cfg(test)]
mod tests {
    use super::*;

    fn codex(id: &str, thread: &str, created: i64, finished: i64) -> SessionRecord {
        SessionRecord {
            session_id: id.into(),
            kind: SessionKind::Codex,
            project_id: "proj".into(),
            state: if finished > 0 {
                SessionState::Exited
            } else {
                SessionState::Running
            },
            cwd: String::new(),
            command: "ls".into(),
            rewritten_command: String::new(),
            execution_id: format!("exec-{id}"),
            codex_thread_id: thread.into(),
            created_ms: created,
            finished_ms: finished,
            exit_code: if finished > 0 { Some(0) } else { None },
            lease_owner: "codex".into(),
            tty: false,
            title: String::new(),
            tab_id: String::new(),
            awaiting_input: false,
        }
    }

    fn human(id: &str, tab_id: &str, created: i64, finished: i64) -> SessionRecord {
        SessionRecord {
            session_id: id.into(),
            kind: SessionKind::Human,
            project_id: "proj".into(),
            state: if finished > 0 {
                SessionState::ExitedUnrecorded
            } else {
                SessionState::Running
            },
            cwd: "C:\\work".into(),
            command: String::new(),
            rewritten_command: String::new(),
            execution_id: String::new(),
            codex_thread_id: String::new(),
            created_ms: created,
            finished_ms: finished,
            exit_code: None,
            lease_owner: "human".into(),
            tty: false,
            title: String::new(),
            tab_id: tab_id.into(),
            awaiting_input: false,
        }
    }

    #[test]
    fn same_thread_aggregates_into_one_tab() {
        let records = vec![
            codex("s1", "t1", 0, 100),
            codex("s2", "t1", 200, 300),
            codex("s3", "t2", 400, 0),
        ];
        let tabs = aggregate_tabs(&records, &TabConfig::default());
        assert_eq!(tabs.len(), 2);
        let t1 = tabs.iter().find(|t| t.codex_thread_id == "t1").unwrap();
        assert_eq!(t1.session_ids, vec!["s1", "s2"]);
        assert!(t1.visible);
        let t2 = tabs.iter().find(|t| t.codex_thread_id == "t2").unwrap();
        assert_eq!(t2.running_count, 1);
    }

    #[test]
    fn short_lived_finished_groups_fold_beyond_cap() {
        let config = TabConfig {
            max_finished_tabs: 2,
            ..TabConfig::default()
        };
        let records: Vec<SessionRecord> = (0..5)
            .map(|i| codex(&format!("s{i}"), &format!("t{i}"), i * 1000, i * 1000 + 100))
            .collect();
        let tabs = aggregate_tabs(&records, &config);
        let visible = tabs.iter().filter(|t| t.visible).count();
        assert_eq!(visible, 2);
        // Most recent stay visible.
        assert!(tabs
            .iter()
            .filter(|t| t.visible)
            .all(|t| t.latest_activity_ms >= 3100));
        assert!(tabs
            .iter()
            .filter(|t| !t.visible)
            .all(|t| t.session_ids.is_empty() && t.folded_count == 1));
    }

    #[test]
    fn running_and_long_lived_never_fold() {
        let config = TabConfig {
            max_finished_tabs: 0,
            ..TabConfig::default()
        };
        let records = vec![
            codex("run", "t1", 0, 0),
            codex("long", "t2", 0, 60_000),
            codex("short", "t3", 0, 100),
        ];
        let tabs = aggregate_tabs(&records, &config);
        let by_thread = |thread: &str| {
            tabs.iter()
                .find(|t| t.codex_thread_id == thread)
                .unwrap()
                .visible
        };
        assert!(by_thread("t1"));
        assert!(by_thread("t2"));
        assert!(!by_thread("t3"));
    }

    #[test]
    fn session_listing_is_capped_with_folded_count() {
        let config = TabConfig {
            max_sessions_per_tab: 3,
            ..TabConfig::default()
        };
        let records: Vec<SessionRecord> = (0..6)
            .map(|i| codex(&format!("s{i}"), "t1", i * 10_000, i * 10_000 + 9_000))
            .collect();
        let tabs = aggregate_tabs(&records, &config);
        assert_eq!(tabs.len(), 1);
        assert_eq!(tabs[0].session_ids.len(), 3);
        assert_eq!(tabs[0].folded_count, 3);
        // Most recent finished sessions are the listed ones.
        assert_eq!(tabs[0].session_ids, vec!["s3", "s4", "s5"]);
    }

    #[test]
    fn rename_applies_to_group_and_survives_new_session() {
        let mut records = vec![codex("s1", "t1", 0, 100), codex("s2", "t1", 200, 300)];
        assert_eq!(apply_tab_title(&mut records, "codex:proj:t1", "調査"), 2);
        let tabs = aggregate_tabs(&records, &TabConfig::default());
        assert_eq!(tabs[0].title, "調査");
        // A later execution in the same thread starts untitled
        // but the group keeps its name.
        records.push(codex("s3", "t1", 400, 0));
        let tabs = aggregate_tabs(&records, &TabConfig::default());
        assert_eq!(tabs[0].title, "調査");
        // Empty title resets to the default.
        assert_eq!(apply_tab_title(&mut records, "codex:proj:t1", ""), 3);
        let tabs = aggregate_tabs(&records, &TabConfig::default());
        assert_eq!(tabs[0].title, "");
        assert_eq!(apply_tab_title(&mut records, "codex:proj:nope", "x"), 0);
    }

    #[test]
    fn restarted_human_sessions_stay_one_tab() {
        let mut old = human("s1", "human:s1", 0, 100);
        old.title = "調査".into();
        let new = human("s2", "human:s1", 200, 0);
        let legacy = human("s3", "", 300, 400);
        let tabs = aggregate_tabs(&[old, new, legacy], &TabConfig::default());
        assert_eq!(tabs.len(), 2);
        let restarted = tabs.iter().find(|t| t.tab_id == "human:s1").unwrap();
        assert_eq!(restarted.session_ids, vec!["s1", "s2"]);
        assert_eq!(restarted.latest_session_id, "s2");
        assert_eq!(restarted.running_count, 1);
        assert_eq!(restarted.title, "調査");
        assert!(tabs.iter().any(|t| t.tab_id == "human:s3"));
    }

    #[test]
    fn restart_source_keeps_name_cwd_and_tab_id() {
        let mut old = human("s1", "human:s1", 0, 100);
        old.title = "調査".into();
        let mut latest = human("s2", "human:s1", 200, 300);
        latest.cwd = "C:\\other".into();
        let source = restart_source(&[old, latest], "human:s1").unwrap();
        assert_eq!(source.session_id, "s2");
        assert_eq!(source.title, "調査");
        assert_eq!(source.cwd, "C:\\other");
        assert_eq!(source.project_id, "proj");
        assert_eq!(tab_id_for(&source), "human:s1");
    }

    #[test]
    fn restart_source_refuses_running_and_codex_tabs() {
        let running = human("s1", "human:s1", 0, 0);
        assert!(restart_source(&[running], "human:s1").is_err());
        let codex_tab = vec![codex("c1", "t1", 0, 100)];
        assert!(restart_source(&codex_tab, "codex:proj:t1").is_err());
        assert!(restart_source(&codex_tab, "human:nope").is_err());
    }

    #[test]
    fn tab_group_title_round_trips() {
        let mut records = vec![codex("s1", "t1", 0, 100)];
        apply_tab_title(&mut records, "codex:proj:t1", "名前");
        let tabs = aggregate_tabs(&records, &TabConfig::default());
        let restored = TabGroup::from_line(&tabs[0].to_line()).unwrap();
        assert_eq!(restored.title, "名前");
    }
}

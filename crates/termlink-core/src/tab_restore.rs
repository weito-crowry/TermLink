//! Per-tab shell restore state: last working directory and
//! environment-variable diff (2026-12-26 request).
//!
//! When a human tab's shell sits at its prompt, the shell
//! integration (`shell/pwsh-init.ps1`) compares the current
//! environment with the baseline it captured at session start
//! (the parent environment, with any restored diff folded
//! back out) and reports the difference through the same
//! per-session inbox history capture uses. Core (or the GUI
//! in local fallback) sanitises that report and persists it
//! as one small file per stable tab id under
//! `<data_dir>/tab-env/`, so restarting the tab — even after
//! a Core restart — starts the new shell in the recorded
//! working directory with the recorded environment diff
//! applied on top of the then-current parent environment.
//!
//! Three environment states are kept distinct end to end:
//! undefined, empty string, and a defined value. A removed
//! variable is recorded as `removed` (restored as undefined),
//! an empty one as `added`/`changed` with an empty value
//! (restored as empty). Name matching is case-insensitive,
//! as Windows requires.
//!
//! Secret-looking variables are never recorded with a value.
//! The name-based exclusion list is `SECRET_ENV_PATTERNS`;
//! a differing secret-looking variable is kept only as a
//! name plus change kind in the excluded list, for display.
//! The same predicate drives recording exclusion and the
//! GUI diff display, and sanitising re-applies it on ingest,
//! so a value written into an inbox by a child process that
//! inherited the inbox path still never reaches disk.
//! `TERM` and `TERMLINK_*` are TermLink's own settings and
//! are excluded from the diff entirely; they are set fresh
//! at every spawn.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use crate::json::{decode_object, encode_object, JsonValue};
use crate::store::atomic_write;

/// Name fragments (matched case-insensitively, as substrings)
/// that mark an environment variable as secret-looking. Its
/// value is never recorded or displayed; only the name and
/// the change kind may be kept. `API_KEY` is listed
/// explicitly even though `KEY` already covers it, so the
/// documented list matches what users expect to see.
pub const SECRET_ENV_PATTERNS: &[&str] = &[
    "TOKEN",
    "SECRET",
    "PASSWORD",
    "PASSWD",
    "KEY",
    "AUTH",
    "CREDENTIAL",
    "PRIVATE",
    "BEARER",
    "SESSION",
    "COOKIE",
    "API_KEY",
];

/// Caps for one tab's recorded diff. `PATH`-sized values are
/// ordinary diff entries; anything beyond these bounds is
/// omitted (counted in `omitted`, never silently truncated
/// mid-value) so one runaway variable cannot bloat the
/// record or the inbox line that carries it.
pub const MAX_ENV_VALUE_BYTES: usize = 32 * 1024;
pub const MAX_ENV_DIFF_BYTES: usize = 128 * 1024;
pub const MAX_ENV_DIFF_ENTRIES: usize = 512;
pub const MAX_CWD_CHARS: usize = 4096;

/// True when `name` looks secret-bearing by name alone.
pub fn is_secret_env_name(name: &str) -> bool {
    let folded = name.to_ascii_uppercase();
    SECRET_ENV_PATTERNS
        .iter()
        .any(|pattern| folded.contains(pattern))
}

/// True for variables TermLink sets itself at spawn; they
/// are never part of a tab's diff.
pub fn is_diff_excluded_name(name: &str) -> bool {
    name.eq_ignore_ascii_case("TERM")
        || name
            .get(..9)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("TERMLINK_"))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnvChangeKind {
    Added,
    Changed,
    Removed,
}

impl EnvChangeKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            EnvChangeKind::Added => "added",
            EnvChangeKind::Changed => "changed",
            EnvChangeKind::Removed => "removed",
        }
    }

    pub fn parse(text: &str) -> Option<EnvChangeKind> {
        match text {
            "added" => Some(EnvChangeKind::Added),
            "changed" => Some(EnvChangeKind::Changed),
            "removed" => Some(EnvChangeKind::Removed),
            _ => None,
        }
    }

    /// Japanese display label for the GUI diff view.
    pub fn label(&self) -> &'static str {
        match self {
            EnvChangeKind::Added => "追加",
            EnvChangeKind::Changed => "変更",
            EnvChangeKind::Removed => "削除",
        }
    }
}

/// One recorded environment difference. `value` is `None`
/// exactly for `Removed` (restore as undefined) and `Some`
/// (possibly empty) for `Added`/`Changed`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnvDiffEntry {
    pub name: String,
    pub kind: EnvChangeKind,
    pub value: Option<String>,
}

/// A secret-looking variable that differs from the baseline.
/// Name and kind only; the value is never recorded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExcludedEnvEntry {
    pub name: String,
    pub kind: EnvChangeKind,
}

/// Everything needed to restart one tab where it left off.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TabRestoreState {
    /// Last filesystem working directory reported at a
    /// prompt; empty when none was recorded.
    pub cwd: String,
    pub entries: Vec<EnvDiffEntry>,
    pub excluded: Vec<ExcludedEnvEntry>,
    /// Entries dropped by the size caps (shell-side or
    /// sanitising). Non-zero means the diff is incomplete
    /// and the GUI says so instead of pretending otherwise.
    pub omitted: usize,
    pub updated_ms: i64,
}

fn valid_env_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 1024
        && !name.contains('=')
        && !name.chars().any(|ch| ch.is_control())
}

impl TabRestoreState {
    /// Re-apply every recording rule to a state that arrived
    /// from a shell inbox (or a hand-edited file): secret
    /// values are dropped into the excluded list, TermLink's
    /// own variables are removed, duplicates fold
    /// case-insensitively, and the size caps omit (and count)
    /// overflow instead of truncating values.
    pub fn sanitized(mut self) -> TabRestoreState {
        if self.cwd.chars().count() > MAX_CWD_CHARS || self.cwd.chars().any(|ch| ch.is_control()) {
            self.cwd = String::new();
        }
        let mut seen: HashSet<String> = HashSet::new();
        let mut entries: Vec<EnvDiffEntry> = Vec::new();
        let mut excluded: Vec<ExcludedEnvEntry> = Vec::new();
        for entry in self.excluded.drain(..) {
            if !valid_env_name(&entry.name) || is_diff_excluded_name(&entry.name) {
                continue;
            }
            if seen.insert(entry.name.to_ascii_uppercase()) {
                excluded.push(entry);
            }
        }
        let mut total_bytes = 0usize;
        let mut raw = std::mem::take(&mut self.entries);
        raw.sort_by(|a, b| {
            a.name
                .to_ascii_uppercase()
                .cmp(&b.name.to_ascii_uppercase())
        });
        for mut entry in raw {
            if !valid_env_name(&entry.name) || is_diff_excluded_name(&entry.name) {
                continue;
            }
            if !seen.insert(entry.name.to_ascii_uppercase()) {
                continue;
            }
            if is_secret_env_name(&entry.name) {
                // Defence in depth: whatever wrote this entry,
                // a secret-looking value never survives ingest.
                excluded.push(ExcludedEnvEntry {
                    name: entry.name,
                    kind: entry.kind,
                });
                continue;
            }
            match entry.kind {
                EnvChangeKind::Removed => entry.value = None,
                EnvChangeKind::Added | EnvChangeKind::Changed => {
                    if entry.value.is_none() {
                        self.omitted += 1;
                        continue;
                    }
                }
            }
            let size = entry.name.len() + entry.value.as_ref().map_or(0, |v| v.len());
            if entry
                .value
                .as_ref()
                .is_some_and(|value| value.len() > MAX_ENV_VALUE_BYTES)
                || entries.len() >= MAX_ENV_DIFF_ENTRIES
                || total_bytes + size > MAX_ENV_DIFF_BYTES
            {
                self.omitted += 1;
                continue;
            }
            total_bytes += size;
            entries.push(entry);
        }
        excluded.sort_by(|a, b| {
            a.name
                .to_ascii_uppercase()
                .cmp(&b.name.to_ascii_uppercase())
        });
        self.entries = entries;
        self.excluded = excluded;
        self
    }

    /// JSONL text form stored in the per-tab record file:
    /// one header line, then one line per entry. Flat
    /// objects only, like every TermLink record file.
    pub fn to_text(&self) -> String {
        let mut lines = vec![encode_object(&[
            ("kind", JsonValue::Str("tab_restore".into())),
            ("cwd", JsonValue::Str(self.cwd.clone())),
            ("omitted", JsonValue::Int(self.omitted as i64)),
            ("updated_ms", JsonValue::Int(self.updated_ms)),
        ])];
        for entry in &self.entries {
            let mut fields = vec![
                ("kind", JsonValue::Str("env".into())),
                ("name", JsonValue::Str(entry.name.clone())),
                ("state", JsonValue::Str(entry.kind.as_str().into())),
            ];
            if let Some(value) = &entry.value {
                fields.push(("value", JsonValue::Str(value.clone())));
            }
            lines.push(encode_object(&fields));
        }
        for entry in &self.excluded {
            lines.push(encode_object(&[
                ("kind", JsonValue::Str("env_excluded".into())),
                ("name", JsonValue::Str(entry.name.clone())),
                ("state", JsonValue::Str(entry.kind.as_str().into())),
            ]));
        }
        lines.join("\n")
    }

    /// Parse the record-file form. Unknown or torn lines are
    /// skipped; the result is sanitised, so a hand-edited
    /// file cannot smuggle a secret value back in.
    pub fn from_text(text: &str) -> Option<TabRestoreState> {
        let mut state: Option<TabRestoreState> = None;
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let Ok(object) = decode_object(line) else {
                continue;
            };
            let get = |key: &str| {
                object
                    .get(key)
                    .and_then(|value| value.as_str())
                    .unwrap_or("")
                    .to_string()
            };
            match get("kind").as_str() {
                "tab_restore" => {
                    let mut fresh = TabRestoreState {
                        cwd: get("cwd"),
                        omitted: object
                            .get("omitted")
                            .and_then(|value| value.as_int())
                            .unwrap_or(0)
                            .max(0) as usize,
                        updated_ms: object
                            .get("updated_ms")
                            .and_then(|value| value.as_int())
                            .unwrap_or(0),
                        ..Default::default()
                    };
                    if let Some(previous) = state.take() {
                        fresh.entries = previous.entries;
                        fresh.excluded = previous.excluded;
                    }
                    state = Some(fresh);
                }
                "env" => {
                    let Some(kind) = EnvChangeKind::parse(&get("state")) else {
                        continue;
                    };
                    let value = object
                        .get("value")
                        .and_then(|value| value.as_str())
                        .map(|value| value.to_string());
                    state
                        .get_or_insert_with(TabRestoreState::default)
                        .entries
                        .push(EnvDiffEntry {
                            name: get("name"),
                            kind,
                            value,
                        });
                }
                "env_excluded" => {
                    let Some(kind) = EnvChangeKind::parse(&get("state")) else {
                        continue;
                    };
                    state
                        .get_or_insert_with(TabRestoreState::default)
                        .excluded
                        .push(ExcludedEnvEntry {
                            name: get("name"),
                            kind,
                        });
                }
                _ => {}
            }
        }
        state.map(|state| state.sanitized())
    }

    /// Parse one shell-integration inbox line
    /// (`{"kind":"shell_env",...}`). Entries travel as an
    /// embedded JSONL string so one prompt report is one
    /// inbox line: a torn final line is held as partial by
    /// the ingest cursor and never half-applied.
    pub fn from_inbox_line(line: &str) -> Option<TabRestoreState> {
        let object = decode_object(line).ok()?;
        if object.get("kind").and_then(|value| value.as_str()) != Some("shell_env") {
            return None;
        }
        let get = |key: &str| {
            object
                .get(key)
                .and_then(|value| value.as_str())
                .unwrap_or("")
                .to_string()
        };
        let mut state = TabRestoreState {
            cwd: get("cwd"),
            omitted: object
                .get("omitted")
                .and_then(|value| value.as_int())
                .unwrap_or(0)
                .max(0) as usize,
            updated_ms: object
                .get("ts")
                .and_then(|value| value.as_int())
                .unwrap_or(0),
            ..Default::default()
        };
        for entry_line in get("entries").lines() {
            let Ok(entry) = decode_object(entry_line.trim()) else {
                continue;
            };
            let name = entry
                .get("name")
                .and_then(|value| value.as_str())
                .unwrap_or("")
                .to_string();
            let Some(kind) = entry
                .get("state")
                .and_then(|value| value.as_str())
                .and_then(EnvChangeKind::parse)
            else {
                continue;
            };
            let value = entry
                .get("value")
                .and_then(|value| value.as_str())
                .map(|value| value.to_string());
            state.entries.push(EnvDiffEntry { name, kind, value });
        }
        for entry_line in get("excluded").lines() {
            let Ok(entry) = decode_object(entry_line.trim()) else {
                continue;
            };
            let name = entry
                .get("name")
                .and_then(|value| value.as_str())
                .unwrap_or("")
                .to_string();
            let Some(kind) = entry
                .get("state")
                .and_then(|value| value.as_str())
                .and_then(EnvChangeKind::parse)
            else {
                continue;
            };
            state.excluded.push(ExcludedEnvEntry { name, kind });
        }
        Some(state.sanitized())
    }

    /// The inbox-line form, for tests and symmetry with
    /// `from_inbox_line`. The shell builds the same shape.
    pub fn to_inbox_line(&self) -> String {
        let entries = self
            .entries
            .iter()
            .map(|entry| {
                let mut fields = vec![
                    ("name", JsonValue::Str(entry.name.clone())),
                    ("state", JsonValue::Str(entry.kind.as_str().into())),
                ];
                if let Some(value) = &entry.value {
                    fields.push(("value", JsonValue::Str(value.clone())));
                }
                encode_object(&fields)
            })
            .collect::<Vec<_>>()
            .join("\n");
        let excluded = self
            .excluded
            .iter()
            .map(|entry| {
                encode_object(&[
                    ("name", JsonValue::Str(entry.name.clone())),
                    ("state", JsonValue::Str(entry.kind.as_str().into())),
                ])
            })
            .collect::<Vec<_>>()
            .join("\n");
        encode_object(&[
            ("kind", JsonValue::Str("shell_env".into())),
            ("cwd", JsonValue::Str(self.cwd.clone())),
            ("entries", JsonValue::Str(entries)),
            ("excluded", JsonValue::Str(excluded)),
            ("omitted", JsonValue::Int(self.omitted as i64)),
            ("ts", JsonValue::Int(self.updated_ms)),
        ])
    }

    /// Split the diff into variables to set (added/changed,
    /// empty values included) and variables to remove, for
    /// applying on top of the parent environment at spawn.
    pub fn restore_lists(&self) -> (Vec<(String, String)>, Vec<String>) {
        let mut sets = Vec::new();
        let mut removes = Vec::new();
        for entry in &self.entries {
            match entry.kind {
                EnvChangeKind::Removed => removes.push(entry.name.clone()),
                EnvChangeKind::Added | EnvChangeKind::Changed => {
                    if let Some(value) = &entry.value {
                        sets.push((entry.name.clone(), value.clone()));
                    }
                }
            }
        }
        (sets, removes)
    }
}

/// Compute the diff between a baseline environment and the
/// current one. This is the reference semantics the shell
/// integration mirrors in PowerShell: case-insensitive
/// names, undefined/empty/defined kept distinct,
/// secret-looking variables reported by name only, and
/// TermLink's own variables ignored.
pub fn compute_env_diff(
    baseline: &[(String, String)],
    current: &[(String, String)],
) -> (Vec<EnvDiffEntry>, Vec<ExcludedEnvEntry>) {
    let fold = |name: &str| name.to_ascii_uppercase();
    let mut entries = Vec::new();
    let mut excluded = Vec::new();
    let mut push = |name: &str, kind: EnvChangeKind, value: Option<String>| {
        if is_secret_env_name(name) {
            excluded.push(ExcludedEnvEntry {
                name: name.to_string(),
                kind,
            });
        } else {
            entries.push(EnvDiffEntry {
                name: name.to_string(),
                kind,
                value,
            });
        }
    };
    for (name, value) in current {
        if is_diff_excluded_name(name) {
            continue;
        }
        match baseline
            .iter()
            .find(|(base_name, _)| fold(base_name) == fold(name))
        {
            None => push(name, EnvChangeKind::Added, Some(value.clone())),
            Some((_, base_value)) if base_value != value => {
                push(name, EnvChangeKind::Changed, Some(value.clone()))
            }
            Some(_) => {}
        }
    }
    for (name, _) in baseline {
        if is_diff_excluded_name(name) {
            continue;
        }
        if !current
            .iter()
            .any(|(current_name, _)| fold(current_name) == fold(name))
        {
            push(name, EnvChangeKind::Removed, None);
        }
    }
    entries.sort_by(|a, b| fold(&a.name).cmp(&fold(&b.name)));
    excluded.sort_by(|a, b| fold(&a.name).cmp(&fold(&b.name)));
    (entries, excluded)
}

/// Apply a recorded diff on top of a parent environment,
/// preserving the three states: removed names disappear,
/// added/changed names take the recorded value (empty
/// included), everything else is carried unchanged.
pub fn apply_env_diff(
    parent: &[(String, String)],
    entries: &[EnvDiffEntry],
) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = parent
        .iter()
        .filter(|(name, _)| {
            !entries
                .iter()
                .any(|entry| entry.name.eq_ignore_ascii_case(name))
        })
        .cloned()
        .collect();
    for entry in entries {
        if entry.kind != EnvChangeKind::Removed {
            if let Some(value) = &entry.value {
                out.push((entry.name.clone(), value.clone()));
            }
        }
    }
    out
}

/// File stem for a stable tab id, shared by the per-tab
/// files (PSReadLine history, restore state).
pub fn safe_tab_file_stem(tab_id: &str) -> String {
    tab_id
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
                ch
            } else {
                '_'
            }
        })
        .collect()
}

/// Per-tab restore record path:
/// `<data_dir>/tab-env/<tab id>.jsonl`.
pub fn tab_restore_path(data_dir: &Path, tab_id: &str) -> PathBuf {
    data_dir
        .join("tab-env")
        .join(format!("{}.jsonl", safe_tab_file_stem(tab_id)))
}

pub fn load_tab_restore(data_dir: &Path, tab_id: &str) -> Option<TabRestoreState> {
    let text = std::fs::read_to_string(tab_restore_path(data_dir, tab_id)).ok()?;
    TabRestoreState::from_text(&text)
}

pub fn save_tab_restore(
    data_dir: &Path,
    tab_id: &str,
    state: &TabRestoreState,
) -> std::io::Result<()> {
    atomic_write(
        &tab_restore_path(data_dir, tab_id),
        format!("{}\n", state.to_text()).as_bytes(),
    )
}

/// Forget a closed tab's restore record. Missing files are
/// not an error: closing a tab that never reported is fine.
pub fn delete_tab_restore(data_dir: &Path, tab_id: &str) {
    let _ = std::fs::remove_file(tab_restore_path(data_dir, tab_id));
}

/// Outcome of choosing a restart working directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CwdResolution {
    /// Directory to start in; `None` inherits the spawner's.
    pub cwd: Option<PathBuf>,
    /// True when a recorded directory could not be used (or
    /// none was recorded) and the fallback was taken. The
    /// caller surfaces this; a restart never silently starts
    /// somewhere other than where the record said.
    pub fell_back: bool,
    /// The recorded directory that was not used, when there
    /// was one, for the notice text.
    pub recorded: String,
}

/// Choose the restart directory: the recorded one when it
/// still exists, otherwise the fallback (project root, or
/// the tab's creation directory), otherwise inherit.
pub fn resolve_restore_cwd(recorded: &str, fallback: &str) -> CwdResolution {
    if !recorded.is_empty() && Path::new(recorded).is_dir() {
        return CwdResolution {
            cwd: Some(PathBuf::from(recorded)),
            fell_back: false,
            recorded: recorded.to_string(),
        };
    }
    let cwd = if !fallback.is_empty() && Path::new(fallback).is_dir() {
        Some(PathBuf::from(fallback))
    } else {
        None
    };
    CwdResolution {
        cwd,
        fell_back: true,
        recorded: recorded.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pairs(items: &[(&str, &str)]) -> Vec<(String, String)> {
        items
            .iter()
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .collect()
    }

    #[test]
    fn secret_names_match_case_insensitively_by_fragment() {
        for name in [
            "GITHUB_TOKEN",
            "my_secret",
            "DB_PASSWORD",
            "OLD_PASSWD",
            "API_KEY",
            "SOME_KEY_ID",
            "AUTH_HEADER",
            "AWS_CREDENTIALS",
            "PRIVATE_FLAG",
            "BEARER_VALUE",
            "SESSION_ID",
            "COOKIE_JAR",
        ] {
            assert!(is_secret_env_name(name), "{name}");
        }
        for name in ["PATH", "EDITOR", "MY_SETTING", "HOME"] {
            assert!(!is_secret_env_name(name), "{name}");
        }
    }

    #[test]
    fn diff_keeps_undefined_empty_and_defined_distinct() {
        let baseline = pairs(&[
            ("KEEP", "same"),
            ("CHANGE_ME", "old"),
            ("EMPTY_ME", "was-set"),
            ("DELETE_ME", "gone"),
            ("ALREADY_EMPTY", ""),
        ]);
        let current = pairs(&[
            ("KEEP", "same"),
            ("CHANGE_ME", "new"),
            ("EMPTY_ME", ""),
            ("ALREADY_EMPTY", ""),
            ("BRAND_NEW", "added"),
            ("NEW_EMPTY", ""),
        ]);
        let (entries, excluded) = compute_env_diff(&baseline, &current);
        assert!(excluded.is_empty());
        let find = |name: &str| entries.iter().find(|entry| entry.name == name);
        assert_eq!(
            find("CHANGE_ME").map(|e| (e.kind, e.value.as_deref())),
            Some((EnvChangeKind::Changed, Some("new")))
        );
        // Set-to-empty is a change to an empty value, not a
        // removal; the two restore differently.
        assert_eq!(
            find("EMPTY_ME").map(|e| (e.kind, e.value.as_deref())),
            Some((EnvChangeKind::Changed, Some("")))
        );
        assert_eq!(
            find("DELETE_ME").map(|e| (e.kind, e.value.as_deref())),
            Some((EnvChangeKind::Removed, None))
        );
        assert_eq!(
            find("BRAND_NEW").map(|e| (e.kind, e.value.as_deref())),
            Some((EnvChangeKind::Added, Some("added")))
        );
        assert_eq!(
            find("NEW_EMPTY").map(|e| (e.kind, e.value.as_deref())),
            Some((EnvChangeKind::Added, Some("")))
        );
        assert!(find("KEEP").is_none());
        assert!(find("ALREADY_EMPTY").is_none());

        // Applying the diff to the baseline reproduces the
        // current environment exactly, empty states included.
        let mut applied = apply_env_diff(&baseline, &entries);
        applied.sort();
        let mut expected = current.clone();
        expected.sort();
        assert_eq!(applied, expected);
    }

    #[test]
    fn diff_excludes_secret_values_and_termlink_variables() {
        let baseline = pairs(&[
            ("MY_TOKEN", "before"),
            ("TERM", "xterm"),
            ("TERMLINK_TAB_ID", "human:a"),
            ("PLAIN", "1"),
        ]);
        let current = pairs(&[
            ("MY_TOKEN", "after"),
            ("NEW_SECRET", "shh"),
            ("TERM", "xterm-256color"),
            ("TERMLINK_TAB_ID", "human:b"),
            ("PLAIN", "1"),
        ]);
        let (entries, excluded) = compute_env_diff(&baseline, &current);
        assert!(entries.is_empty(), "{entries:?}");
        assert_eq!(
            excluded,
            vec![
                ExcludedEnvEntry {
                    name: "MY_TOKEN".into(),
                    kind: EnvChangeKind::Changed
                },
                ExcludedEnvEntry {
                    name: "NEW_SECRET".into(),
                    kind: EnvChangeKind::Added
                },
            ]
        );
    }

    #[test]
    fn sanitize_drops_secret_values_from_ingested_state() {
        // A child process that inherited the inbox path could
        // write a secret value into a shell_env line; ingest
        // must never persist it.
        let line = TabRestoreState {
            cwd: "C:\\work".into(),
            entries: vec![
                EnvDiffEntry {
                    name: "LEAKED_TOKEN".into(),
                    kind: EnvChangeKind::Added,
                    value: Some("do-not-store".into()),
                },
                EnvDiffEntry {
                    name: "TERMLINK_TAB_ID".into(),
                    kind: EnvChangeKind::Changed,
                    value: Some("human:other".into()),
                },
                EnvDiffEntry {
                    name: "PLAIN".into(),
                    kind: EnvChangeKind::Added,
                    value: Some("ok".into()),
                },
            ],
            ..Default::default()
        }
        .to_inbox_line();
        let parsed = TabRestoreState::from_inbox_line(&line).unwrap();
        assert_eq!(parsed.entries.len(), 1);
        assert_eq!(parsed.entries[0].name, "PLAIN");
        assert_eq!(parsed.excluded.len(), 1);
        assert_eq!(parsed.excluded[0].name, "LEAKED_TOKEN");
        assert!(!parsed.to_text().contains("do-not-store"));
    }

    #[test]
    fn sanitize_caps_oversized_diffs_and_counts_omitted() {
        let huge = "x".repeat(MAX_ENV_VALUE_BYTES + 1);
        let state = TabRestoreState {
            entries: vec![
                EnvDiffEntry {
                    name: "HUGE".into(),
                    kind: EnvChangeKind::Added,
                    value: Some(huge),
                },
                EnvDiffEntry {
                    name: "SMALL".into(),
                    kind: EnvChangeKind::Added,
                    value: Some("v".into()),
                },
            ],
            omitted: 2,
            ..Default::default()
        }
        .sanitized();
        assert_eq!(state.entries.len(), 1);
        assert_eq!(state.entries[0].name, "SMALL");
        assert_eq!(state.omitted, 3);
    }

    #[test]
    fn record_text_round_trips_three_states() {
        let state = TabRestoreState {
            cwd: "C:\\work\\sub".into(),
            entries: vec![
                EnvDiffEntry {
                    name: "ADDED".into(),
                    kind: EnvChangeKind::Added,
                    value: Some("v".into()),
                },
                EnvDiffEntry {
                    name: "EMPTIED".into(),
                    kind: EnvChangeKind::Changed,
                    value: Some(String::new()),
                },
                EnvDiffEntry {
                    name: "REMOVED".into(),
                    kind: EnvChangeKind::Removed,
                    value: None,
                },
            ],
            excluded: vec![ExcludedEnvEntry {
                name: "MY_TOKEN".into(),
                kind: EnvChangeKind::Removed,
            }],
            omitted: 1,
            updated_ms: 42,
        };
        let restored = TabRestoreState::from_text(&state.to_text()).unwrap();
        assert_eq!(restored, state.clone().sanitized());
        let (sets, removes) = restored.restore_lists();
        assert!(sets.contains(&("EMPTIED".to_string(), String::new())));
        assert_eq!(removes, vec!["REMOVED".to_string()]);
    }

    #[test]
    fn cwd_resolution_falls_back_explicitly() {
        let dir = std::env::temp_dir();
        let dir_text = dir.to_string_lossy().to_string();
        let missing = dir.join("termlink-no-such-dir-xyz");
        let missing_text = missing.to_string_lossy().to_string();

        let direct = resolve_restore_cwd(&dir_text, "");
        assert_eq!(direct.cwd.as_deref(), Some(dir.as_path()));
        assert!(!direct.fell_back);

        let gone = resolve_restore_cwd(&missing_text, &dir_text);
        assert_eq!(gone.cwd.as_deref(), Some(dir.as_path()));
        assert!(gone.fell_back);
        assert_eq!(gone.recorded, missing_text);

        let unrecorded = resolve_restore_cwd("", &dir_text);
        assert_eq!(unrecorded.cwd.as_deref(), Some(dir.as_path()));
        assert!(unrecorded.fell_back);
        assert_eq!(unrecorded.recorded, "");

        let nowhere = resolve_restore_cwd(&missing_text, &missing_text);
        assert_eq!(nowhere.cwd, None);
        assert!(nowhere.fell_back);
    }

    #[test]
    fn restore_files_are_per_tab_and_deleted_on_close() {
        let dir =
            std::env::temp_dir().join(format!("termlink-tab-restore-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let state_a = TabRestoreState {
            cwd: "C:\\a".into(),
            entries: vec![EnvDiffEntry {
                name: "ONLY_A".into(),
                kind: EnvChangeKind::Added,
                value: Some("1".into()),
            }],
            ..Default::default()
        };
        save_tab_restore(&dir, "human:a", &state_a).unwrap();
        // Another tab sees nothing of tab A's diff.
        assert!(load_tab_restore(&dir, "human:b").is_none());
        assert_eq!(load_tab_restore(&dir, "human:a").unwrap().cwd, "C:\\a");
        delete_tab_restore(&dir, "human:a");
        assert!(load_tab_restore(&dir, "human:a").is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }
}

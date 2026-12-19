//! On-disk data layout and multi-writer-safe record storage.
//!
//! Concurrency decision (M1, design review item 4): no shared
//! append file is ever written by more than one writer.
//!
//! - History is split into per-writer segment files
//!   (`history/<writer_id>.jsonl`). Each GUI instance appends only to
//!   its own segment. Reads merge all segments and deduplicate by
//!   record id. Deletion appends a tombstone record to the deleter's
//!   own segment; reads honour tombstones from every segment, so
//!   deletion never rewrites another writer's file. Retention
//!   pruning rewrites only the caller's own segment.
//! - Observation metadata is one file per execution
//!   (`observations/index/<execution_id>.jsonl`), written only by the
//!   proxy process that owns that execution.
//! - Output chunks are one file per execution
//!   (`observations/chunks/<execution_id>.jsonl`), same single
//!   writer rule.
//! - Config and GUI state are single-writer by role (GUI only) and
//!   are replaced atomically via a temporary file plus rename, so a
//!   crash mid-write cannot leave a torn file. Multiple GUI
//!   instances are last-writer-wins for state; history and
//!   observations stay loss-free through the per-writer split.
//!
//! Corrupt or torn lines are skipped on read and counted, never
//! silently treated as valid records.

use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use crate::json::{base64_decode, base64_encode, decode_object, encode_object, JsonValue};
use crate::settings::AppSettings;
use crate::{LogPolicy, OutputBodyPolicy};

/// One history record. Multi-line commands stay one record.
/// Environment variables are never recorded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryRecord {
    pub id: String,
    /// Unix time in milliseconds.
    pub ts_ms: i64,
    pub project_id: String,
    pub tab_id: String,
    pub shell: String,
    pub cwd_before: String,
    pub command: String,
    /// Hook-rewritten command for Codex executions (M6); empty
    /// for manual entries and records written before M6.
    pub rewritten_command: String,
    pub exit_code: Option<i32>,
    /// `manual`, `codex`, etc.
    pub source: String,
    /// Pinned entries sort first in the history UI (M4). Pin
    /// state changes are separate records; this field is the
    /// merged view.
    pub pinned: bool,
}

impl HistoryRecord {
    pub fn to_line(&self) -> String {
        encode_object(&[
            ("kind", JsonValue::Str("history".into())),
            ("id", JsonValue::Str(self.id.clone())),
            ("ts", JsonValue::Int(self.ts_ms)),
            ("project_id", JsonValue::Str(self.project_id.clone())),
            ("tab_id", JsonValue::Str(self.tab_id.clone())),
            ("shell", JsonValue::Str(self.shell.clone())),
            ("cwd_before", JsonValue::Str(self.cwd_before.clone())),
            ("command", JsonValue::Str(self.command.clone())),
            (
                "rewritten_command",
                JsonValue::Str(self.rewritten_command.clone()),
            ),
            (
                "exit_code",
                match self.exit_code {
                    Some(code) => JsonValue::Int(code as i64),
                    None => JsonValue::Null,
                },
            ),
            ("source", JsonValue::Str(self.source.clone())),
            ("pinned", JsonValue::Bool(self.pinned)),
        ])
    }

    pub fn from_line(line: &str) -> Option<Self> {
        let object = decode_object(line).ok()?;
        if object.get("kind").and_then(|v| v.as_str()) != Some("history") {
            return None;
        }
        Self::from_object(&object)
    }

    fn from_object(object: &BTreeMap<String, JsonValue>) -> Option<Self> {
        Some(HistoryRecord {
            id: object.get("id")?.as_str()?.to_string(),
            ts_ms: object.get("ts")?.as_int()?,
            project_id: object.get("project_id")?.as_str()?.to_string(),
            tab_id: object.get("tab_id")?.as_str()?.to_string(),
            shell: object.get("shell")?.as_str()?.to_string(),
            cwd_before: object.get("cwd_before")?.as_str()?.to_string(),
            command: object.get("command")?.as_str()?.to_string(),
            rewritten_command: object
                .get("rewritten_command")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
            exit_code: match object.get("exit_code") {
                Some(JsonValue::Int(code)) => Some(*code as i32),
                _ => None,
            },
            source: object.get("source")?.as_str()?.to_string(),
            pinned: matches!(object.get("pinned"), Some(JsonValue::Bool(true))),
        })
    }
}

/// Observation metadata events. Every event carries the execution id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ObservationEvent {
    Start {
        execution_id: String,
        ts_ms: i64,
        command: String,
        cwd: String,
        project_id: String,
        shell: String,
    },
    End {
        execution_id: String,
        ts_ms: i64,
        exit_code: Option<i32>,
        duration_ms: i64,
        total_output_bytes: i64,
        saved_output_bytes: i64,
        truncated: bool,
    },
}

impl ObservationEvent {
    pub fn execution_id(&self) -> &str {
        match self {
            ObservationEvent::Start { execution_id, .. } => execution_id,
            ObservationEvent::End { execution_id, .. } => execution_id,
        }
    }

    fn to_line(&self) -> String {
        match self {
            ObservationEvent::Start {
                execution_id,
                ts_ms,
                command,
                cwd,
                project_id,
                shell,
            } => encode_object(&[
                ("kind", JsonValue::Str("start".into())),
                ("execution_id", JsonValue::Str(execution_id.clone())),
                ("ts", JsonValue::Int(*ts_ms)),
                ("command", JsonValue::Str(command.clone())),
                ("cwd", JsonValue::Str(cwd.clone())),
                ("project_id", JsonValue::Str(project_id.clone())),
                ("shell", JsonValue::Str(shell.clone())),
            ]),
            ObservationEvent::End {
                execution_id,
                ts_ms,
                exit_code,
                duration_ms,
                total_output_bytes,
                saved_output_bytes,
                truncated,
            } => encode_object(&[
                ("kind", JsonValue::Str("end".into())),
                ("execution_id", JsonValue::Str(execution_id.clone())),
                ("ts", JsonValue::Int(*ts_ms)),
                (
                    "exit_code",
                    match exit_code {
                        Some(code) => JsonValue::Int(*code as i64),
                        None => JsonValue::Null,
                    },
                ),
                ("duration_ms", JsonValue::Int(*duration_ms)),
                ("total_output_bytes", JsonValue::Int(*total_output_bytes)),
                ("saved_output_bytes", JsonValue::Int(*saved_output_bytes)),
                ("truncated", JsonValue::Bool(*truncated)),
            ]),
        }
    }
}

/// One output chunk record. `seq` is the per-execution sequence
/// number; gaps in `seq` and explicit `Gap` records make loss
/// visible to readers instead of hiding it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChunkRecord {
    Data {
        execution_id: String,
        seq: u64,
        stream: String,
        data: Vec<u8>,
    },
    Gap {
        execution_id: String,
        from_seq: u64,
        to_seq: u64,
        reason: String,
    },
    Truncated {
        execution_id: String,
        saved_bytes: u64,
        total_bytes: u64,
    },
}

impl ChunkRecord {
    pub fn execution_id(&self) -> &str {
        match self {
            ChunkRecord::Data { execution_id, .. } => execution_id,
            ChunkRecord::Gap { execution_id, .. } => execution_id,
            ChunkRecord::Truncated { execution_id, .. } => execution_id,
        }
    }

    fn to_line(&self) -> String {
        match self {
            ChunkRecord::Data {
                execution_id,
                seq,
                stream,
                data,
            } => encode_object(&[
                ("kind", JsonValue::Str("chunk".into())),
                ("execution_id", JsonValue::Str(execution_id.clone())),
                ("seq", JsonValue::Int(*seq as i64)),
                ("stream", JsonValue::Str(stream.clone())),
                ("data_b64", JsonValue::Str(base64_encode(data))),
            ]),
            ChunkRecord::Gap {
                execution_id,
                from_seq,
                to_seq,
                reason,
            } => encode_object(&[
                ("kind", JsonValue::Str("gap".into())),
                ("execution_id", JsonValue::Str(execution_id.clone())),
                ("from_seq", JsonValue::Int(*from_seq as i64)),
                ("to_seq", JsonValue::Int(*to_seq as i64)),
                ("reason", JsonValue::Str(reason.clone())),
            ]),
            ChunkRecord::Truncated {
                execution_id,
                saved_bytes,
                total_bytes,
            } => encode_object(&[
                ("kind", JsonValue::Str("truncated".into())),
                ("execution_id", JsonValue::Str(execution_id.clone())),
                ("saved_bytes", JsonValue::Int(*saved_bytes as i64)),
                ("total_bytes", JsonValue::Int(*total_bytes as i64)),
            ]),
        }
    }

    fn from_object(object: &BTreeMap<String, JsonValue>) -> Option<Self> {
        let execution_id = object.get("execution_id")?.as_str()?.to_string();
        match object.get("kind")?.as_str()? {
            "chunk" => Some(ChunkRecord::Data {
                execution_id,
                seq: object.get("seq")?.as_int()? as u64,
                stream: object.get("stream")?.as_str()?.to_string(),
                data: base64_decode(object.get("data_b64")?.as_str()?)?,
            }),
            "gap" => Some(ChunkRecord::Gap {
                execution_id,
                from_seq: object.get("from_seq")?.as_int()? as u64,
                to_seq: object.get("to_seq")?.as_int()? as u64,
                reason: object.get("reason")?.as_str()?.to_string(),
            }),
            "truncated" => Some(ChunkRecord::Truncated {
                execution_id,
                saved_bytes: object.get("saved_bytes")?.as_int()? as u64,
                total_bytes: object.get("total_bytes")?.as_int()? as u64,
            }),
            _ => None,
        }
    }
}

/// Whether a command may be recorded at all.
///
/// History and metadata can themselves contain secret values, so
/// recording can be paused globally, excluded per project, or
/// excluded by command substring patterns. Automatic masking is not
/// part of the MVP; exclusion plus retention caps are the guard.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RecordingFilter {
    pub paused: bool,
    pub excluded_projects: Vec<String>,
    pub excluded_substrings: Vec<String>,
}

impl RecordingFilter {
    pub fn should_record(&self, project_id: &str, command: &str) -> bool {
        if self.paused {
            return false;
        }
        if self.excluded_projects.iter().any(|id| id == project_id) {
            return false;
        }
        !self
            .excluded_substrings
            .iter()
            .any(|pattern| !pattern.is_empty() && command.contains(pattern.as_str()))
    }
}

impl RecordingFilter {
    pub fn to_line(&self) -> String {
        encode_object(&[
            ("kind", JsonValue::Str("recording_filter".into())),
            ("paused", JsonValue::Bool(self.paused)),
            (
                "excluded_projects",
                JsonValue::Str(self.excluded_projects.join("\n")),
            ),
            (
                "excluded_substrings",
                JsonValue::Str(self.excluded_substrings.join("\n")),
            ),
        ])
    }

    pub fn from_line(line: &str) -> Option<Self> {
        let object = decode_object(line).ok()?;
        let list = |key: &str| -> Vec<String> {
            object
                .get(key)
                .and_then(|value| value.as_str())
                .map(|text| {
                    text.lines()
                        .map(|item| item.trim().to_string())
                        .filter(|item| !item.is_empty())
                        .collect()
                })
                .unwrap_or_default()
        };
        Some(RecordingFilter {
            paused: matches!(object.get("paused"), Some(JsonValue::Bool(true))),
            excluded_projects: list("excluded_projects"),
            excluded_substrings: list("excluded_substrings"),
        })
    }
}

/// Filter history for the UI: case-insensitive substring match on
/// command, project and cwd; `source` empty means all sources.
/// Pinned entries come first, then newest first.
pub fn search_history<'a>(
    records: &'a [HistoryRecord],
    query: &str,
    source: &str,
) -> Vec<&'a HistoryRecord> {
    let needle = query.trim().to_lowercase();
    let mut hits: Vec<&HistoryRecord> = records
        .iter()
        .filter(|record| source.is_empty() || record.source == source)
        .filter(|record| {
            needle.is_empty()
                || record.command.to_lowercase().contains(&needle)
                || record.project_id.to_lowercase().contains(&needle)
                || record.cwd_before.to_lowercase().contains(&needle)
        })
        .collect();
    hits.sort_by(|a, b| {
        b.pinned
            .cmp(&a.pinned)
            .then_with(|| b.ts_ms.cmp(&a.ts_ms))
            .then_with(|| b.id.cmp(&a.id))
    });
    hits
}

/// Keep only records belonging to one tab. `accepted_ids`
/// carries every identifier the tab's history may have been
/// recorded under: the stable tab id plus the session ids of
/// its sessions (records written before stable tab ids used
/// the session id as tab_id). An empty list means no filtering.
pub fn filter_history_by_tab_ids<'a>(
    records: Vec<&'a HistoryRecord>,
    accepted_ids: &[String],
) -> Vec<&'a HistoryRecord> {
    if accepted_ids.is_empty() {
        return records;
    }
    records
        .into_iter()
        .filter(|record| accepted_ids.iter().any(|id| id == &record.tab_id))
        .collect()
}

/// Result of a merged history read.
#[derive(Debug, Default)]
pub struct HistoryRead {
    pub records: Vec<HistoryRecord>,
    /// Lines that could not be decoded (torn or corrupt).
    pub corrupt_lines: usize,
}

fn sanitize_id(id: &str) -> String {
    let cleaned: String = id
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
                ch
            } else {
                '_'
            }
        })
        .collect();
    if cleaned.is_empty() {
        "unknown".to_string()
    } else {
        cleaned
    }
}

fn append_line(path: &Path, line: &str) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut file = OpenOptions::new().create(true).append(true).open(path)?;
    file.write_all(line.as_bytes())?;
    file.write_all(b"\n")?;
    file.flush()
}

/// Atomically replace a file via a temporary sibling plus rename.
pub fn atomic_write(path: &Path, contents: &[u8]) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let temp = path.with_extension(format!("tmp-{}", std::process::id()));
    {
        let mut file = File::create(&temp)?;
        file.write_all(contents)?;
        file.sync_all()?;
    }
    fs::rename(&temp, path)
}

/// The TermLink data directory layout.
#[derive(Debug, Clone)]
pub struct DataStore {
    root: PathBuf,
    writer_id: String,
}

impl DataStore {
    pub fn new(root: impl Into<PathBuf>, writer_id: impl Into<String>) -> Self {
        DataStore {
            root: root.into(),
            writer_id: sanitize_id(&writer_id.into()),
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn config_path(&self) -> PathBuf {
        self.root.join("config.toml")
    }

    pub fn state_path(&self) -> PathBuf {
        self.root.join("state.json")
    }

    fn history_dir(&self) -> PathBuf {
        self.root.join("history")
    }

    fn own_history_segment(&self) -> PathBuf {
        self.history_dir().join(format!("{}.jsonl", self.writer_id))
    }

    fn observation_index_dir(&self) -> PathBuf {
        self.root.join("observations").join("index")
    }

    fn chunk_dir(&self) -> PathBuf {
        self.root.join("observations").join("chunks")
    }

    pub fn chunk_path(&self, execution_id: &str) -> PathBuf {
        self.chunk_dir()
            .join(format!("{}.jsonl", sanitize_id(execution_id)))
    }

    /// Append a history record to this writer's own segment.
    pub fn append_history(&self, record: &HistoryRecord) -> io::Result<()> {
        append_line(&self.own_history_segment(), &record.to_line())
    }

    /// Delete a history record by appending a tombstone to this
    /// writer's own segment. Other writers' files are never touched.
    pub fn recording_filter_path(&self) -> PathBuf {
        self.root.join("history-filter.json")
    }

    pub fn load_recording_filter(&self) -> RecordingFilter {
        std::fs::read_to_string(self.recording_filter_path())
            .ok()
            .and_then(|text| RecordingFilter::from_line(text.trim()))
            .unwrap_or_default()
    }

    pub fn save_recording_filter(&self, filter: &RecordingFilter) -> io::Result<()> {
        atomic_write(
            &self.recording_filter_path(),
            format!("{}\n", filter.to_line()).as_bytes(),
        )
    }

    /// Pin or unpin by appending a pin record to this writer's
    /// own segment; reads apply the newest pin record per id.
    pub fn pin_history(&self, record_id: &str, pinned: bool, ts_ms: i64) -> io::Result<()> {
        let line = encode_object(&[
            ("kind", JsonValue::Str("pin".into())),
            ("id", JsonValue::Str(record_id.to_string())),
            ("pinned", JsonValue::Bool(pinned)),
            ("ts", JsonValue::Int(ts_ms)),
        ]);
        append_line(&self.own_history_segment(), &line)
    }

    pub fn delete_history(&self, record_id: &str) -> io::Result<()> {
        let line = encode_object(&[
            ("kind", JsonValue::Str("tombstone".into())),
            ("id", JsonValue::Str(record_id.to_string())),
        ]);
        append_line(&self.own_history_segment(), &line)
    }

    /// Read and merge history from every writer segment, honouring
    /// tombstones and deduplicating by record id. Sorted by time.
    pub fn read_history(&self) -> io::Result<HistoryRead> {
        let mut records: BTreeMap<String, HistoryRecord> = BTreeMap::new();
        let mut tombstones: HashSet<String> = HashSet::new();
        let mut pins: BTreeMap<String, (i64, bool)> = BTreeMap::new();
        let mut corrupt_lines = 0usize;
        for segment in list_jsonl_files(&self.history_dir())? {
            let file = File::open(&segment)?;
            for line in BufReader::new(file).lines() {
                let line = line?;
                if line.trim().is_empty() {
                    continue;
                }
                match decode_object(&line) {
                    Ok(object) => match object.get("kind").and_then(|v| v.as_str()) {
                        Some("history") => match HistoryRecord::from_object(&object) {
                            Some(record) => {
                                records.entry(record.id.clone()).or_insert(record);
                            }
                            None => corrupt_lines += 1,
                        },
                        Some("pin") => {
                            if let Some(id) = object.get("id").and_then(|v| v.as_str()) {
                                let ts = object.get("ts").and_then(|v| v.as_int()).unwrap_or(0);
                                let pinned =
                                    matches!(object.get("pinned"), Some(JsonValue::Bool(true)));
                                let entry = pins.entry(id.to_string()).or_insert((i64::MIN, false));
                                if ts >= entry.0 {
                                    *entry = (ts, pinned);
                                }
                            }
                        }
                        Some("tombstone") => {
                            if let Some(id) = object.get("id").and_then(|v| v.as_str()) {
                                tombstones.insert(id.to_string());
                            }
                        }
                        _ => corrupt_lines += 1,
                    },
                    Err(_) => corrupt_lines += 1,
                }
            }
        }
        let mut merged: Vec<HistoryRecord> = records
            .into_values()
            .filter(|record| !tombstones.contains(&record.id))
            .map(|mut record| {
                if let Some((_, pinned)) = pins.get(&record.id) {
                    record.pinned = *pinned;
                }
                record
            })
            .collect();
        merged.sort_by_key(|record| (record.ts_ms, record.id.clone()));
        Ok(HistoryRead {
            records: merged,
            corrupt_lines,
        })
    }

    /// Prune this writer's own history segment to the newest
    /// `limit` records. Other segments are never rewritten; the
    /// merged view applies the limit again on read if needed.
    pub fn prune_own_history(&self, limit: usize) -> io::Result<usize> {
        let segment = self.own_history_segment();
        if !segment.exists() {
            return Ok(0);
        }
        let mut kept_lines: Vec<String> = Vec::new();
        let mut history_count = 0usize;
        let file = File::open(&segment)?;
        for line in BufReader::new(file).lines() {
            let line = line?;
            if line.trim().is_empty() {
                continue;
            }
            let is_history = decode_object(&line)
                .ok()
                .and_then(|object| {
                    object
                        .get("kind")
                        .and_then(|v| v.as_str())
                        .map(|kind| kind == "history")
                })
                .unwrap_or(false);
            if is_history {
                history_count += 1;
            }
            kept_lines.push(line);
        }
        if history_count <= limit {
            return Ok(0);
        }
        let mut to_drop = history_count - limit;
        let mut remaining: Vec<String> = Vec::new();
        for line in kept_lines {
            let is_history = decode_object(&line)
                .ok()
                .and_then(|object| {
                    object
                        .get("kind")
                        .and_then(|v| v.as_str())
                        .map(|kind| kind == "history")
                })
                .unwrap_or(false);
            if is_history && to_drop > 0 {
                to_drop -= 1;
                continue;
            }
            remaining.push(line);
        }
        let removed = history_count - limit;
        let mut contents = remaining.join("\n");
        if !contents.is_empty() {
            contents.push('\n');
        }
        atomic_write(&segment, contents.as_bytes())?;
        Ok(removed)
    }

    /// Append an observation metadata event to the per-execution file.
    pub fn append_observation(&self, event: &ObservationEvent) -> io::Result<()> {
        let path = self
            .observation_index_dir()
            .join(format!("{}.jsonl", sanitize_id(event.execution_id())));
        append_line(&path, &event.to_line())
    }

    /// Append one chunk record to the per-execution chunk file.
    pub fn append_chunk(&self, record: &ChunkRecord) -> io::Result<()> {
        append_line(&self.chunk_path(record.execution_id()), &record.to_line())
    }

    /// Read all chunk records for one execution, in file order.
    pub fn read_chunks(&self, execution_id: &str) -> io::Result<Vec<ChunkRecord>> {
        let path = self.chunk_path(execution_id);
        if !path.exists() {
            return Ok(Vec::new());
        }
        let mut records = Vec::new();
        let file = File::open(&path)?;
        for line in BufReader::new(file).lines() {
            let line = line?;
            if line.trim().is_empty() {
                continue;
            }
            if let Ok(object) = decode_object(&line) {
                if let Some(record) = ChunkRecord::from_object(&object) {
                    records.push(record);
                }
            }
        }
        Ok(records)
    }

    /// Total bytes currently used by chunk files.
    pub fn chunk_total_bytes(&self) -> io::Result<u64> {
        let mut total = 0u64;
        for path in list_jsonl_files(&self.chunk_dir())? {
            total += fs::metadata(&path).map(|meta| meta.len()).unwrap_or(0);
        }
        Ok(total)
    }

    /// Clean up chunk files.
    ///
    /// - Files older than `max_age` are removed (covers abnormal
    ///   termination leftovers and the body-saving-off case, where
    ///   chunk files are temporary display data).
    /// - If the remaining total still exceeds `total_cap_bytes`,
    ///   oldest files are removed first until under the cap. This
    ///   bounds simultaneous executions as well.
    ///
    /// Returns the number of files removed.
    pub fn cleanup_chunks(
        &self,
        now: SystemTime,
        max_age: Duration,
        total_cap_bytes: u64,
    ) -> io::Result<usize> {
        let mut files: Vec<(PathBuf, SystemTime, u64)> = Vec::new();
        for path in list_jsonl_files(&self.chunk_dir())? {
            let meta = fs::metadata(&path)?;
            let modified = meta.modified().unwrap_or(now);
            files.push((path, modified, meta.len()));
        }
        files.sort_by_key(|(_, modified, _)| *modified);
        let mut removed = 0usize;
        let mut total: u64 = files.iter().map(|(_, _, len)| len).sum();
        let mut survivors: Vec<(PathBuf, u64)> = Vec::new();
        for (path, modified, len) in files {
            let expired = now
                .duration_since(modified)
                .map(|age| age > max_age)
                .unwrap_or(false);
            if expired {
                fs::remove_file(&path)?;
                total = total.saturating_sub(len);
                removed += 1;
            } else {
                survivors.push((path, len));
            }
        }
        for (path, len) in survivors {
            if total <= total_cap_bytes {
                break;
            }
            fs::remove_file(&path)?;
            total = total.saturating_sub(len);
            removed += 1;
        }
        Ok(removed)
    }

    /// Apply the log policy's retention rules to chunk files.
    ///
    /// Body saving off: chunk files are temporary, so anything older
    /// than `temporary_grace` is removed. Body saving on: keep up to
    /// the total cap and the retention age from the policy values
    /// passed in (provisional numbers, see design document).
    pub fn apply_chunk_retention(
        &self,
        policy: &LogPolicy,
        now: SystemTime,
        temporary_grace: Duration,
        retention_age: Duration,
    ) -> io::Result<usize> {
        match policy.output_body {
            OutputBodyPolicy::Disabled => self.cleanup_chunks(now, temporary_grace, u64::MAX),
            OutputBodyPolicy::Capped { total_bytes, .. } => {
                self.cleanup_chunks(now, retention_age, total_bytes)
            }
        }
    }

    /// Remove observation index files older than `max_age`.
    /// Returns the number of files removed.
    pub fn cleanup_observations(&self, now: SystemTime, max_age: Duration) -> io::Result<usize> {
        let mut removed = 0usize;
        for path in list_jsonl_files(&self.observation_index_dir())? {
            let modified = fs::metadata(&path)
                .and_then(|meta| meta.modified())
                .unwrap_or(now);
            let expired = now
                .duration_since(modified)
                .map(|age| age > max_age)
                .unwrap_or(false);
            if expired {
                fs::remove_file(&path)?;
                removed += 1;
            }
        }
        Ok(removed)
    }

    /// Apply the full log-retention policy from settings (M7):
    /// chunk cleanup (temporary grace when body saving is off,
    /// retention age plus total cap when on), observation index
    /// expiry, and pruning this writer's own history segment to
    /// the configured limit. Other writers' history segments are
    /// never rewritten (M1 concurrency decision); each writer
    /// prunes its own segment when it next runs retention.
    pub fn apply_log_retention(
        &self,
        settings: &AppSettings,
        now: SystemTime,
    ) -> io::Result<RetentionReport> {
        let policy = settings.log_policy();
        // Body saving off: chunk files are temporary display data.
        // Keep a one-day grace so a just-finished run stays
        // viewable, then reclaim. Provisional value.
        let temporary_grace = Duration::from_secs(86_400);
        let chunks_removed =
            self.apply_chunk_retention(&policy, now, temporary_grace, settings.retention_age())?;
        let observations_removed = self.cleanup_observations(now, settings.retention_age())?;
        let history_pruned = self.prune_own_history(policy.history_limit)?;
        Ok(RetentionReport {
            chunks_removed,
            observations_removed,
            history_pruned,
        })
    }
}

/// Outcome of one retention pass (M7 log operations).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct RetentionReport {
    pub chunks_removed: usize,
    pub observations_removed: usize,
    pub history_pruned: usize,
}

fn list_jsonl_files(dir: &Path) -> io::Result<Vec<PathBuf>> {
    if !dir.exists() {
        return Ok(Vec::new());
    }
    let mut paths: Vec<PathBuf> = Vec::new();
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        if path.extension().is_some_and(|ext| ext == "jsonl") {
            paths.push(path);
        }
    }
    paths.sort();
    Ok(paths)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static COUNTER: AtomicUsize = AtomicUsize::new(0);

    fn temp_store(writer: &str) -> (PathBuf, DataStore) {
        let unique = format!(
            "termlink-core-test-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::SeqCst)
        );
        let root = std::env::temp_dir().join(unique);
        let _ = fs::remove_dir_all(&root);
        (root.clone(), DataStore::new(root, writer))
    }

    fn record(id: &str, ts_ms: i64, command: &str) -> HistoryRecord {
        HistoryRecord {
            id: id.into(),
            ts_ms,
            project_id: "p1".into(),
            tab_id: "t1".into(),
            shell: "pwsh".into(),
            cwd_before: "C:\\work".into(),
            command: command.into(),
            rewritten_command: String::new(),
            exit_code: Some(0),
            source: "manual".into(),
            pinned: false,
        }
    }

    #[test]
    fn parallel_writers_merge_without_loss() {
        let (root, _) = temp_store("main");
        let mut handles = Vec::new();
        for writer in 0..8 {
            let root = root.clone();
            handles.push(std::thread::spawn(move || {
                let store = DataStore::new(root, format!("writer-{writer}"));
                for index in 0..25 {
                    store
                        .append_history(&record(
                            &format!("w{writer}-{index}"),
                            (writer * 100 + index) as i64,
                            "Write-Output '日本語'",
                        ))
                        .unwrap();
                }
            }));
        }
        for handle in handles {
            handle.join().unwrap();
        }
        let reader = DataStore::new(&root, "reader");
        let read = reader.read_history().unwrap();
        assert_eq!(read.records.len(), 200);
        assert_eq!(read.corrupt_lines, 0);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn tombstone_deletion_honoured_across_segments() {
        let (root, store_a) = temp_store("a");
        let store_b = DataStore::new(&root, "b");
        store_a.append_history(&record("1", 1, "one")).unwrap();
        store_b.append_history(&record("2", 2, "two")).unwrap();
        store_b.delete_history("1").unwrap();
        let read = store_a.read_history().unwrap();
        assert_eq!(read.records.len(), 1);
        assert_eq!(read.records[0].id, "2");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn corrupt_lines_are_counted_not_fatal() {
        let (root, store) = temp_store("a");
        store.append_history(&record("1", 1, "one")).unwrap();
        append_line(
            &store.own_history_segment(),
            "{\"kind\":\"history\",\"id\":",
        )
        .unwrap();
        let read = store.read_history().unwrap();
        assert_eq!(read.records.len(), 1);
        assert_eq!(read.corrupt_lines, 1);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn prune_own_history_keeps_newest() {
        let (root, store) = temp_store("a");
        for index in 0..10 {
            store
                .append_history(&record(&index.to_string(), index, "cmd"))
                .unwrap();
        }
        assert_eq!(store.prune_own_history(3).unwrap(), 7);
        let read = store.read_history().unwrap();
        assert_eq!(read.records.len(), 3);
        assert_eq!(read.records[0].id, "7");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn chunk_records_round_trip_with_gap() {
        let (root, store) = temp_store("a");
        store
            .append_chunk(&ChunkRecord::Data {
                execution_id: "exec-1".into(),
                seq: 0,
                stream: "stdout".into(),
                data: vec![0, 159, 146, 150],
            })
            .unwrap();
        store
            .append_chunk(&ChunkRecord::Gap {
                execution_id: "exec-1".into(),
                from_seq: 1,
                to_seq: 3,
                reason: "queue_overflow".into(),
            })
            .unwrap();
        let records = store.read_chunks("exec-1").unwrap();
        assert_eq!(records.len(), 2);
        match &records[0] {
            ChunkRecord::Data { data, .. } => assert_eq!(data, &vec![0, 159, 146, 150]),
            other => panic!("unexpected record: {other:?}"),
        }
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn cleanup_removes_expired_and_over_cap_oldest_first() {
        let (root, store) = temp_store("a");
        for index in 0..3 {
            store
                .append_chunk(&ChunkRecord::Data {
                    execution_id: format!("exec-{index}"),
                    seq: 0,
                    stream: "stdout".into(),
                    data: vec![b'x'; 100],
                })
                .unwrap();
        }
        // Nothing expired, cap forces oldest out.
        let removed = store
            .cleanup_chunks(SystemTime::now(), Duration::from_secs(3600), 10)
            .unwrap();
        assert!(removed >= 2);
        assert!(store.chunk_total_bytes().unwrap() <= 10 || removed == 3);
        // Everything expired.
        let removed = store
            .cleanup_chunks(
                SystemTime::now() + Duration::from_secs(7200),
                Duration::from_secs(3600),
                u64::MAX,
            )
            .unwrap();
        assert_eq!(store.chunk_total_bytes().unwrap(), 0);
        let _ = removed;
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn recording_filter_excludes() {
        let filter = RecordingFilter {
            paused: false,
            excluded_projects: vec!["secret-project".into()],
            excluded_substrings: vec!["--credential".into()],
        };
        assert!(filter.should_record("p1", "git status"));
        assert!(!filter.should_record("secret-project", "git status"));
        assert!(!filter.should_record("p1", "login --credential dummy"));
        let paused = RecordingFilter {
            paused: true,
            ..Default::default()
        };
        assert!(!paused.should_record("p1", "git status"));
    }

    #[test]
    fn atomic_write_replaces_without_torn_file() {
        let (root, store) = temp_store("a");
        atomic_write(&store.state_path(), b"{\"v\":1}").unwrap();
        atomic_write(&store.state_path(), b"{\"v\":2}").unwrap();
        assert_eq!(fs::read_to_string(store.state_path()).unwrap(), "{\"v\":2}");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn pin_and_filter_round_trip() {
        let (root, store) = temp_store("writer-a");
        store.append_history(&record("1", 1, "git status")).unwrap();
        store.append_history(&record("2", 2, "cargo test")).unwrap();
        store.pin_history("1", true, 10).unwrap();
        let read = store.read_history().unwrap();
        assert!(read.records.iter().find(|r| r.id == "1").unwrap().pinned);
        store.pin_history("1", false, 11).unwrap();
        let read = store.read_history().unwrap();
        assert!(!read.records.iter().find(|r| r.id == "1").unwrap().pinned);

        let filter = RecordingFilter {
            paused: true,
            excluded_projects: vec!["secret-proj".into()],
            excluded_substrings: vec!["token".into(), "日本語".into()],
        };
        store.save_recording_filter(&filter).unwrap();
        assert_eq!(store.load_recording_filter(), filter);
        assert!(!filter.should_record("proj", "git status"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn apply_log_retention_cleans_chunks_observations_and_history() {
        let (root, store) = temp_store("a");
        for index in 0..5 {
            store
                .append_history(&record(&index.to_string(), index, "cmd"))
                .unwrap();
        }
        store
            .append_chunk(&ChunkRecord::Data {
                execution_id: "exec-old".into(),
                seq: 0,
                stream: "stdout".into(),
                data: vec![b'x'; 10],
            })
            .unwrap();
        store
            .append_observation(&ObservationEvent::Start {
                execution_id: "exec-old".into(),
                ts_ms: 0,
                command: "cmd".into(),
                cwd: "C:\\work".into(),
                project_id: "p1".into(),
                shell: "pwsh".into(),
            })
            .unwrap();
        let settings = AppSettings {
            history_limit: 2,
            retention_days: 30,
            ..AppSettings::default()
        };
        // Far future: temporary chunks (body saving off, one-day
        // grace) and observations (30-day retention) both expire.
        let report = store
            .apply_log_retention(
                &settings,
                SystemTime::now() + Duration::from_secs(40 * 86_400),
            )
            .unwrap();
        assert_eq!(report.chunks_removed, 1);
        assert_eq!(report.observations_removed, 1);
        assert_eq!(report.history_pruned, 3);
        assert_eq!(store.read_history().unwrap().records.len(), 2);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn search_history_filters_and_sorts_pinned_first() {
        let mut a = record("1", 1, "git status");
        a.pinned = true;
        let b = record("2", 5, "git log");
        let mut c = record("3", 9, "cargo test");
        c.source = "codex".into();
        let records = vec![a, b, c];
        let hits = search_history(&records, "GIT", "");
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].id, "1");
        let hits = search_history(&records, "", "codex");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].id, "3");
    }

    #[test]
    fn history_tab_filter_accepts_stable_and_legacy_ids() {
        let mut a = record("1", 1, "git status");
        a.tab_id = "human:s-1".into();
        let mut b = record("2", 5, "git log");
        // Legacy record: tab_id is the bare session id.
        b.tab_id = "s-1".into();
        let mut c = record("3", 9, "cargo test");
        c.tab_id = "human:s-2".into();
        let records = vec![a, b, c];
        let accepted = vec!["human:s-1".to_string(), "s-1".to_string()];
        let hits = filter_history_by_tab_ids(search_history(&records, "", ""), &accepted);
        assert_eq!(hits.len(), 2);
        assert!(hits.iter().all(|hit| hit.id != "3"));
        // Empty accepted list disables the filter.
        let hits = filter_history_by_tab_ids(search_history(&records, "", ""), &[]);
        assert_eq!(hits.len(), 3);
    }
}

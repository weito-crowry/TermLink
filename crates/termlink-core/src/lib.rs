//! TermLink core types.
//!
//! This crate owns configuration, history, observation and log-policy
//! types shared by the GUI, the command proxy and the hook handler.
//! M1 adds the on-disk data foundation: per-writer history segments,
//! per-execution observation and chunk files, a bounded non-blocking
//! chunk recording queue, retention cleanup and recording exclusion.
//! See `store` for the multi-writer concurrency decision.

pub mod chunk_queue;
pub mod json;
pub mod settings;
pub mod startup_script;
pub mod store;
pub mod tab_restore;

pub use chunk_queue::{ChunkQueue, ChunkQueueConfig, ChunkQueueStats};
pub use settings::{load_settings, save_settings, settings_path, AppSettings};
pub use startup_script::{
    delete_startup_script, parse_startup_scripts, set_startup_script, startup_script_for,
    startup_scripts_path, validate_startup_script_body, validate_startup_script_path,
    StartupScript, StartupScriptKind, MAX_STARTUP_SCRIPT_BODY_BYTES, STARTUP_SCRIPTS_FILE_NAME,
};
pub use store::{
    atomic_write, filter_history_by_tab_ids, search_history, ChunkRecord, DataStore, HistoryRead,
    HistoryRecord, ObservationEvent, RecordingFilter, RetentionReport,
};
pub use tab_restore::{
    apply_env_diff, compute_env_diff, delete_tab_restore, is_diff_excluded_name,
    is_secret_env_name, load_tab_restore, resolve_restore_cwd, safe_tab_file_stem,
    save_tab_restore, tab_restore_path, CwdResolution, EnvChangeKind, EnvDiffEntry,
    ExcludedEnvEntry, TabRestoreState, SECRET_ENV_PATTERNS,
};

/// How command output bodies are recorded.
///
/// The design default is to not persist output bodies. Recording can be
/// enabled with explicit caps so a single runaway command cannot fill
/// the disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputBodyPolicy {
    /// Display only; do not persist the output body.
    Disabled,
    /// Persist with per-run and total caps, in bytes.
    Capped {
        per_run_bytes: u64,
        total_bytes: u64,
    },
}

impl Default for OutputBodyPolicy {
    fn default() -> Self {
        OutputBodyPolicy::Disabled
    }
}

/// Log recording policy.
///
/// History (commands), observation events and output bodies are
/// recorded separately and configured separately.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LogPolicy {
    /// Maximum number of history entries kept.
    pub history_limit: usize,
    /// Output body recording policy.
    pub output_body: OutputBodyPolicy,
    /// Whether recording can be paused or excluded per project.
    pub allow_recording_opt_out: bool,
}

impl Default for LogPolicy {
    fn default() -> Self {
        LogPolicy {
            history_limit: 20_000,
            output_body: OutputBodyPolicy::Disabled,
            allow_recording_opt_out: true,
        }
    }
}

/// A single executed command, as recorded in history and observation
/// metadata. The output body itself is stored separately, if at all.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecutionRecord {
    /// Unique id for this execution; required on every chunk record.
    pub execution_id: String,
    /// The command line as executed.
    pub command: String,
    /// Working directory the command ran in.
    pub cwd: String,
    /// Exit code, once the command has finished.
    pub exit_code: Option<i32>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_body_is_disabled_by_default() {
        assert_eq!(LogPolicy::default().output_body, OutputBodyPolicy::Disabled);
    }

    #[test]
    fn recording_opt_out_is_allowed_by_default() {
        assert!(LogPolicy::default().allow_recording_opt_out);
    }
}

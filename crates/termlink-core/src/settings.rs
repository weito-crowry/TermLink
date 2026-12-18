//! Application settings (M7): one flat JSON file in the data
//! directory, written only by the GUI and read by the GUI, Core
//! and Proxy.
//!
//! Every numeric default here is provisional: the values come from
//! the design document's recommendations and have not been
//! finalised with the user. They are exposed as settings so the
//! user can change them without a rebuild; the defaults stay the
//! provisional values until the user decides otherwise.
//!
//! A broken settings file never blocks startup: loading falls
//! back to defaults and reports the error, and the next save
//! keeps a `.broken` copy of the unreadable file instead of
//! silently destroying it.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::json::{decode_object, encode_object, JsonValue};
use crate::store::atomic_write;
use crate::{LogPolicy, OutputBodyPolicy};

/// Settings file name inside the data directory.
pub const SETTINGS_FILE_NAME: &str = "settings.json";

/// Provisional default install directory shown in settings (M8
/// distribution decides the final placement). Stored literally;
/// environment variables are expanded only for display.
pub const DEFAULT_EXE_INSTALL_DIR: &str = "%LOCALAPPDATA%\\TermLink\\bin";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppSettings {
    /// Terminal font size in tenths of a point (140 = 14.0).
    pub font_size_tenths: i64,
    /// `dark` or `light`.
    pub theme: String,
    /// Right click pastes, or copies when text is selected
    /// (M3 proposal, final specification undecided).
    pub right_click_paste: bool,
    /// Maximum history entries kept (provisional: 20,000).
    pub history_limit: i64,
    /// Persist output bodies at all (provisional default: off;
    /// chunk files stay temporary display data).
    pub output_body_enabled: bool,
    /// Per-run output body cap in bytes (provisional: 1 MiB).
    pub output_body_per_run_bytes: i64,
    /// Total output body cap in bytes (provisional: 256 MiB).
    pub output_body_total_bytes: i64,
    /// Retention age for recorded bodies and observations in
    /// days (provisional: 30).
    pub retention_days: i64,
    /// Keep Core running with no sessions and no GUI connection.
    /// Provisional default: off (start on demand, exit when idle).
    pub core_resident: bool,
    /// Keep finished Codex tabs visible (subject to the
    /// aggregation caps). Provisional default: on.
    pub keep_finished_codex_tabs: bool,
    /// Automatic tab aggregation: finished sessions shorter than
    /// this count as short-lived (provisional: 5,000 ms).
    pub short_lived_ms: i64,
    /// Finished-only Codex tabs kept visible (provisional: 20).
    pub max_finished_tabs: i64,
    /// Sessions listed per automatic tab (provisional: 50).
    pub max_sessions_per_tab: i64,
    /// Human input lease TTL in seconds (provisional: 120).
    pub lease_ttl_secs: i64,
    /// Ask for confirmation before interrupting a Codex session
    /// (provisional default: on).
    pub interrupt_confirm: bool,
    /// Preferred executable install directory (provisional).
    pub exe_install_dir: String,
    /// Last selected project id, restored on startup.
    pub active_project_id: String,
    /// Last selected tab id within the active project.
    pub active_tab_id: String,
    /// Hidden Codex tab ids, persisted across restarts.
    pub hidden_tab_ids: Vec<String>,
}

impl Default for AppSettings {
    fn default() -> Self {
        AppSettings {
            font_size_tenths: 140,
            theme: "dark".into(),
            right_click_paste: true,
            history_limit: 20_000,
            output_body_enabled: false,
            output_body_per_run_bytes: 1024 * 1024,
            output_body_total_bytes: 256 * 1024 * 1024,
            retention_days: 30,
            core_resident: false,
            keep_finished_codex_tabs: true,
            short_lived_ms: 5_000,
            max_finished_tabs: 20,
            max_sessions_per_tab: 50,
            lease_ttl_secs: 120,
            interrupt_confirm: true,
            exe_install_dir: DEFAULT_EXE_INSTALL_DIR.into(),
            active_project_id: String::new(),
            active_tab_id: String::new(),
            hidden_tab_ids: Vec::new(),
        }
    }
}

impl AppSettings {
    /// Clamp every value into a sane range so a hand-edited or
    /// stale file cannot produce absurd behaviour.
    pub fn sanitized(mut self) -> Self {
        self.font_size_tenths = self.font_size_tenths.clamp(80, 320);
        if self.theme != "light" {
            self.theme = "dark".into();
        }
        self.history_limit = self.history_limit.clamp(0, 1_000_000);
        self.output_body_per_run_bytes = self.output_body_per_run_bytes.clamp(0, 1 << 31);
        self.output_body_total_bytes = self.output_body_total_bytes.clamp(0, 1 << 36);
        self.retention_days = self.retention_days.clamp(0, 3650);
        self.short_lived_ms = self.short_lived_ms.clamp(0, 3_600_000);
        self.max_finished_tabs = self.max_finished_tabs.clamp(0, 1000);
        self.max_sessions_per_tab = self.max_sessions_per_tab.clamp(1, 10_000);
        self.lease_ttl_secs = self.lease_ttl_secs.clamp(5, 86_400);
        if self.exe_install_dir.trim().is_empty() {
            self.exe_install_dir = DEFAULT_EXE_INSTALL_DIR.into();
        }
        self.hidden_tab_ids.retain(|id| !id.is_empty());
        self.hidden_tab_ids.sort();
        self.hidden_tab_ids.dedup();
        self
    }

    pub fn font_size(&self) -> f32 {
        self.font_size_tenths as f32 / 10.0
    }

    /// Log policy derived from these settings.
    pub fn log_policy(&self) -> LogPolicy {
        LogPolicy {
            history_limit: self.history_limit.max(0) as usize,
            output_body: if self.output_body_enabled {
                OutputBodyPolicy::Capped {
                    per_run_bytes: self.output_body_per_run_bytes.max(0) as u64,
                    total_bytes: self.output_body_total_bytes.max(0) as u64,
                }
            } else {
                OutputBodyPolicy::Disabled
            },
            allow_recording_opt_out: true,
        }
    }

    /// Retention age as a duration. Zero days means keep nothing
    /// beyond the temporary grace handled by the caller.
    pub fn retention_age(&self) -> Duration {
        Duration::from_secs((self.retention_days.max(0) as u64).saturating_mul(86_400))
    }

    pub fn lease_ttl(&self) -> Duration {
        Duration::from_secs(self.lease_ttl_secs.max(1) as u64)
    }

    /// Finished Codex tabs actually kept visible: the keep toggle
    /// gates the aggregation cap.
    pub fn effective_max_finished_tabs(&self) -> usize {
        if self.keep_finished_codex_tabs {
            self.max_finished_tabs.max(0) as usize
        } else {
            0
        }
    }

    pub fn to_line(&self) -> String {
        encode_object(&[
            ("kind", JsonValue::Str("settings".into())),
            ("version", JsonValue::Int(1)),
            ("font_size_tenths", JsonValue::Int(self.font_size_tenths)),
            ("theme", JsonValue::Str(self.theme.clone())),
            ("right_click_paste", JsonValue::Bool(self.right_click_paste)),
            ("history_limit", JsonValue::Int(self.history_limit)),
            (
                "output_body_enabled",
                JsonValue::Bool(self.output_body_enabled),
            ),
            (
                "output_body_per_run_bytes",
                JsonValue::Int(self.output_body_per_run_bytes),
            ),
            (
                "output_body_total_bytes",
                JsonValue::Int(self.output_body_total_bytes),
            ),
            ("retention_days", JsonValue::Int(self.retention_days)),
            ("core_resident", JsonValue::Bool(self.core_resident)),
            (
                "keep_finished_codex_tabs",
                JsonValue::Bool(self.keep_finished_codex_tabs),
            ),
            ("short_lived_ms", JsonValue::Int(self.short_lived_ms)),
            ("max_finished_tabs", JsonValue::Int(self.max_finished_tabs)),
            (
                "max_sessions_per_tab",
                JsonValue::Int(self.max_sessions_per_tab),
            ),
            ("lease_ttl_secs", JsonValue::Int(self.lease_ttl_secs)),
            ("interrupt_confirm", JsonValue::Bool(self.interrupt_confirm)),
            (
                "exe_install_dir",
                JsonValue::Str(self.exe_install_dir.clone()),
            ),
            (
                "active_project_id",
                JsonValue::Str(self.active_project_id.clone()),
            ),
            ("active_tab_id", JsonValue::Str(self.active_tab_id.clone())),
            (
                "hidden_tab_ids",
                JsonValue::Str(self.hidden_tab_ids.join("\n")),
            ),
        ])
    }

    /// Parse one settings line. Unknown fields are ignored and
    /// missing fields fall back to defaults, so older or newer
    /// files stay readable.
    pub fn from_line(line: &str) -> Result<AppSettings, String> {
        let object = decode_object(line.trim()).map_err(|error| error.to_string())?;
        if let Some(kind) = object.get("kind").and_then(|value| value.as_str()) {
            if kind != "settings" {
                return Err(format!("unexpected settings kind: {kind}"));
            }
        }
        let defaults = AppSettings::default();
        let int = |key: &str, fallback: i64| {
            object
                .get(key)
                .and_then(|value| value.as_int())
                .unwrap_or(fallback)
        };
        let boolean = |key: &str, fallback: bool| match object.get(key) {
            Some(JsonValue::Bool(value)) => *value,
            _ => fallback,
        };
        let text = |key: &str, fallback: &str| {
            object
                .get(key)
                .and_then(|value| value.as_str())
                .map(str::to_string)
                .unwrap_or_else(|| fallback.to_string())
        };
        let hidden = object
            .get("hidden_tab_ids")
            .and_then(|value| value.as_str())
            .map(|joined| {
                joined
                    .lines()
                    .map(|item| item.trim().to_string())
                    .filter(|item| !item.is_empty())
                    .collect()
            })
            .unwrap_or_default();
        Ok(AppSettings {
            font_size_tenths: int("font_size_tenths", defaults.font_size_tenths),
            theme: text("theme", &defaults.theme),
            right_click_paste: boolean("right_click_paste", defaults.right_click_paste),
            history_limit: int("history_limit", defaults.history_limit),
            output_body_enabled: boolean("output_body_enabled", defaults.output_body_enabled),
            output_body_per_run_bytes: int(
                "output_body_per_run_bytes",
                defaults.output_body_per_run_bytes,
            ),
            output_body_total_bytes: int(
                "output_body_total_bytes",
                defaults.output_body_total_bytes,
            ),
            retention_days: int("retention_days", defaults.retention_days),
            core_resident: boolean("core_resident", defaults.core_resident),
            keep_finished_codex_tabs: boolean(
                "keep_finished_codex_tabs",
                defaults.keep_finished_codex_tabs,
            ),
            short_lived_ms: int("short_lived_ms", defaults.short_lived_ms),
            max_finished_tabs: int("max_finished_tabs", defaults.max_finished_tabs),
            max_sessions_per_tab: int("max_sessions_per_tab", defaults.max_sessions_per_tab),
            lease_ttl_secs: int("lease_ttl_secs", defaults.lease_ttl_secs),
            interrupt_confirm: boolean("interrupt_confirm", defaults.interrupt_confirm),
            exe_install_dir: text("exe_install_dir", &defaults.exe_install_dir),
            active_project_id: text("active_project_id", ""),
            active_tab_id: text("active_tab_id", ""),
            hidden_tab_ids: hidden,
        }
        .sanitized())
    }
}

/// Settings path inside a data directory.
pub fn settings_path(data_dir: &Path) -> PathBuf {
    data_dir.join(SETTINGS_FILE_NAME)
}

/// Load settings from a data directory. A missing file yields
/// defaults with no error; an unreadable or broken file yields
/// defaults plus a human-readable error so the GUI can surface it
/// instead of failing to start.
pub fn load_settings(data_dir: &Path) -> (AppSettings, Option<String>) {
    let path = settings_path(data_dir);
    match fs::read_to_string(&path) {
        Ok(text) => {
            let line = text.lines().next().unwrap_or("").trim();
            if line.is_empty() {
                return (AppSettings::default(), None);
            }
            match AppSettings::from_line(line) {
                Ok(settings) => (settings, None),
                Err(error) => (
                    AppSettings::default(),
                    Some(format!(
                        "設定ファイルを読めませんでした（既定値で起動）: {error}"
                    )),
                ),
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            (AppSettings::default(), None)
        }
        Err(error) => (
            AppSettings::default(),
            Some(format!(
                "設定ファイルを読めませんでした（既定値で起動）: {error}"
            )),
        ),
    }
}

/// Save settings atomically. If the existing file is unreadable,
/// a timestamped `.broken` copy is kept before overwriting.
pub fn save_settings(data_dir: &Path, settings: &AppSettings) -> std::io::Result<()> {
    let path = settings_path(data_dir);
    if let Ok(existing) = fs::read_to_string(&path) {
        let line = existing.lines().next().unwrap_or("").trim();
        if !line.is_empty() && AppSettings::from_line(line).is_err() {
            let stamp = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|duration| duration.as_secs())
                .unwrap_or(0);
            let backup = data_dir.join(format!("{SETTINGS_FILE_NAME}.broken-{stamp}"));
            let _ = fs::copy(&path, backup);
        }
    }
    let contents = format!("{}\n", settings.clone().sanitized().to_line());
    atomic_write(&path, contents.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static COUNTER: AtomicUsize = AtomicUsize::new(0);

    fn temp_dir() -> PathBuf {
        let unique = format!(
            "termlink-settings-test-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::SeqCst)
        );
        let dir = std::env::temp_dir().join(unique);
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn defaults_are_the_provisional_values() {
        let settings = AppSettings::default();
        assert_eq!(settings.history_limit, 20_000);
        assert!(!settings.output_body_enabled);
        assert_eq!(settings.output_body_per_run_bytes, 1024 * 1024);
        assert_eq!(settings.output_body_total_bytes, 256 * 1024 * 1024);
        assert_eq!(settings.retention_days, 30);
        assert!(settings.right_click_paste);
        assert!(!settings.core_resident);
        assert_eq!(settings.short_lived_ms, 5_000);
        assert_eq!(settings.max_finished_tabs, 20);
        assert_eq!(settings.max_sessions_per_tab, 50);
        assert_eq!(settings.lease_ttl_secs, 120);
        assert!(settings.interrupt_confirm);
        assert_eq!(settings.exe_install_dir, DEFAULT_EXE_INSTALL_DIR);
        assert_eq!(
            settings.log_policy().output_body,
            OutputBodyPolicy::Disabled
        );
    }

    #[test]
    fn round_trip_preserves_every_field() {
        let settings = AppSettings {
            font_size_tenths: 165,
            theme: "light".into(),
            right_click_paste: false,
            history_limit: 500,
            output_body_enabled: true,
            output_body_per_run_bytes: 2048,
            output_body_total_bytes: 4096,
            retention_days: 7,
            core_resident: true,
            keep_finished_codex_tabs: false,
            short_lived_ms: 1000,
            max_finished_tabs: 3,
            max_sessions_per_tab: 9,
            lease_ttl_secs: 60,
            interrupt_confirm: false,
            exe_install_dir: "D:\\TermLink\\bin".into(),
            active_project_id: "proj-a".into(),
            active_tab_id: "tab-1".into(),
            hidden_tab_ids: vec!["tab-x".into(), "tab-y".into()],
        };
        let parsed = AppSettings::from_line(&settings.to_line()).unwrap();
        assert_eq!(parsed, settings);
        assert_eq!(parsed.effective_max_finished_tabs(), 0);
        assert_eq!(
            parsed.log_policy().output_body,
            OutputBodyPolicy::Capped {
                per_run_bytes: 2048,
                total_bytes: 4096
            }
        );
    }

    #[test]
    fn missing_fields_fall_back_and_values_clamp() {
        let parsed = AppSettings::from_line(
            "{\"kind\":\"settings\",\"font_size_tenths\":9999,\"lease_ttl_secs\":1,\"theme\":\"neon\"}",
        )
        .unwrap();
        assert_eq!(parsed.font_size_tenths, 320);
        assert_eq!(parsed.lease_ttl_secs, 5);
        assert_eq!(parsed.theme, "dark");
        assert_eq!(parsed.history_limit, 20_000);
    }

    #[test]
    fn broken_file_loads_defaults_and_save_keeps_backup() {
        let dir = temp_dir();
        fs::create_dir_all(&dir).unwrap();
        fs::write(settings_path(&dir), "not json at all\n").unwrap();
        let (settings, error) = load_settings(&dir);
        assert_eq!(settings, AppSettings::default());
        assert!(error.is_some());

        let changed = AppSettings {
            history_limit: 42,
            ..AppSettings::default()
        };
        save_settings(&dir, &changed).unwrap();
        let (reloaded, error) = load_settings(&dir);
        assert!(error.is_none());
        assert_eq!(reloaded.history_limit, 42);
        let backups: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(|entry| entry.ok())
            .filter(|entry| entry.file_name().to_string_lossy().contains(".broken-"))
            .collect();
        assert_eq!(backups.len(), 1);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_file_is_defaults_without_error() {
        let dir = temp_dir();
        let (settings, error) = load_settings(&dir);
        assert_eq!(settings, AppSettings::default());
        assert!(error.is_none());
    }
}

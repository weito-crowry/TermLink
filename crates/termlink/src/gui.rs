//! TermLink GUI: projects, tabs and terminal sessions.
//!
//! A project groups tabs (R02). Since N3 human tabs are owned
//! by Core and rendered from a local mirror, so they survive
//! GUI restarts; Codex executions appear as automatic tabs in
//! the same tab space without stealing focus. When Core is
//! unreachable the GUI degrades to local ConPTY sessions.
//! Codex tab input follows the N4 lease: typing is refused
//! unless a human explicitly holds the lease, held Codex input
//! is decided item by item, and interrupt needs confirmation.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::mpsc::Sender;
use std::time::Instant;

use eframe::egui;
use termlink_host::{SessionKind, SessionRecord, SessionState, SnapshotBundle, TabGroup};
use termlink_terminal::paste::{confirmed_paste_bytes, prepare_paste, PasteAction};
use termlink_terminal::session::SessionConfig;
use termlink_terminal::widget;
use termlink_terminal::{
    encode_key, Point, SelectionType, Session, Side, TermMode, TerminalSize, ViewSession,
};

use termlink_core::settings::{load_settings, merge_settings, save_settings};
use termlink_core::{
    delete_startup_script, delete_tab_restore, filter_history_by_tab_ids, load_tab_restore,
    resolve_restore_cwd, safe_tab_file_stem, save_tab_restore, search_history, set_startup_script,
    startup_script_for, tab_restore_path, validate_startup_script_body,
    validate_startup_script_path, AppSettings, DataStore, EnvChangeKind, HistoryRecord,
    RecordingFilter, StartupScript, StartupScriptKind, TabRestoreState,
    MAX_STARTUP_SCRIPT_BODY_BYTES, SECRET_ENV_PATTERNS,
};

use termlink_proxy::registration::{check, register, unregister, RegistrationOptions};

use crate::core_gui::{CoreCommand, CoreEvent, CoreLink, HeldItem};

/// Shell integration script embedded in the exe (M4); written
/// under the data directory for local-fallback sessions. Core
/// sessions get the same script from the Core side.
const PWSH_INIT: &str = include_str!("../../../shell/pwsh-init.ps1");

/// Explicit UI palette for bars painted outside themed panels.
///
/// The root Ui background stays dark in both themes (the terminal
/// backdrop), while menu/status panels and windows follow the UI
/// theme. Anything drawn directly on the root background with
/// theme default text therefore sank into black in the light
/// theme (tab bar, 2026-12-19 feedback). Bars now paint an
/// explicit fill and force explicit text/selection colours, and
/// accent colours are chosen per theme instead of fixed bright
/// values that wash out on light fills.
fn bar_fill(dark_mode: bool) -> egui::Color32 {
    if dark_mode {
        egui::Color32::from_rgb(0x23, 0x23, 0x23)
    } else {
        egui::Color32::from_rgb(0xf2, 0xf2, 0xf2)
    }
}

fn bar_text_color(dark_mode: bool) -> egui::Color32 {
    if dark_mode {
        egui::Color32::from_rgb(0xf2, 0xf2, 0xf2)
    } else {
        egui::Color32::from_rgb(0x11, 0x11, 0x11)
    }
}

fn selected_tab_fill(dark_mode: bool) -> egui::Color32 {
    if dark_mode {
        egui::Color32::from_rgb(0x33, 0x50, 0x7e)
    } else {
        egui::Color32::from_rgb(0xbd, 0xd7, 0xf2)
    }
}

/// Running/Codex accent, readable on both bar fills.
fn accent_color(dark_mode: bool) -> egui::Color32 {
    if dark_mode {
        egui::Color32::from_rgb(0x3f, 0xd6, 0x8f)
    } else {
        egui::Color32::from_rgb(0x0b, 0x6e, 0x3f)
    }
}

/// Finished/disconnected dot, readable on both bar fills.
fn muted_dot_color(dark_mode: bool) -> egui::Color32 {
    if dark_mode {
        egui::Color32::from_rgb(0xa8, 0xa8, 0xa8)
    } else {
        egui::Color32::from_rgb(0x55, 0x55, 0x55)
    }
}

fn error_color(dark_mode: bool) -> egui::Color32 {
    if dark_mode {
        egui::Color32::from_rgb(0xff, 0x8a, 0x80)
    } else {
        egui::Color32::from_rgb(0xb0, 0x00, 0x20)
    }
}

/// Running dot (blue), readable on both bar fills. The green
/// waiting dot reuses `accent_color` and the red error dot
/// `error_color`, so all three stay in the bar palette.
fn running_dot_color(dark_mode: bool) -> egui::Color32 {
    if dark_mode {
        egui::Color32::from_rgb(0x5e, 0xb0, 0xff)
    } else {
        egui::Color32::from_rgb(0x0b, 0x4f, 0x9e)
    }
}

/// Tab status dot shown before the tab title (2026-12-26
/// request). Definitions, in priority order:
///
/// - `AwaitingInput` (green): the tab is running and is
///   waiting for the user. Human tabs: shell integration
///   reports the shell sitting at its prompt (prompt wrapper
///   vs command-accept handler, so this is measured, not
///   guessed from output). Codex tabs: held Codex input is
///   waiting for the user's send/discard decision.
/// - `Running` (blue): the session is running and not known
///   to be waiting. A human tab whose shell integration has
///   not reported yet, or a Codex execution with no held
///   input, is blue even if the program happens to be
///   blocked on stdin: there is no reliable signal for that,
///   so it is never guessed green.
/// - `Error` (red): the session ended in an error state:
///   exited/interrupted with a non-zero exit code, or
///   exited_unrecorded (Core died, exit code unknown).
/// - `None`: ended normally (exit code 0 or unknown without
///   an error state); the existing （終了） suffix still shows.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum TabStatusDot {
    Running,
    AwaitingInput,
    Error,
    None,
}

fn tab_status_dot(
    state: &str,
    exit_code: Option<i64>,
    awaiting_input: bool,
    held_count: usize,
) -> TabStatusDot {
    if state == "running" {
        if awaiting_input || held_count > 0 {
            TabStatusDot::AwaitingInput
        } else {
            TabStatusDot::Running
        }
    } else if state == "exited_unrecorded" {
        TabStatusDot::Error
    } else if matches!(exit_code, Some(code) if code != 0) {
        TabStatusDot::Error
    } else {
        TabStatusDot::None
    }
}

fn tab_status_dot_color(dot: TabStatusDot, dark_mode: bool) -> egui::Color32 {
    match dot {
        TabStatusDot::Running => running_dot_color(dark_mode),
        TabStatusDot::AwaitingInput => accent_color(dark_mode),
        TabStatusDot::Error => error_color(dark_mode),
        // Invisible placeholder keeps titles aligned whether
        // or not a dot is shown.
        TabStatusDot::None => egui::Color32::TRANSPARENT,
    }
}

/// Project selector dot, aggregated from the project's tab
/// dots (2026-12-26 request): blue when any tab is running
/// (blue), else green when any tab is awaiting input
/// (green), else no dot. Error (red) tabs never colour the
/// project dot, and blue wins over green.
fn project_status_dot(dots: impl IntoIterator<Item = TabStatusDot>) -> TabStatusDot {
    let mut awaiting = false;
    for dot in dots {
        match dot {
            TabStatusDot::Running => return TabStatusDot::Running,
            TabStatusDot::AwaitingInput => awaiting = true,
            TabStatusDot::Error | TabStatusDot::None => {}
        }
    }
    if awaiting {
        TabStatusDot::AwaitingInput
    } else {
        TabStatusDot::None
    }
}

/// Project selector label: the aggregated project dot (see
/// `project_status_dot`) before the name. The dot is its
/// own layout section so only it is coloured; projects
/// without a blue or green tab keep the plain name (no
/// placeholder, so the list does not gain a ragged indent
/// beyond the dot itself).
fn project_selector_label(name: &str, dot: TabStatusDot, dark_mode: bool) -> egui::text::LayoutJob {
    let mut job = egui::text::LayoutJob::default();
    if dot != TabStatusDot::None {
        job.append(
            "● ",
            0.0,
            egui::TextFormat {
                color: tab_status_dot_color(dot, dark_mode),
                ..Default::default()
            },
        );
    }
    job.append(
        name,
        0.0,
        egui::TextFormat {
            color: bar_text_color(dark_mode),
            ..Default::default()
        },
    );
    job
}

/// Parse one shell-integration inbox line as a shell-state
/// report (local-fallback polling). Mirrors the Core-side
/// parser in termlink-host server.rs.
fn shell_state_from_inbox_line(line: &str) -> Option<bool> {
    let object = termlink_core::json::decode_object(line).ok()?;
    if object.get("kind").and_then(|v| v.as_str()) != Some("shell_state") {
        return None;
    }
    match object.get("state").and_then(|v| v.as_str()) {
        Some("idle") => Some(true),
        Some("busy") => Some(false),
        _ => None,
    }
}

/// Whether closing this tab needs a confirmation first
/// (2026-12-26 request). Running tabs always confirm: a
/// human tab's shell and its programs end, a Codex tab is
/// only hidden in this window while execution continues.
/// Ended tabs close immediately, as before.
fn close_needs_confirmation(running: bool) -> bool {
    running
}

/// Running-tab close confirmation. Returns the decision
/// (None = still open) plus the button rects, so headless
/// tests can click the real widgets. Cancel is the default:
/// it takes focus when nothing is focused, and Enter/Escape
/// cancel instead of confirming, so a stray Enter typed for
/// the terminal cannot close a running tab. Only an explicit
/// click on 閉じる confirms.
fn show_close_confirm_dialog(
    ctx: &egui::Context,
    kind: TabKind,
    title: &str,
) -> (Option<bool>, egui::Rect, egui::Rect) {
    let mut decision: Option<bool> = None;
    if ctx
        .input(|input| input.key_pressed(egui::Key::Enter) || input.key_pressed(egui::Key::Escape))
    {
        decision = Some(false);
    }
    let mut cancel_rect = egui::Rect::NOTHING;
    let mut close_rect = egui::Rect::NOTHING;
    egui::Window::new("タブを閉じる確認")
        .resizable(false)
        .collapsible(false)
        .show(ctx, |ui| {
            match kind {
                TabKind::Human => {
                    ui.label(format!(
                        "「{title}」は実行中です。閉じるとシェルと実行中のプログラムが終了します。"
                    ));
                }
                TabKind::Codex => {
                    ui.label(format!(
                        "「{title}」は実行中です。閉じても実行は止まらず、このウィンドウで非表示になります。"
                    ));
                }
            }
            ui.horizontal(|ui| {
                let cancel = ui.button("キャンセル");
                cancel_rect = cancel.rect;
                if cancel.clicked() {
                    decision = Some(false);
                }
                if !cancel.has_focus() && ctx.memory(|memory| memory.focused()).is_none() {
                    cancel.request_focus();
                }
                let close = ui.button("閉じる");
                close_rect = close.rect;
                if close.clicked() {
                    decision = Some(true);
                }
            });
        });
    (decision, cancel_rect, close_rect)
}

/// Notice text for a tab restart, naming the fallback when
/// the recorded working directory could not be used. A
/// restart never silently starts in a different folder than
/// the record said (2026-12-26 request).
fn restart_notice(fell_back: bool, recorded_cwd: &str, actual_cwd: &str) -> String {
    if !fell_back {
        return "タブを再開しました".into();
    }
    let actual = if actual_cwd.is_empty() {
        "既定のフォルダ".to_string()
    } else {
        actual_cwd.to_string()
    };
    if recorded_cwd.is_empty() {
        format!("作業フォルダの記録がないため、{actual} で再開しました")
    } else {
        format!(
            "記録された作業フォルダ「{recorded_cwd}」が見つからないため、{actual} で再開しました"
        )
    }
}

/// Environment-diff view state for one human tab: the
/// recorded working directory and the environment diff
/// against the session-start parent environment, as last
/// reported at a prompt. `state` is None while a Core
/// answer is in flight or when no record exists yet.
struct EnvDiffView {
    tab_id: String,
    title: String,
    state: Option<TabRestoreState>,
    loading: bool,
}

/// Environment-diff dialog (2026-12-26 request): current
/// working directory plus added/changed/removed variables
/// with values. Secret-looking variables show name and
/// state with the value replaced by （除外） — the same
/// exclusion that keeps their values out of the record.
/// Returns (close requested, close-button rect) so headless
/// tests can click the real widget. Escape and the close
/// button close it; Enter does not, so a stray Enter typed
/// for the terminal cannot dismiss it unnoticed. While it
/// is open it is part of UiInputBlock, so no input leaks to
/// the terminal behind it.
fn show_env_diff_dialog(ctx: &egui::Context, view: &EnvDiffView) -> (bool, egui::Rect) {
    let mut close = ctx.input(|input| input.key_pressed(egui::Key::Escape));
    let mut close_rect = egui::Rect::NOTHING;
    let mut open = true;
    egui::Window::new(format!("環境変数の差分 — {}", view.title))
        .collapsible(false)
        .resizable(true)
        .default_width(640.0)
        .open(&mut open)
        .show(ctx, |ui| {
            if view.loading {
                ui.label("読み込み中…");
            } else if let Some(state) = &view.state {
                if state.cwd.is_empty() {
                    ui.label("作業フォルダ: （記録なし）");
                } else {
                    ui.label(format!("作業フォルダ: {}", state.cwd));
                }
                ui.separator();
                if state.entries.is_empty() && state.excluded.is_empty() {
                    ui.label("差分なし（親環境から変更されていません）");
                } else {
                    egui::ScrollArea::vertical()
                        .max_height(400.0)
                        .show(ui, |ui| {
                            egui::Grid::new("env_diff_grid")
                                .num_columns(3)
                                .striped(true)
                                .show(ui, |ui| {
                                    ui.strong("状態");
                                    ui.strong("名前");
                                    ui.strong("値");
                                    ui.end_row();
                                    for entry in &state.entries {
                                        ui.label(entry.kind.label());
                                        ui.monospace(&entry.name);
                                        match (&entry.kind, &entry.value) {
                                            (EnvChangeKind::Removed, _) => {
                                                ui.label("—");
                                            }
                                            (_, Some(value)) if value.is_empty() => {
                                                ui.label("（空文字列）");
                                            }
                                            (_, Some(value)) => {
                                                ui.monospace(value);
                                            }
                                            (_, None) => {
                                                ui.label("—");
                                            }
                                        }
                                        ui.end_row();
                                    }
                                    for entry in &state.excluded {
                                        ui.label(entry.kind.label());
                                        ui.monospace(&entry.name);
                                        ui.label("（除外）");
                                        ui.end_row();
                                    }
                                });
                        });
                }
                if state.omitted > 0 {
                    ui.colored_label(
                        warning_color(ui),
                        format!(
                            "サイズ上限のため {} 件は記録されていません（再開時も復元されません）",
                            state.omitted
                        ),
                    );
                }
                ui.label(
                    "秘密らしい名前の変数は値を記録・表示しません。再開時はこの差分が親環境へ適用されます。",
                );
            } else {
                ui.label(
                    "記録がありません。プロンプトが表示された時点で作業フォルダと差分が記録されます。",
                );
            }
            let button = ui.button("閉じる");
            close_rect = button.rect;
            if button.clicked() {
                close = true;
            }
        });
    if !open {
        close = true;
    }
    (close, close_rect)
}

/// Which registration form the startup-script dialog is
/// editing. The two forms are exclusive: saving replaces
/// whichever form was registered before.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum StartupScriptMode {
    Path,
    Inline,
}

/// Startup-script registration dialog state for one human
/// tab (2026-12-26 request; inline body entry added the
/// same day). The registration lives in
/// `<data_dir>/startup-scripts.jsonl`, the same file hand
/// edits use; the GUI writes only this tab's line. Both
/// edit buffers survive switching the mode while the
/// dialog is open, so trying the other form does not
/// lose what was typed; only the selected form is saved.
struct StartupScriptView {
    tab_id: String,
    title: String,
    mode: StartupScriptMode,
    /// Path edit buffer, seeded from a path registration.
    path_buffer: String,
    /// Inline kind selection.
    inline_kind: StartupScriptKind,
    /// Inline body edit buffer, seeded from an inline
    /// registration.
    body_buffer: String,
    /// Registration as read when the dialog opened.
    current: Option<StartupScript>,
    error: Option<String>,
    /// Focus the active edit field on the next frame
    /// (dialog open, mode switch). Not every frame: that
    /// would steal focus back from the buttons and radios
    /// and break keyboard navigation.
    focus_pending: bool,
}

impl StartupScriptView {
    fn new(
        tab_id: String,
        title: String,
        current: Option<StartupScript>,
        error: Option<String>,
    ) -> StartupScriptView {
        let (mode, path_buffer, inline_kind, body_buffer) = match &current {
            Some(StartupScript::Path(path)) => (
                StartupScriptMode::Path,
                path.clone(),
                StartupScriptKind::PowerShell,
                String::new(),
            ),
            Some(StartupScript::Inline { kind, body }) => (
                StartupScriptMode::Inline,
                String::new(),
                *kind,
                body.clone(),
            ),
            None => (
                StartupScriptMode::Path,
                String::new(),
                StartupScriptKind::PowerShell,
                String::new(),
            ),
        };
        StartupScriptView {
            tab_id,
            title,
            mode,
            path_buffer,
            inline_kind,
            body_buffer,
            current,
            error,
            focus_pending: true,
        }
    }

    /// The registration the save button would write, or
    /// the Japanese reason it cannot be saved. Only the
    /// selected form is considered; the other buffer is
    /// ignored, which is what makes the forms exclusive.
    fn registration(&self) -> Result<StartupScript, String> {
        match self.mode {
            StartupScriptMode::Path => {
                let path = self.path_buffer.trim().to_string();
                validate_startup_script_path(&path)?;
                Ok(StartupScript::Path(path))
            }
            StartupScriptMode::Inline => {
                validate_startup_script_body(&self.body_buffer)?;
                Ok(StartupScript::Inline {
                    kind: self.inline_kind,
                    body: self.body_buffer.clone(),
                })
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum StartupScriptAction {
    None,
    Save,
    Clear,
    Cancel,
}

/// Widget rects the headless dialog test clicks.
#[derive(Clone, Copy)]
struct StartupScriptDialogRects {
    save: egui::Rect,
    clear: egui::Rect,
    path_mode: egui::Rect,
    inline_mode: egui::Rect,
    powershell_kind: egui::Rect,
    batch_kind: egui::Rect,
}

impl Default for StartupScriptDialogRects {
    fn default() -> Self {
        StartupScriptDialogRects {
            save: egui::Rect::NOTHING,
            clear: egui::Rect::NOTHING,
            path_mode: egui::Rect::NOTHING,
            inline_mode: egui::Rect::NOTHING,
            powershell_kind: egui::Rect::NOTHING,
            batch_kind: egui::Rect::NOTHING,
        }
    }
}

/// Startup-script dialog: path registration or inline
/// body entry (exclusive), save / clear / cancel. No
/// file-picker dependency is bundled, so a path is typed
/// (or pasted) and checked for a supported extension and
/// existence before saving; an inline body is checked
/// for emptiness and the size cap. Escape cancels; Enter
/// in the path field saves, while Enter in the body
/// field inserts a newline like any multi-line editor.
/// While open it is part of UiInputBlock, so no input
/// leaks to the terminal behind it. Returns the action
/// plus widget rects so headless tests can click the
/// real widgets.
fn show_startup_script_dialog(
    ctx: &egui::Context,
    view: &mut StartupScriptView,
) -> (StartupScriptAction, StartupScriptDialogRects) {
    let mut action = StartupScriptAction::None;
    if ctx.input(|input| input.key_pressed(egui::Key::Escape)) {
        action = StartupScriptAction::Cancel;
    }
    let mut rects = StartupScriptDialogRects::default();
    let mut open = true;
    egui::Window::new(format!("起動スクリプト — {}", view.title))
        .collapsible(false)
        .resizable(true)
        .default_width(600.0)
        .open(&mut open)
        .show(ctx, |ui| {
            match &view.current {
                Some(current) => {
                    ui.label(format!("現在の登録: {}", current.describe()));
                }
                None => {
                    ui.label("現在の登録: なし");
                }
            }
            ui.horizontal(|ui| {
                ui.label("登録方法:");
                let before = view.mode;
                let path_mode = ui.radio_value(
                    &mut view.mode,
                    StartupScriptMode::Path,
                    "ファイルパス",
                );
                rects.path_mode = path_mode.rect;
                let inline_mode = ui.radio_value(
                    &mut view.mode,
                    StartupScriptMode::Inline,
                    "直接入力",
                );
                rects.inline_mode = inline_mode.rect;
                if view.mode != before {
                    view.focus_pending = true;
                }
            });
            match view.mode {
                StartupScriptMode::Path => {
                    ui.label("スクリプトのパス（.ps1 / .cmd / .bat）:");
                    let response = ui.add(
                        egui::TextEdit::singleline(&mut view.path_buffer)
                            .hint_text("C:\\path\\to\\init.ps1")
                            .desired_width(560.0),
                    );
                    if view.focus_pending {
                        response.request_focus();
                        view.focus_pending = false;
                    }
                    if response.lost_focus()
                        && ui.input(|input| input.key_pressed(egui::Key::Enter))
                    {
                        action = StartupScriptAction::Save;
                    }
                }
                StartupScriptMode::Inline => {
                    ui.horizontal(|ui| {
                        ui.label("種別:");
                        let powershell = ui.radio_value(
                            &mut view.inline_kind,
                            StartupScriptKind::PowerShell,
                            "PowerShell",
                        );
                        rects.powershell_kind = powershell.rect;
                        let batch = ui.radio_value(
                            &mut view.inline_kind,
                            StartupScriptKind::Batch,
                            "cmd・bat",
                        );
                        rects.batch_kind = batch.rect;
                    });
                    let hint = match view.inline_kind {
                        StartupScriptKind::PowerShell => {
                            "$env:MY_VAR = 'value'\nSet-Location C:\\work"
                        }
                        StartupScriptKind::Batch => {
                            "@echo off\nset MY_VAR=value\ncd /d C:\\work"
                        }
                    };
                    let response = ui.add(
                        egui::TextEdit::multiline(&mut view.body_buffer)
                            .code_editor()
                            .hint_text(hint)
                            .desired_rows(12)
                            .desired_width(560.0),
                    );
                    if view.focus_pending {
                        response.request_focus();
                        view.focus_pending = false;
                    }
                    // Enter here is a newline, never a save:
                    // the multi-line field owns it, and
                    // UiInputBlock keeps it from the
                    // terminal behind the dialog.
                    let bytes = view.body_buffer.len();
                    let size = format!(
                        "本文: {bytes} バイト / 上限 {MAX_STARTUP_SCRIPT_BODY_BYTES} バイト"
                    );
                    if bytes > MAX_STARTUP_SCRIPT_BODY_BYTES {
                        ui.colored_label(warning_color(ui), size);
                    } else {
                        ui.label(size);
                    }
                    ui.colored_label(
                        warning_color(ui),
                        "直接入力した本文は設定ファイル startup-scripts.jsonl にそのまま保存されます。\
                         秘密情報（トークン・パスワード等）を本文に書くとファイルに残るため、書かないでください。",
                    );
                }
            }
            if let Some(error) = &view.error {
                ui.colored_label(warning_color(ui), error.clone());
            }
            ui.label(
                "タブのセッション開始時（再開時）に、作業フォルダ・環境変数の回復の後、\
                 最初のプロンプトの前に実行されます。PowerShell（.ps1・直接入力とも）はこのタブのpwshへ\
                 ドットソース相当で実行され、環境変数や作業フォルダの変更がタブに残ります\
                 （本文で定義した通常の変数・関数は残りません。$PSScriptRoot もありません）。\
                 cmd・bat はcmd.exeで実行され、変更はpwshへ戻りません\
                 （直接入力の本文は一時ファイル経由で実行され、実行後に削除されます）。\
                 パス登録と直接入力は排他で、保存すると選んだ方法の登録だけが残り、\
                 既存のもう一方は置き換わります。方法を切り替えても入力途中の内容は\
                 このダイアログを閉じるまで保持されます。\
                 設定ファイル startup-scripts.jsonl を直接編集しても同じです。",
            );
            ui.horizontal(|ui| {
                let save = ui.button("保存");
                rects.save = save.rect;
                if save.clicked() {
                    action = StartupScriptAction::Save;
                }
                let clear = ui.button("登録を解除");
                rects.clear = clear.rect;
                if clear.clicked() {
                    action = StartupScriptAction::Clear;
                }
                if ui.button("キャンセル").clicked() {
                    action = StartupScriptAction::Cancel;
                }
            });
        });
    if !open && action == StartupScriptAction::None {
        action = StartupScriptAction::Cancel;
    }
    (action, rects)
}

/// Human badge in the history window (light blue washed out on
/// the light window fill).
fn human_badge_color(dark_mode: bool) -> egui::Color32 {
    if dark_mode {
        egui::Color32::LIGHT_BLUE
    } else {
        egui::Color32::from_rgb(0x0b, 0x4f, 0x9e)
    }
}

/// Paint a bar on an explicit fill with explicit text and
/// selection colours, independent of the root background.
fn bar_frame(ui: &egui::Ui) -> egui::Frame {
    egui::Frame::new()
        .fill(bar_fill(ui.visuals().dark_mode))
        .inner_margin(egui::Margin::symmetric(4, 2))
}

fn style_bar(ui: &mut egui::Ui) {
    let dark_mode = ui.visuals().dark_mode;
    ui.style_mut().visuals.override_text_color = Some(bar_text_color(dark_mode));
    ui.style_mut().visuals.selection.bg_fill = selected_tab_fill(dark_mode);
    ui.style_mut().visuals.selection.stroke = egui::Stroke::new(1.0, bar_text_color(dark_mode));
}

/// Explicit high-contrast text colour for the Codex tab
/// metadata bar, which is painted on a themed panel over the
/// dark terminal backdrop. Theme weak/default colours were
/// unreadable there in the light theme.
fn metadata_text_color(dark_mode: bool) -> egui::Color32 {
    bar_text_color(dark_mode)
}

/// Warning text colour readable on both UI themes (plain
/// yellow is unreadable on the light theme).
fn warning_color_for(dark_mode: bool) -> egui::Color32 {
    if dark_mode {
        egui::Color32::YELLOW
    } else {
        egui::Color32::from_rgb(0x9a, 0x5b, 0x00)
    }
}

fn warning_color(ui: &egui::Ui) -> egui::Color32 {
    warning_color_for(ui.visuals().dark_mode)
}

/// Apply the window's theme setting to egui.
///
/// `set_visuals` alone writes into whichever theme slot is
/// currently active, and egui's default theme preference
/// follows the OS: with a light OS theme the window started
/// light even though the setting said dark, and choosing
/// light then dark in settings wrote dark visuals into the
/// light slot (2026-12-19 feedback). Pin the theme preference
/// to the setting and write visuals into that slot instead,
/// so the OS theme can never override this window.
fn apply_theme_to(ctx: &egui::Context, theme: &str) {
    if theme == "light" {
        ctx.set_theme(egui::Theme::Light);
        ctx.set_visuals_of(egui::Theme::Light, egui::Visuals::light());
    } else {
        ctx.set_theme(egui::Theme::Dark);
        ctx.set_visuals_of(egui::Theme::Dark, egui::Visuals::dark());
    }
}

/// Default tab title per kind, shown when no custom title is set.
fn default_tab_title(kind: TabKind) -> &'static str {
    match kind {
        TabKind::Human => "pwsh",
        TabKind::Codex => "Codex",
    }
}

/// Sanitise a rename dialog buffer into the stored form:
/// trimmed, control characters removed, at most 64 characters
/// (same limit for tab and project names). Empty, or typing
/// the default name back, stores empty meaning "default".
fn sanitized_rename(buffer: &str, default_name: &str) -> String {
    let name: String = buffer
        .trim()
        .chars()
        .filter(|ch| !ch.is_control())
        .take(64)
        .collect();
    let name = name.trim().to_string();
    if name == default_name {
        String::new()
    } else {
        name
    }
}

/// Display name for a project: the stored custom name, or the
/// project id itself when no custom name is stored. Renaming
/// only ever changes this display form; the project id (and
/// with it tab, history and hook linkage) is untouched.
fn project_display_name(project_id: &str, stored_name: &str) -> String {
    if stored_name.is_empty() {
        project_id.to_string()
    } else {
        stored_name.to_string()
    }
}

/// Popup id for the project selector's right-click menu.
/// This must differ from the ComboBox list popup id: egui
/// derives both the ComboBox popup id and the default
/// `Response::context_menu` popup id as
/// `response.id.with("popup")`, so attaching a plain context
/// menu to the selector response makes the two popups share
/// one open state. A left click then opens the list and the
/// context menu immediately closes it again (the list never
/// appears), and a right click opens both at once. Giving
/// the context menu its own id keeps left click = project
/// list, right click = rename menu.
fn project_selector_context_menu_id(response: &egui::Response) -> egui::Id {
    response.id.with("project_context_menu")
}

/// Right-click menu for the project selector (see
/// [`project_selector_context_menu_id`] for why the popup id
/// is explicit).
fn project_selector_context_menu(
    response: &egui::Response,
    add_contents: impl FnOnce(&mut egui::Ui),
) {
    egui::Popup::context_menu(response)
        .id(project_selector_context_menu_id(response))
        .show(add_contents);
}

/// Stored form of a project's current display name.
fn stored_project_name(project: &Project) -> String {
    if project.name == project.project_id {
        String::new()
    } else {
        project.name.clone()
    }
}

/// Case-folded project identity key. Project ids arrive from
/// several sources (the initial project, GUI-created projects,
/// hook registrations written by hand or by another tool) and
/// their capitalisation is not consistent: the initial
/// "TermLink" and a hook-registered "termlink" are the same
/// project to the user, and a project renamed to "CodexBridge"
/// (display name only, id unchanged) is the same project as a
/// session registered under the id "CodexBridge". Identity is
/// therefore resolved on the folded id *or* display name, so
/// adding or renaming a project never creates a visible
/// duplicate of one that already exists (2026-12-22 feedback).
fn fold_project_key(key: &str) -> String {
    key.trim().to_lowercase()
}

fn project_matches_key(project: &Project, key: &str) -> bool {
    let folded = fold_project_key(key);
    !folded.is_empty()
        && (fold_project_key(&project.project_id) == folded
            || fold_project_key(&project.name) == folded)
}

fn projects_are_duplicates(a: &Project, b: &Project) -> bool {
    project_matches_key(a, &b.project_id) || project_matches_key(a, &b.name)
}

/// Merge projects that resolve to the same identity (see
/// [`fold_project_key`]) into the earliest one, keeping every
/// tab. This only changes this window's view: stored project
/// definitions, the session ledger and history are untouched,
/// and a stored duplicate definition simply merges again on
/// the next load. Tabs already present under the same tab id
/// are not duplicated.
fn merge_duplicate_projects(projects: &mut Vec<Project>, active_project: &mut usize) {
    loop {
        let mut pair = None;
        'outer: for i in 0..projects.len() {
            for j in (i + 1)..projects.len() {
                if projects_are_duplicates(&projects[i], &projects[j]) {
                    pair = Some((i, j));
                    break 'outer;
                }
            }
        }
        let Some((survivor_index, absorbed_index)) = pair else {
            return;
        };
        let absorbed = projects.remove(absorbed_index);
        let survivor = &mut projects[survivor_index];
        // A custom display name wins over the default (id) form.
        if survivor.name == survivor.project_id && absorbed.name != absorbed.project_id {
            survivor.name = absorbed.name.clone();
        }
        // An empty survivor (the initial placeholder) adopts the
        // absorbed project's root; otherwise only fill a gap.
        if absorbed.cwd.is_some() && (survivor.tabs.is_empty() || survivor.cwd.is_none()) {
            survivor.cwd = absorbed.cwd.clone();
        }
        let tab_offset = survivor.tabs.len();
        let absorbed_active = absorbed.active_tab;
        for tab in absorbed.tabs {
            if !tab.tab_id.is_empty()
                && survivor
                    .tabs
                    .iter()
                    .any(|existing| existing.tab_id == tab.tab_id)
            {
                continue;
            }
            survivor.tabs.push(tab);
        }
        if *active_project == absorbed_index {
            *active_project = survivor_index;
            if !survivor.tabs.is_empty() {
                survivor.active_tab = (tab_offset + absorbed_active).min(survivor.tabs.len() - 1);
            }
        } else if *active_project > absorbed_index {
            *active_project -= 1;
        }
        if survivor.active_tab >= survivor.tabs.len() && !survivor.tabs.is_empty() {
            survivor.active_tab = survivor.tabs.len() - 1;
        }
    }
}

/// Smallest "Project N" name not already used as an id or
/// display name. The counter used to restart at 1 on every GUI
/// start, so adding a project after a restart reused the id
/// of an existing "Project 1" (2026-12-22 feedback).
fn next_project_name(projects: &[Project]) -> String {
    let mut number = 1usize;
    loop {
        let candidate = format!("Project {number}");
        if !projects
            .iter()
            .any(|project| project_matches_key(project, &candidate))
        {
            return candidate;
        }
        number += 1;
    }
}

/// Whether this window may resize its active tab to fit: the
/// focused window is authoritative (multi-GUI rule), and a tab
/// that just became active in this window is fitted at once so
/// switching to it never leaves a grid smaller than the window
/// with unused space below the prompt (2026-12-22 feedback).
fn should_resize_active_tab(focused: bool, active_tab_changed: bool) -> bool {
    focused || active_tab_changed
}

/// Selection start/end cells for a drag that just started.
/// egui only reports `drag_started` after the pointer moves
/// past its click distance (6pt, almost a whole character at
/// the default cell width), so anchoring the selection at the
/// current position shifted the start away from where the
/// user actually pressed (2026-12-22 feedback: the cursor
/// felt offset and copying was hard to aim). Anchor at the
/// press origin and extend to the current position.
fn drag_selection_points(
    press_origin: Option<egui::Pos2>,
    current: egui::Pos2,
    rect: egui::Rect,
    cell_w: f32,
    cell_h: f32,
    size: TerminalSize,
    display_offset: usize,
) -> ((Point, Side), (Point, Side)) {
    let start_pos = press_origin.unwrap_or(current);
    (
        widget::cell_at_height(start_pos, rect, cell_w, cell_h, size, display_offset),
        widget::cell_at_height(current, rect, cell_w, cell_h, size, display_offset),
    )
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TabKind {
    Human,
    Codex,
}

enum Backend {
    Local(Session),
    Remote(ViewSession),
}

/// One tab in the shared human/Codex tab space. Remote tabs
/// mirror a Core-owned session; local tabs are the degraded
/// fallback when Core is unreachable.
struct Tab {
    /// User-chosen title; empty means the kind's default.
    title: String,
    kind: TabKind,
    /// Core tab group id (`human:<id>` / `codex:<project>:<thread>`).
    tab_id: String,
    /// Session currently shown (latest of the group for Codex).
    session_id: Option<String>,
    session_ids: Vec<String>,
    #[allow(dead_code)]
    project_id: String,
    cwd: Option<PathBuf>,
    state: String,
    exit_code: Option<i64>,
    command: String,
    /// Hook-rewritten command for Codex tabs (M6 correspondence
    /// display); empty when unknown.
    rewritten_command: String,
    /// Codex TTY-inherited execution (M6): tab and interrupt
    /// work, output relay and lease input do not.
    tty: bool,
    backend: Backend,
    commands: Option<Sender<CoreCommand>>,
    last_size: TerminalSize,
    summary_pending: Option<String>,
    /// N4 input lease owner for Codex tabs ("codex"/"human").
    lease_owner: String,
    interactive: bool,
    held: Vec<HeldItem>,
    /// Shell-integration inbox for local-fallback tabs (M4).
    history_inbox: Option<PathBuf>,
    /// Human shell waiting at its prompt (shell integration).
    /// Remote tabs learn it from Core (record + broadcast);
    /// local-fallback tabs poll their inbox file.
    awaiting_input: bool,
    /// Local inbox read cursor for shell-state polling.
    inbox_offset: u64,
    inbox_partial: String,
    /// Latest restore state reported by a local-fallback
    /// shell (working directory + environment diff). Remote
    /// tabs keep theirs in Core; the diff view fetches it.
    restore_state: Option<TabRestoreState>,
}

impl Tab {
    fn local(title: String, session: Session, cwd: Option<PathBuf>) -> Tab {
        Tab {
            title,
            kind: TabKind::Human,
            tab_id: String::new(),
            session_id: None,
            session_ids: Vec::new(),
            project_id: String::new(),
            cwd,
            state: "running".into(),
            exit_code: None,
            command: String::new(),
            rewritten_command: String::new(),
            tty: false,
            backend: Backend::Local(session),
            commands: None,
            last_size: TerminalSize::default(),
            summary_pending: None,
            lease_owner: "human".into(),
            interactive: false,
            held: Vec::new(),
            history_inbox: None,
            awaiting_input: false,
            inbox_offset: 0,
            inbox_partial: String::new(),
            restore_state: None,
        }
    }

    fn remote(
        title: String,
        kind: TabKind,
        tab_id: String,
        session_id: String,
        project_id: String,
        cwd: Option<PathBuf>,
        commands: Sender<CoreCommand>,
    ) -> Tab {
        Tab {
            title,
            kind,
            tab_id,
            session_ids: vec![session_id.clone()],
            session_id: Some(session_id),
            project_id,
            cwd,
            state: "running".into(),
            exit_code: None,
            command: String::new(),
            rewritten_command: String::new(),
            tty: false,
            backend: Backend::Remote(ViewSession::new(TerminalSize::default())),
            commands: Some(commands),
            last_size: TerminalSize::default(),
            summary_pending: None,
            lease_owner: "human".into(),
            interactive: false,
            held: Vec::new(),
            history_inbox: None,
            awaiting_input: false,
            inbox_offset: 0,
            inbox_partial: String::new(),
            restore_state: None,
        }
    }

    fn running(&self) -> bool {
        self.state == "running"
    }

    fn status_dot(&self) -> TabStatusDot {
        tab_status_dot(
            &self.state,
            self.exit_code,
            self.awaiting_input,
            self.held.len(),
        )
    }

    fn display_title(&self) -> String {
        if self.title.is_empty() {
            default_tab_title(self.kind).to_string()
        } else {
            self.title.clone()
        }
    }

    fn pump(&mut self) {
        if let Backend::Local(session) = &mut self.backend {
            session.pump();
            if !session.is_running() && self.state == "running" {
                self.state = "exited".into();
                self.exit_code = session.exit_code().map(|code| code as i64);
                self.awaiting_input = false;
            }
        }
    }

    /// Local-fallback tabs have no Core to relay shell state,
    /// so poll the shell-integration inbox directly (same
    /// file history capture uses): shell_state records drive
    /// the status dot and shell_env records carry the tab's
    /// restore state (working directory + environment diff).
    /// Remote tabs skip this: Core broadcasts state and
    /// persists the restore record. Returns the newest
    /// restore state seen, for the caller to persist.
    /// Polling continues after the shell ends so a final
    /// prompt report is not lost, but a stale idle report
    /// must not turn an ended tab's dot green again.
    fn poll_local_shell_state(&mut self) -> Option<TabRestoreState> {
        if !matches!(self.backend, Backend::Local(_)) {
            return None;
        }
        let path = self.history_inbox.clone()?;
        let len = std::fs::metadata(&path).ok()?.len();
        if len < self.inbox_offset {
            self.inbox_offset = 0;
            self.inbox_partial.clear();
        }
        if len == self.inbox_offset {
            return None;
        }
        let bytes = std::fs::read(&path).ok()?;
        if (bytes.len() as u64) <= self.inbox_offset {
            return None;
        }
        let new_text = String::from_utf8_lossy(&bytes[self.inbox_offset as usize..]).to_string();
        self.inbox_offset = bytes.len() as u64;
        let mut text = std::mem::take(&mut self.inbox_partial);
        text.push_str(&new_text);
        let mut lines: Vec<&str> = text.split('\n').collect();
        self.inbox_partial = if text.ends_with('\n') {
            lines.pop();
            String::new()
        } else {
            lines.pop().unwrap_or("").to_string()
        };
        let mut restore = None;
        for line in lines {
            let line = line.trim_end_matches('\r');
            if self.running() {
                if let Some(awaiting) = shell_state_from_inbox_line(line) {
                    self.awaiting_input = awaiting;
                }
            }
            if let Some(state) = TabRestoreState::from_inbox_line(line) {
                self.restore_state = Some(state.clone());
                restore = Some(state);
            }
        }
        restore
    }

    fn write_str(&mut self, text: &str) {
        self.write_bytes(text.as_bytes());
    }

    fn write_bytes(&mut self, bytes: &[u8]) {
        match &mut self.backend {
            Backend::Local(session) => session.write_bytes(bytes),
            Backend::Remote(_) => {
                // Codex input only under an explicit human lease;
                // never mix input silently into a Codex execution.
                if self.kind == TabKind::Human || self.lease_owner == "human" {
                    if let (Some(commands), Some(session_id)) = (&self.commands, &self.session_id) {
                        let _ = commands.send(CoreCommand::Input {
                            session_id: session_id.clone(),
                            data: bytes.to_vec(),
                        });
                    }
                }
            }
        }
    }

    fn resize(&mut self, size: TerminalSize) {
        match &mut self.backend {
            Backend::Local(session) => session.resize(size),
            Backend::Remote(view) => {
                view.resize(size);
                if size != self.last_size {
                    if let (Some(commands), Some(session_id)) = (&self.commands, &self.session_id) {
                        let _ = commands.send(CoreCommand::Resize {
                            session_id: session_id.clone(),
                            cols: size.columns,
                            rows: size.rows,
                        });
                    }
                }
            }
        }
        self.last_size = size;
    }

    /// Adopt the authoritative grid size set by another GUI
    /// window (or a snapshot) without sending a resize back:
    /// this window renders that grid, scaled to fit if needed.
    fn adopt_size(&mut self, size: TerminalSize) {
        if let Backend::Remote(view) = &mut self.backend {
            view.resize(size);
        }
        self.last_size = size;
    }

    fn size(&self) -> TerminalSize {
        match &self.backend {
            Backend::Local(session) => session.size(),
            Backend::Remote(view) => view.size(),
        }
    }

    fn mode(&self) -> TermMode {
        match &self.backend {
            Backend::Local(session) => session.mode(),
            Backend::Remote(view) => view.mode(),
        }
    }

    fn display_offset(&self) -> usize {
        match &self.backend {
            Backend::Local(session) => session.display_offset(),
            Backend::Remote(view) => view.display_offset(),
        }
    }

    fn history_size(&self) -> usize {
        match &self.backend {
            Backend::Local(session) => session.history_size(),
            Backend::Remote(view) => view.history_size(),
        }
    }

    fn scroll_lines(&mut self, delta: i32) -> usize {
        match &mut self.backend {
            Backend::Local(session) => session.scroll_lines(delta),
            Backend::Remote(view) => view.scroll_lines(delta),
        }
    }

    fn scroll_page(&mut self, up: bool) -> usize {
        match &mut self.backend {
            Backend::Local(session) => session.scroll_page(up),
            Backend::Remote(view) => view.scroll_page(up),
        }
    }

    fn scroll_top(&mut self) -> usize {
        match &mut self.backend {
            Backend::Local(session) => session.scroll_top(),
            Backend::Remote(view) => view.scroll_top(),
        }
    }

    fn scroll_bottom(&mut self) {
        match &mut self.backend {
            Backend::Local(session) => session.scroll_bottom(),
            Backend::Remote(view) => view.scroll_bottom(),
        }
    }

    fn start_selection(&mut self, point: Point, side: Side, ty: SelectionType) {
        match &mut self.backend {
            Backend::Local(session) => session.start_selection(point, side, ty),
            Backend::Remote(view) => view.start_selection(point, side, ty),
        }
    }

    fn update_selection(&mut self, point: Point, side: Side) {
        match &mut self.backend {
            Backend::Local(session) => session.update_selection(point, side),
            Backend::Remote(view) => view.update_selection(point, side),
        }
    }

    fn clear_selection(&mut self) {
        match &mut self.backend {
            Backend::Local(session) => session.clear_selection(),
            Backend::Remote(view) => view.clear_selection(),
        }
    }

    fn has_selection(&self) -> bool {
        match &self.backend {
            Backend::Local(session) => session.has_selection(),
            Backend::Remote(view) => view.has_selection(),
        }
    }

    fn selection_text(&self) -> Option<String> {
        match &self.backend {
            Backend::Local(session) => session.selection_text(),
            Backend::Remote(view) => view.selection_text(),
        }
    }

    fn select_all(&mut self) {
        match &mut self.backend {
            Backend::Local(session) => session.select_all(),
            Backend::Remote(view) => view.select_all(),
        }
    }

    fn search(&mut self, needle: &str, before: Option<i32>) -> Option<i32> {
        match &mut self.backend {
            Backend::Local(session) => session.search(needle, before),
            Backend::Remote(view) => view.search(needle, before),
        }
    }

    fn bytes_received(&self) -> u64 {
        match &self.backend {
            Backend::Local(session) => session.bytes_received(),
            Backend::Remote(view) => view.bytes_received(),
        }
    }

    fn grid_text(&self) -> String {
        match &self.backend {
            Backend::Local(session) => session.grid_text(),
            Backend::Remote(view) => view.grid_text(),
        }
    }

    fn grid_lines(&self) -> Vec<String> {
        match &self.backend {
            Backend::Local(session) => session.grid_lines(),
            Backend::Remote(view) => view.grid_lines(),
        }
    }

    fn draw_sized(
        &self,
        ui: &egui::Ui,
        rect: egui::Rect,
        ime_preedit: &str,
        cell_w: f32,
        font_size: f32,
    ) {
        match &self.backend {
            Backend::Local(session) => {
                widget::draw_session_sized(ui, rect, session, ime_preedit, cell_w, font_size)
            }
            Backend::Remote(view) => {
                widget::draw_view_sized(ui, rect, view, ime_preedit, cell_w, font_size)
            }
        }
    }
}

struct Project {
    name: String,
    project_id: String,
    cwd: Option<PathBuf>,
    tabs: Vec<Tab>,
    active_tab: usize,
}

pub struct GuiOptions {
    /// Automated verification mode: drive a session, write JSON
    /// results to this path, and exit without user interaction.
    pub selftest: Option<PathBuf>,
}

pub fn run(options: GuiOptions) -> Result<(), String> {
    let selftest = options.selftest.clone();
    let native_options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([960.0, 600.0])
            .with_min_inner_size([480.0, 320.0])
            .with_resizable(true)
            .with_title("TermLink"),
        ..Default::default()
    };
    eframe::run_native(
        "termlink",
        native_options,
        Box::new(move |cc| {
            apply_theme_to(&cc.egui_ctx, "dark");
            let font_loaded = widget::load_japanese_font(&cc.egui_ctx);
            let mut app = App::new(cc.egui_ctx.clone(), selftest.clone());
            app.font_loaded = font_loaded;
            Ok(Box::new(app))
        }),
    )
    .map_err(|e| format!("eframe: {e}"))
}

/// Which keyboard-owning UI surfaces are currently open.
/// Pure data so the routing decision is unit-testable.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct UiInputBlock {
    rename: bool,
    search: bool,
    history: bool,
    settings: bool,
    hook: bool,
    interrupt_confirm: bool,
    lease_confirm: bool,
    paste_confirm: bool,
    close_confirm: bool,
    about: bool,
    env_diff: bool,
    startup_script: bool,
}

impl UiInputBlock {
    fn blocks_terminal_keyboard(&self) -> bool {
        self.rename
            || self.search
            || self.history
            || self.settings
            || self.hook
            || self.interrupt_confirm
            || self.lease_confirm
            || self.paste_confirm
            || self.close_confirm
            || self.about
            || self.env_diff
            || self.startup_script
    }

    /// Modal surfaces block terminal mouse input too; the
    /// search bar does not.
    fn blocks_terminal_mouse(&self) -> bool {
        self.blocks_terminal_keyboard() && !self.search_only()
    }

    fn search_only(&self) -> bool {
        self.search
            && !self.rename
            && !self.history
            && !self.settings
            && !self.hook
            && !self.interrupt_confirm
            && !self.lease_confirm
            && !self.paste_confirm
            && !self.close_confirm
            && !self.about
            && !self.env_diff
            && !self.startup_script
    }
}

/// What a clipboard event means for the terminal. Pure data
/// so the routing decision is unit-testable. egui-winit maps
/// Ctrl+C / Ctrl+Insert to `Event::Copy`, Ctrl+X /
/// Shift+Delete to `Event::Cut`, and the dedicated
/// Copy/Cut keys to the same events with no modifiers; the
/// event itself carries no key, so modifiers decide.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum ClipboardKeyAction {
    /// Ctrl+C (or Ctrl+Insert, indistinguishable here) with
    /// no selection: interrupt. With a selection the same
    /// event copies instead, matching Windows Terminal
    /// (2026-12-22 feedback).
    CtrlC,
    /// Ctrl+X: the CAN control character.
    CtrlX,
    /// Shift+Delete: keep the Delete key encoding.
    ShiftDelete,
    /// Dedicated Copy key: copy the selection.
    CopySelection,
    Ignore,
}

fn clipboard_key_action(
    is_copy: bool,
    modifiers: egui::Modifiers,
    has_selection: bool,
) -> ClipboardKeyAction {
    let plain_ctrl = modifiers.ctrl && !modifiers.shift && !modifiers.alt;
    let no_modifiers = !modifiers.ctrl && !modifiers.shift && !modifiers.alt;
    if is_copy {
        if plain_ctrl && has_selection {
            ClipboardKeyAction::CopySelection
        } else if plain_ctrl {
            ClipboardKeyAction::CtrlC
        } else if no_modifiers {
            ClipboardKeyAction::CopySelection
        } else {
            ClipboardKeyAction::Ignore
        }
    } else if plain_ctrl {
        ClipboardKeyAction::CtrlX
    } else if modifiers.shift && !modifiers.ctrl && !modifiers.alt {
        ClipboardKeyAction::ShiftDelete
    } else {
        ClipboardKeyAction::Ignore
    }
}

/// What a plain key means while a selection is active,
/// matching Windows Terminal defaults (2026-12-22): Enter
/// copies instead of sending a newline, Escape clears the
/// selection instead of sending ESC, and Shift+Insert
/// pastes. Without a selection Enter and Escape keep their
/// terminal encoding. Pure data so routing is unit-testable;
/// keyboard-owning surfaces (dialogs, search) never reach
/// here because handle_input returns before this point.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum SelectionKeyAction {
    CopySelection,
    ClearSelection,
    Paste,
    Pass,
}

fn selection_key_action(
    key: egui::Key,
    modifiers: egui::Modifiers,
    has_selection: bool,
) -> SelectionKeyAction {
    let no_modifiers = !modifiers.ctrl && !modifiers.shift && !modifiers.alt;
    if has_selection && no_modifiers {
        match key {
            egui::Key::Enter => return SelectionKeyAction::CopySelection,
            egui::Key::Escape => return SelectionKeyAction::ClearSelection,
            _ => {}
        }
    }
    if key == egui::Key::Insert && modifiers.shift && !modifiers.ctrl && !modifiers.alt {
        return SelectionKeyAction::Paste;
    }
    SelectionKeyAction::Pass
}

/// While the terminal owns the keyboard (no dialog, search
/// bar, or other keyboard-owning surface open), no button
/// may keep egui keyboard focus. Otherwise a button clicked
/// earlier (the status-bar settings button was reported
/// 2026-12-22) stays focused and a later Enter or Space
/// typed into the terminal re-activates it, opening the
/// settings window unprompted; Tab focus navigation has
/// the same problem, moving focus to a button instead of
/// reaching the shell for completion. Surfaces that own
/// the keyboard keep normal focus behaviour.
fn release_terminal_keyboard_focus(ctx: &egui::Context, block: UiInputBlock) {
    if block.blocks_terminal_keyboard() {
        return;
    }
    if let Some(id) = ctx.memory(|memory| memory.focused()) {
        ctx.memory_mut(|memory| memory.surrender_focus(id));
    }
}

struct App {
    ctx: egui::Context,
    projects: Vec<Project>,
    active_project: usize,
    ime_preedit: String,
    font_loaded: Option<String>,
    spawn_error: Option<String>,
    started: Instant,
    first_frame_ms: Option<f64>,
    selftest: Option<SelfTest>,
    /// Cell size of the terminal area as last computed from
    /// this window, so new tabs are created at the size they
    /// will be shown at instead of the 80x24 default.
    last_terminal_size: TerminalSize,
    /// Identity of the tab active last frame, to fit a tab to
    /// this window as soon as it becomes active here.
    last_active_tab_key: String,
    /// Persisted application settings (M7). Numeric defaults are
    /// provisional and stay unfinalised until the user decides.
    settings: AppSettings,
    /// Settings as last loaded/saved by this GUI; the baseline
    /// for multi-GUI merge-on-save.
    settings_baseline: AppSettings,
    settings_open: bool,
    settings_message: Option<String>,
    settings_selftest_ok: bool,
    selection_restored: bool,
    last_saved_selection: (String, String, usize),
    /// Multi-line paste waiting for confirmation: (text, lines).
    pending_paste: Option<(String, usize)>,
    show_about: bool,
    search_open: bool,
    search_text: String,
    search_last_line: Option<i32>,
    search_status: Option<String>,
    wheel_remainder: f32,
    core: Option<CoreLink>,
    core_connected: bool,
    core_status: String,
    next_request_id: u64,
    pending_creates: HashMap<u64, PendingCreate>,
    hidden_tab_ids: HashSet<String>,
    notice: Option<String>,
    /// Expiry for transient notices (copy confirmation). Other
    /// notices stay until replaced.
    notice_until: Option<Instant>,
    /// The automatic first tab is requested at most once per GUI
    /// lifetime, so a Core reconnect or list refresh can never
    /// open an extra tab the user did not ask for.
    auto_first_tab_requested: bool,
    /// Interrupt confirmation pending (session_id). Confirmation
    /// requirement is provisional (design 5.3, undecided).
    pending_interrupt: Option<String>,
    /// Interactive shell/REPL lease confirmation pending.
    pending_lease_confirm: Option<String>,
    /// History UI state (M4).
    history_open: bool,
    history_records: Vec<HistoryRecord>,
    history_query: String,
    history_source: String,
    history_filter: RecordingFilter,
    history_filter_projects: String,
    history_filter_substrings: String,
    history_corrupt: i64,
    history_target: String,
    /// Per-tab history filter (「このタブのみ」): captured tab
    /// label plus every identifier its records may carry.
    history_tab_only: bool,
    history_tab_label: String,
    /// Project id and tab title behind `history_tab_label`, so
    /// a project rename can refresh the label in place.
    history_tab_project_id: String,
    history_tab_title: String,
    history_tab_ids: Vec<String>,
    /// History re-run waiting for a just-requested human tab
    /// to be created by Core; executed in that new tab.
    pending_rerun: Option<HistoryRecord>,
    data_dir: Option<PathBuf>,
    local_counter: u64,
    tab_state_loaded: bool,
    /// Codex hook registration UX state (M6).
    hook_open: bool,
    hook_root: String,
    hook_exe: String,
    hook_status: Option<String>,
    hook_message: Option<String>,
    /// Tab rename dialog: (tab identity key, edit buffer).
    rename_tab: Option<(String, String)>,
    /// Project rename dialog: (project id, edit buffer). The
    /// id is the identity; only the display name changes.
    rename_project: Option<(String, String)>,
    /// Project renames not yet acknowledged by Core:
    /// (project id, stored name, cwd). Kept across a Core
    /// disconnect and resent after reconnecting, so a rename
    /// made while Core is unreachable is not silently lost.
    pending_project_renames: Vec<(String, String, String)>,
    /// Running-tab close waiting for confirmation:
    /// (project id, tab identity key, kind, display title).
    /// Identity, not position, so list refreshes between the
    /// click and the decision cannot close the wrong tab.
    pending_close: Option<(String, String, TabKind, String)>,
    /// Environment-diff dialog for one human tab, when open.
    env_diff: Option<EnvDiffView>,
    /// Startup-script registration dialog, when open.
    startup_script: Option<StartupScriptView>,
}

struct PendingCreate {
    project_index: usize,
    cwd: Option<PathBuf>,
    summary: Option<String>,
    focus: bool,
}

impl App {
    fn new(ctx: egui::Context, selftest: Option<PathBuf>) -> App {
        let is_selftest = selftest.is_some();
        let mut app = App {
            ctx,
            projects: Vec::new(),
            active_project: 0,
            ime_preedit: String::new(),
            font_loaded: None,
            spawn_error: None,
            started: Instant::now(),
            first_frame_ms: None,
            selftest: selftest.map(SelfTest::new),
            last_terminal_size: TerminalSize::default(),
            last_active_tab_key: String::new(),
            settings: AppSettings::default(),
            settings_baseline: AppSettings::default(),
            settings_open: false,
            settings_message: None,
            settings_selftest_ok: false,
            selection_restored: false,
            last_saved_selection: (String::new(), String::new(), 0),
            pending_paste: None,
            show_about: false,
            search_open: false,
            search_text: String::new(),
            search_last_line: None,
            search_status: None,
            wheel_remainder: 0.0,
            core: None,
            core_connected: false,
            core_status: "Core 接続中".into(),
            next_request_id: 1,
            pending_creates: HashMap::new(),
            hidden_tab_ids: HashSet::new(),
            notice: None,
            notice_until: None,
            auto_first_tab_requested: false,
            pending_interrupt: None,
            pending_lease_confirm: None,
            history_open: false,
            history_records: Vec::new(),
            history_query: String::new(),
            history_source: String::new(),
            history_filter: RecordingFilter::default(),
            history_filter_projects: String::new(),
            history_filter_substrings: String::new(),
            history_corrupt: 0,
            history_target: String::new(),
            history_tab_only: false,
            history_tab_label: String::new(),
            history_tab_project_id: String::new(),
            history_tab_title: String::new(),
            history_tab_ids: Vec::new(),
            pending_rerun: None,
            data_dir: if is_selftest {
                Some(std::env::temp_dir().join(format!("termlink-selftest-{}", std::process::id())))
            } else {
                crate::core_gui::data_dir()
            },
            local_counter: 0,
            tab_state_loaded: false,
            hook_open: false,
            hook_root: String::new(),
            hook_exe: String::new(),
            hook_status: None,
            hook_message: None,
            rename_tab: None,
            rename_project: None,
            pending_project_renames: Vec::new(),
            pending_close: None,
            env_diff: None,
            startup_script: None,
        };
        // M7 settings: load (broken files fall back to defaults
        // with a notice), restore hidden tabs, apply the theme,
        // and run one retention pass in the background.
        if let Some(dir) = app.data_dir.clone() {
            let (settings, error) = load_settings(&dir);
            app.settings_baseline = settings.clone();
            app.settings = settings;
            if let Some(error) = error {
                app.notice = Some(error);
            }
            app.hidden_tab_ids = app.settings.hidden_tab_ids.iter().cloned().collect();
            if app.selftest.is_some() {
                // Selftest round-trip: save a changed value and
                // read it back from the same data directory.
                let probe = AppSettings {
                    history_limit: 12_345,
                    ..app.settings.clone()
                };
                app.settings_selftest_ok = save_settings(&dir, &probe).is_ok()
                    && load_settings(&dir).0.history_limit == 12_345;
                let _ = save_settings(&dir, &app.settings);
            } else {
                let settings = app.settings.clone();
                std::thread::spawn(move || {
                    let store = DataStore::new(dir, "gui");
                    let _ = store.apply_log_retention(&settings, std::time::SystemTime::now());
                });
            }
        }
        app.apply_theme();
        if app.selftest.is_some() {
            app.core_status = "Core 未接続（selftest）".into();
            app.add_project_local();
        } else {
            let ctx = app.ctx.clone();
            app.core = Some(crate::core_gui::start(move || {
                ctx.request_repaint();
            }));
            // Empty project until Core answers; existing Core
            // sessions are restored from the tab space, and a
            // first human tab is created only when none is live.
            app.projects.push(Project {
                name: "TermLink".into(),
                project_id: "TermLink".into(),
                cwd: std::env::var_os("USERPROFILE").map(PathBuf::from),
                tabs: Vec::new(),
                active_tab: 0,
            });
        }
        app
    }

    fn apply_theme(&self) {
        apply_theme_to(&self.ctx, &self.settings.theme);
    }

    /// Persist settings (GUI is the single writer). Failures are
    /// surfaced as a notice instead of blocking the GUI.
    fn persist_settings(&mut self) {
        self.settings = self.settings.clone().sanitized();
        self.settings.hidden_tab_ids = self.hidden_tab_ids.iter().cloned().collect();
        if let Some(dir) = &self.data_dir {
            // Multi-GUI: reload and merge only this window's
            // changes (relative to its baseline) so a stale copy
            // here cannot overwrite another window's newer save.
            // The write itself is atomic (temp file + rename).
            let disk = load_settings(dir).0;
            let merged = merge_settings(&self.settings_baseline, &self.settings, &disk);
            match save_settings(dir, &merged) {
                Ok(()) => {
                    self.settings_baseline = merged.clone();
                    self.settings = merged;
                    self.hidden_tab_ids = self.settings.hidden_tab_ids.iter().cloned().collect();
                    self.apply_theme();
                }
                Err(error) => {
                    self.notice = Some(format!("設定を保存できませんでした: {error}"));
                }
            }
        }
    }

    /// Record the current project/tab selection into settings
    /// when it changed (M7 selection persistence).
    fn persist_selection_if_changed(&mut self) {
        if self.selftest.is_some() {
            return;
        }
        let project_id = self
            .projects
            .get(self.active_project)
            .map(|project| project.project_id.clone())
            .unwrap_or_default();
        let tab_id = self
            .projects
            .get(self.active_project)
            .and_then(|project| project.tabs.get(project.active_tab))
            .map(|tab| tab.tab_id.clone())
            .unwrap_or_default();
        let key = (
            project_id.clone(),
            tab_id.clone(),
            self.hidden_tab_ids.len(),
        );
        if key != self.last_saved_selection && (!project_id.is_empty() || !tab_id.is_empty()) {
            // Selection is window-local (2026-12-19 spec):
            // recorded in memory only, never saved, so windows
            // cannot overwrite each other's selection and a new
            // window starts from the default selection.
            self.last_saved_selection = key;
            self.settings.active_project_id = project_id;
            self.settings.active_tab_id = tab_id;
        }
    }

    /// Restore the saved project/tab selection once the tabs
    /// exist (Core list and tab state may arrive in any order).
    fn restore_selection(&mut self) {
        if self.selection_restored {
            return;
        }
        let project_id = self.settings.active_project_id.clone();
        let tab_id = self.settings.active_tab_id.clone();
        if project_id.is_empty() && tab_id.is_empty() {
            self.selection_restored = true;
            return;
        }
        if let Some(project_index) = self
            .projects
            .iter()
            .position(|project| project_matches_key(project, &project_id))
        {
            self.active_project = project_index;
            if let Some(tab_index) = self.projects[project_index]
                .tabs
                .iter()
                .position(|tab| tab.tab_id == tab_id)
            {
                self.projects[project_index].active_tab = tab_index;
                self.selection_restored = true;
            } else if tab_id.is_empty() {
                self.selection_restored = true;
            }
        }
    }

    /// Spawn a local-fallback shell session. `tab_id` is the
    /// stable tab identity recorded in history; empty derives
    /// it from the new session id. `restore_state` is the
    /// restarting tab's own recorded diff (None for a new
    /// tab, so diffs never leak between tabs), matching the
    /// Core path.
    fn spawn_local_session(
        &mut self,
        cwd: Option<PathBuf>,
        project_id: &str,
        tab_id: &str,
        restore_state: Option<&TabRestoreState>,
    ) -> Option<(Session, String, Option<PathBuf>)> {
        let ctx = self.ctx.clone();
        self.local_counter += 1;
        let session_id = format!("local-{}-{}", std::process::id(), self.local_counter);
        let tab_id = if tab_id.is_empty() {
            format!("human:{session_id}")
        } else {
            tab_id.to_string()
        };
        let mut env = vec![
            ("TERMLINK_SESSION_ID".to_string(), session_id.clone()),
            ("TERMLINK_TAB_ID".to_string(), tab_id.clone()),
            ("TERMLINK_PROJECT_ID".to_string(), project_id.to_string()),
            (
                "TERMLINK_ENV_SECRET_PATTERNS".to_string(),
                SECRET_ENV_PATTERNS.join(","),
            ),
        ];
        let mut init_script = None;
        let mut history_inbox = None;
        if let Some(dir) = &self.data_dir {
            let inbox = dir
                .join("history-inbox")
                .join(format!("{session_id}.jsonl"));
            env.push((
                "TERMLINK_HISTORY_INBOX".to_string(),
                inbox.to_string_lossy().to_string(),
            ));
            history_inbox = Some(inbox);
            // Per-tab PSReadLine (up-arrow) history, matching
            // the Core path; keyed by the stable tab id.
            env.push((
                "TERMLINK_PSREADLINE_HISTORY".to_string(),
                dir.join("psreadline-history")
                    .join(format!("{}.txt", safe_tab_file_stem(&tab_id)))
                    .to_string_lossy()
                    .to_string(),
            ));
            env.push((
                "TERMLINK_RESTORE_STATE".to_string(),
                tab_restore_path(dir, &tab_id).to_string_lossy().to_string(),
            ));
            // Per-tab startup script, matching the Core
            // path: read fresh from the registration file
            // at spawn. Path and inline forms travel under
            // the names `spawn_env` owns.
            if let Some(startup) = startup_script_for(dir, &tab_id) {
                env.extend(startup.spawn_env());
            }
            let script = dir.join("shell").join("pwsh-init.ps1");
            if let Some(parent) = script.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            if std::fs::write(&script, PWSH_INIT).is_ok() {
                init_script = Some(script);
            }
        }
        let (restore_env, remove_env) = restore_state
            .map(|restore| restore.restore_lists())
            .unwrap_or_default();
        let config = SessionConfig {
            cwd,
            env,
            restore_env,
            remove_env,
            init_script,
        };
        match Session::spawn(self.last_terminal_size, &config, move || {
            ctx.request_repaint();
        }) {
            Ok(session) => Some((session, session_id, history_inbox)),
            Err(e) => {
                self.spawn_error = Some(e);
                None
            }
        }
    }

    fn spawn_local_tab(&mut self, cwd: Option<PathBuf>, project_id: &str) -> Option<Tab> {
        let (session, session_id, history_inbox) =
            self.spawn_local_session(cwd.clone(), project_id, "", None)?;
        let mut tab = Tab::local(String::new(), session, cwd);
        tab.project_id = project_id.to_string();
        tab.tab_id = format!("human:{session_id}");
        tab.session_ids = vec![session_id.clone()];
        tab.session_id = Some(session_id);
        tab.history_inbox = history_inbox;
        Some(tab)
    }

    /// Whether a tab may be restarted in place: ended human
    /// tabs only. Running tabs and Codex tabs never restart.
    fn tab_can_restart(kind: TabKind, running: bool) -> bool {
        kind == TabKind::Human && !running
    }

    /// Restart an ended human tab in place: same tab identity,
    /// name, project, cwd and history linkage, new shell
    /// session. Remote tabs go through Core (shared by every
    /// window, survives Core/GUI restarts); local fallback tabs
    /// respawn in this window.
    fn restart_tab_at(&mut self, project_index: usize, index: usize) {
        let Some(tab) = self
            .projects
            .get(project_index)
            .and_then(|project| project.tabs.get(index))
        else {
            return;
        };
        if !Self::tab_can_restart(tab.kind, tab.running()) {
            return;
        }
        if tab.commands.is_some() && !tab.tab_id.is_empty() {
            // Restart at this window's size, not the size the
            // ended session happened to have.
            let size = self.last_terminal_size;
            let tab_id = tab.tab_id.clone();
            if let Some(core) = &self.core {
                let _ = core.commands.send(CoreCommand::RestartTab {
                    tab_id,
                    cols: size.columns,
                    rows: size.rows,
                });
                self.notice = Some("タブを再開しています".into());
            }
            return;
        }
        // Local fallback: respawn under the same tab identity,
        // recovering the recorded working directory and
        // environment diff exactly like the Core path.
        let tab_cwd = tab.cwd.clone();
        let project_id = self.projects[project_index].project_id.clone();
        let project_cwd = self.projects[project_index].cwd.clone();
        let tab_id = if tab.tab_id.is_empty() {
            tab.session_id
                .as_deref()
                .map(|id| format!("human:{id}"))
                .unwrap_or_default()
        } else {
            tab.tab_id.clone()
        };
        // Final inbox ingest before reading the record, so
        // the last prompt report is not lost.
        if let Some(state) = self.projects[project_index].tabs[index].poll_local_shell_state() {
            if let Some(dir) = &self.data_dir {
                let _ = save_tab_restore(dir, &tab_id, &state);
            }
        }
        let restore_state = self
            .data_dir
            .as_ref()
            .and_then(|dir| load_tab_restore(dir, &tab_id))
            .or_else(|| {
                self.projects[project_index].tabs[index]
                    .restore_state
                    .clone()
            });
        let recorded_cwd = restore_state
            .as_ref()
            .map(|restore| restore.cwd.clone())
            .unwrap_or_default();
        let fallback = project_cwd
            .as_ref()
            .or(tab_cwd.as_ref())
            .map(|path| path.to_string_lossy().to_string())
            .unwrap_or_default();
        let resolution = resolve_restore_cwd(&recorded_cwd, &fallback);
        let cwd = resolution.cwd.clone();
        let actual_cwd = cwd
            .as_ref()
            .map(|path| path.to_string_lossy().to_string())
            .unwrap_or_default();
        // Keep the ended session's screen (memory-only) so the
        // restarted tab shows it above a separator, matching
        // the Core path.
        let restore_lines = match &self.projects[project_index].tabs[index].backend {
            Backend::Local(session) => session.restore_lines(),
            Backend::Remote(_) => Vec::new(),
        };
        let Some((mut session, session_id, history_inbox)) =
            self.spawn_local_session(cwd.clone(), &project_id, &tab_id, restore_state.as_ref())
        else {
            return;
        };
        session.seed_restored(&restore_lines);
        let tab = &mut self.projects[project_index].tabs[index];
        tab.backend = Backend::Local(session);
        tab.tab_id = tab_id;
        if !tab.session_ids.contains(&session_id) {
            tab.session_ids.push(session_id.clone());
        }
        tab.session_id = Some(session_id);
        tab.state = "running".into();
        tab.exit_code = None;
        tab.awaiting_input = false;
        tab.inbox_offset = 0;
        tab.inbox_partial.clear();
        tab.history_inbox = history_inbox;
        tab.cwd = cwd;
        self.projects[project_index].active_tab = index;
        self.notice = Some(restart_notice(
            resolution.fell_back,
            &recorded_cwd,
            &actual_cwd,
        ));
    }

    /// Open the environment-diff view for a human tab. Local
    /// tabs answer from their latest inbox report (persisted
    /// record as backup); remote tabs ask Core, which
    /// ingests the inbox first so the view is current as of
    /// the last prompt. Codex tabs have no shell diff.
    fn open_env_diff(&mut self, project_index: usize, index: usize) {
        let Some(tab) = self
            .projects
            .get(project_index)
            .and_then(|project| project.tabs.get(index))
        else {
            return;
        };
        if tab.kind != TabKind::Human {
            return;
        }
        let tab_id = tab.tab_id.clone();
        let title = tab.display_title();
        let session_id = tab.session_id.clone().unwrap_or_default();
        let is_local = matches!(tab.backend, Backend::Local(_));
        if is_local {
            if let Some(state) = self.projects[project_index].tabs[index].poll_local_shell_state() {
                if let Some(dir) = &self.data_dir {
                    let _ = save_tab_restore(dir, &tab_id, &state);
                }
            }
            let state = self.projects[project_index].tabs[index]
                .restore_state
                .clone()
                .or_else(|| {
                    self.data_dir
                        .as_ref()
                        .and_then(|dir| load_tab_restore(dir, &tab_id))
                });
            self.env_diff = Some(EnvDiffView {
                tab_id,
                title,
                state,
                loading: false,
            });
            return;
        }
        self.env_diff = Some(EnvDiffView {
            tab_id: tab_id.clone(),
            title,
            state: None,
            loading: true,
        });
        let sent = self.core.as_ref().is_some_and(|core| {
            core.commands
                .send(CoreCommand::GetTabEnv { tab_id, session_id })
                .is_ok()
        });
        if !sent {
            // Core unreachable: fall back to the record file
            // this machine shares with Core.
            if let Some(view) = &mut self.env_diff {
                view.loading = false;
                view.state = self
                    .data_dir
                    .as_ref()
                    .and_then(|dir| load_tab_restore(dir, &view.tab_id));
            }
        }
    }

    /// Open the startup-script registration dialog for a
    /// human tab. The registration file is shared with
    /// Core (same data directory) and with hand edits;
    /// Core reads it fresh at spawn, so saving here takes
    /// effect on the tab's next session start without any
    /// IPC. Codex tabs have no shell to run a script in.
    fn open_startup_script(&mut self, project_index: usize, index: usize) {
        let Some(tab) = self
            .projects
            .get(project_index)
            .and_then(|project| project.tabs.get(index))
        else {
            return;
        };
        if tab.kind != TabKind::Human || tab.tab_id.is_empty() {
            return;
        }
        let tab_id = tab.tab_id.clone();
        let title = tab.display_title();
        let current = self
            .data_dir
            .as_ref()
            .and_then(|dir| startup_script_for(dir, &tab_id));
        // The dialog opens on whichever form is registered
        // (path when there is none), with that form's
        // buffer seeded; the other form starts empty.
        self.startup_script = Some(StartupScriptView::new(
            tab_id,
            title,
            current,
            if self.data_dir.is_none() {
                Some("データディレクトリが無効なため登録できません".into())
            } else {
                None
            },
        ));
    }

    fn startup_script_window(&mut self, ctx: &egui::Context) {
        let Some(mut view) = self.startup_script.take() else {
            return;
        };
        let (action, _) = show_startup_script_dialog(ctx, &mut view);
        match action {
            StartupScriptAction::None => {
                self.startup_script = Some(view);
            }
            StartupScriptAction::Cancel => {}
            StartupScriptAction::Clear => {
                if let Some(dir) = &self.data_dir {
                    match set_startup_script(dir, &view.tab_id, None) {
                        Ok(()) => {
                            self.notice = Some("起動スクリプトの登録を解除しました".into());
                        }
                        Err(error) => {
                            view.error = Some(format!("解除できませんでした: {error}"));
                            self.startup_script = Some(view);
                        }
                    }
                }
            }
            StartupScriptAction::Save => {
                // Only the selected form is validated and
                // saved; it replaces whichever form was
                // registered before.
                match view.registration() {
                    Ok(script) => {
                        if let Some(dir) = &self.data_dir {
                            match set_startup_script(dir, &view.tab_id, Some(&script)) {
                                Ok(()) => {
                                    self.notice = Some(match &script {
                                        StartupScript::Path(_) => {
                                            "起動スクリプトを登録しました（次回セッション開始時から実行）"
                                                .into()
                                        }
                                        StartupScript::Inline { kind, .. } => format!(
                                            "起動スクリプト（直接入力・{}）を登録しました（次回セッション開始時から実行）",
                                            kind.label()
                                        ),
                                    });
                                }
                                Err(error) => {
                                    view.error = Some(format!("保存できませんでした: {error}"));
                                    self.startup_script = Some(view);
                                }
                            }
                        } else {
                            view.error =
                                Some("データディレクトリが無効なため登録できません".into());
                            self.startup_script = Some(view);
                        }
                    }
                    Err(message) => {
                        // Keep the dialog open with the reason;
                        // an invalid path or body is never
                        // saved silently.
                        view.error = Some(message);
                        self.startup_script = Some(view);
                    }
                }
            }
        }
    }

    fn add_project_local(&mut self) {
        let cwd = std::env::var_os("USERPROFILE").map(PathBuf::from);
        let name = next_project_name(&self.projects);
        let tab = self.spawn_local_tab(cwd.clone(), &name.clone());
        self.projects.push(Project {
            project_id: name.clone(),
            name,
            cwd,
            tabs: tab.into_iter().collect(),
            active_tab: 0,
        });
        self.active_project = self.projects.len() - 1;
    }

    fn add_project(&mut self) {
        if self.core.is_none() {
            self.add_project_local();
            return;
        }
        let cwd = std::env::var_os("USERPROFILE").map(PathBuf::from);
        let name = next_project_name(&self.projects);
        self.projects.push(Project {
            project_id: name.clone(),
            name,
            cwd: cwd.clone(),
            tabs: Vec::new(),
            active_tab: 0,
        });
        self.active_project = self.projects.len() - 1;
        self.sync_tab_state();
        self.request_human_tab(self.active_project, cwd, None, true);
    }

    fn request_human_tab(
        &mut self,
        project_index: usize,
        cwd: Option<PathBuf>,
        summary: Option<String>,
        focus: bool,
    ) {
        let Some(core) = &self.core else {
            let project_id = self.projects[project_index].project_id.clone();
            if let Some(tab) = self.spawn_local_tab(cwd, &project_id) {
                let project = &mut self.projects[project_index];
                project.tabs.push(tab);
                if focus {
                    project.active_tab = project.tabs.len() - 1;
                }
            }
            return;
        };
        let request_id = self.next_request_id;
        self.next_request_id += 1;
        let project_id = self.projects[project_index].project_id.clone();
        self.pending_creates.insert(
            request_id,
            PendingCreate {
                project_index,
                cwd: cwd.clone(),
                summary,
                focus,
            },
        );
        let sent = core.commands.send(CoreCommand::CreateHuman {
            request_id,
            project_id,
            cwd: cwd
                .as_ref()
                .map(|path| path.to_string_lossy().to_string())
                .unwrap_or_default(),
            cols: self.last_terminal_size.columns,
            rows: self.last_terminal_size.rows,
        });
        if sent.is_err() {
            self.pending_creates.remove(&request_id);
            let project_id = self.projects[project_index].project_id.clone();
            if let Some(tab) = self.spawn_local_tab(cwd, &project_id) {
                let project = &mut self.projects[project_index];
                project.tabs.push(tab);
                if focus {
                    project.active_tab = project.tabs.len() - 1;
                }
            }
        }
    }

    fn add_tab(&mut self) {
        let cwd = self.projects[self.active_project].cwd.clone();
        let index = self.active_project;
        self.request_human_tab(index, cwd, None, true);
    }

    fn active_tab_mut(&mut self) -> Option<&mut Tab> {
        let project = self.projects.get_mut(self.active_project)?;
        project.tabs.get_mut(project.active_tab)
    }

    fn close_tab_at(&mut self, project_index: usize, index: usize) {
        let Some(project) = self.projects.get_mut(project_index) else {
            return;
        };
        if index >= project.tabs.len() {
            return;
        }
        let tab = project.tabs.remove(index);
        if project.active_tab >= project.tabs.len() && !project.tabs.is_empty() {
            project.active_tab = project.tabs.len() - 1;
        }
        // Tombstone every closed tab in this window: a session
        // list fetched before the close reached Core must not
        // resurrect it on the next refresh/reconnect. Human
        // tabs are also forgotten by Core (close_session drops
        // the ledger record); Codex tabs stay hidden here.
        let tombstone = if !tab.tab_id.is_empty() {
            tab.tab_id.clone()
        } else if let Some(session_id) = &tab.session_id {
            match tab.kind {
                TabKind::Human => format!("human:{session_id}"),
                TabKind::Codex => String::new(),
            }
        } else {
            String::new()
        };
        if !tombstone.is_empty() {
            self.hidden_tab_ids.insert(tombstone);
        }
        match tab.kind {
            TabKind::Human => {
                // The restore record belongs to the tab:
                // closing forgets it (Core does the same on
                // close_session; deleting here also covers
                // local tabs and a Core that is unreachable).
                if !tab.tab_id.is_empty() {
                    if let Some(dir) = &self.data_dir {
                        delete_tab_restore(dir, &tab.tab_id);
                        // The startup-script registration is
                        // forgotten with the tab too (Core
                        // does the same on close_session).
                        delete_startup_script(dir, &tab.tab_id);
                    }
                }
                // Remote human tab: closing ends the Core-owned
                // shell. Local tab drop already killed it.
                if let (Some(commands), Some(session_id)) = (&tab.commands, &tab.session_id) {
                    let _ = commands.send(CoreCommand::Close {
                        session_id: session_id.clone(),
                    });
                }
            }
            TabKind::Codex => {
                // Closing a Codex tab only hides it here; the
                // execution belongs to the Proxy and continues.
                if !tab.tab_id.is_empty() {
                    self.hidden_tab_ids.insert(tab.tab_id.clone());
                    self.sync_tab_state();
                }
            }
        }
    }

    /// Entry point for every close gesture (x button, tab
    /// context menu, file menu). Running tabs ask first
    /// (2026-12-26 request); ended tabs close at once.
    fn request_close_tab(&mut self, project_index: usize, index: usize) {
        let Some(tab) = self
            .projects
            .get(project_index)
            .and_then(|project| project.tabs.get(index))
        else {
            return;
        };
        if close_needs_confirmation(tab.running()) {
            let project_id = self.projects[project_index].project_id.clone();
            self.pending_close = Some((
                project_id,
                Self::tab_key(tab),
                tab.kind,
                tab.display_title(),
            ));
        } else {
            self.close_tab_at(project_index, index);
        }
    }

    fn close_active_tab(&mut self) {
        let index = self.projects[self.active_project].active_tab;
        let project_index = self.active_project;
        self.request_close_tab(project_index, index);
    }

    /// Resolve a confirmed close by identity. If the tab is
    /// gone (closed in another window, list refreshed) or no
    /// longer running, do nothing rather than closing
    /// whatever now sits at the old position.
    fn confirm_pending_close(&mut self) {
        let Some((project_id, key, _kind, _title)) = self.pending_close.take() else {
            return;
        };
        if let Some((project_index, index)) = Self::close_target(&self.projects, &project_id, &key)
        {
            self.close_tab_at(project_index, index);
        }
    }

    fn close_target(projects: &[Project], project_id: &str, key: &str) -> Option<(usize, usize)> {
        if key.is_empty() {
            return None;
        }
        projects
            .iter()
            .enumerate()
            .find_map(|(project_index, project)| {
                if project.project_id != project_id {
                    return None;
                }
                project
                    .tabs
                    .iter()
                    .position(|tab| Self::tab_key(tab) == key)
                    .map(|index| (project_index, index))
            })
    }

    fn project_index_for(&mut self, project_id: &str, cwd: Option<&PathBuf>) -> usize {
        let key = if project_id.is_empty() {
            cwd.and_then(|path| {
                path.file_name()
                    .map(|name| name.to_string_lossy().to_string())
            })
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| "TermLink".into())
        } else {
            project_id.to_string()
        };
        if let Some(index) = self
            .projects
            .iter()
            .position(|project| project_matches_key(project, &key))
        {
            return index;
        }
        self.projects.push(Project {
            name: key.clone(),
            project_id: key,
            cwd: cwd.cloned(),
            tabs: Vec::new(),
            active_tab: 0,
        });
        self.projects.len() - 1
    }

    fn find_tab_mut(&mut self, session_id: &str) -> Option<&mut Tab> {
        self.projects
            .iter_mut()
            .flat_map(|project| project.tabs.iter_mut())
            .find(|tab| {
                tab.session_id.as_deref() == Some(session_id)
                    || tab.session_ids.iter().any(|id| id == session_id)
            })
    }

    fn request_snapshot(&self, session_id: &str) {
        if let Some(core) = &self.core {
            let _ = core.commands.send(CoreCommand::Snapshot {
                session_id: session_id.to_string(),
            });
        }
    }

    fn apply_connected(&mut self, records: Vec<SessionRecord>, tabs: Vec<TabGroup>) {
        self.core_connected = true;
        self.core_status = "Core 稼働中".into();
        let commands = match &self.core {
            Some(core) => core.commands.clone(),
            None => return,
        };
        let record_by_id: HashMap<String, SessionRecord> = records
            .into_iter()
            .map(|record| (record.session_id.clone(), record))
            .collect();
        let mut restored_human = false;
        let mut snapshot_requests: Vec<String> = Vec::new();
        // Prune remote human tabs Core no longer reports: closing
        // a human tab forgets its ledger record, so another
        // window closing it (or this window before a reconnect)
        // must not leave a zombie tab behind. Local fallback
        // tabs and Codex tabs (window-local hiding) are kept.
        let reported: HashSet<&str> = tabs
            .iter()
            .filter(|group| group.visible)
            .map(|group| group.tab_id.as_str())
            .collect();
        for project in &mut self.projects {
            project.tabs.retain(|tab| {
                !(tab.kind == TabKind::Human
                    && tab.commands.is_some()
                    && !tab.tab_id.is_empty()
                    && !reported.contains(tab.tab_id.as_str()))
            });
            if project.active_tab >= project.tabs.len() && !project.tabs.is_empty() {
                project.active_tab = project.tabs.len() - 1;
            }
        }
        for group in tabs.iter().filter(|group| group.visible) {
            if self.hidden_tab_ids.contains(&group.tab_id) {
                continue;
            }
            let latest = record_by_id.get(&group.latest_session_id);
            let cwd = latest
                .map(|record| record.cwd.clone())
                .filter(|cwd| !cwd.is_empty())
                .map(PathBuf::from);
            let project_index = self.project_index_for(&group.project_id, cwd.as_ref());
            let kind = match group.kind {
                SessionKind::Human => TabKind::Human,
                SessionKind::Codex => TabKind::Codex,
            };
            if kind == TabKind::Human
                && latest.map(|record| record.state) == Some(SessionState::Running)
            {
                restored_human = true;
            }
            // Deduplicate across every project, not only the
            // group's project: a tab created locally in one
            // project must not be duplicated when a list refresh
            // reports it under another project id.
            let existing = self
                .projects
                .iter_mut()
                .flat_map(|project| project.tabs.iter_mut())
                .find(|tab| tab.tab_id == group.tab_id);
            match existing {
                Some(tab) => {
                    tab.title = group.title.clone();
                    tab.session_ids = group.session_ids.clone();
                    if tab.session_id.as_deref() != Some(group.latest_session_id.as_str()) {
                        tab.session_id = Some(group.latest_session_id.clone());
                        snapshot_requests.push(group.latest_session_id.clone());
                    }
                    if let Some(record) = latest {
                        tab.state = record.state.as_str().into();
                        tab.exit_code = record.exit_code;
                        tab.command = record.command.clone();
                        tab.rewritten_command = record.rewritten_command.clone();
                        tab.tty = record.tty;
                        if tab.cwd.is_none() && !record.cwd.is_empty() {
                            tab.cwd = Some(PathBuf::from(&record.cwd));
                        }
                        tab.lease_owner = record.lease_owner.clone();
                        tab.awaiting_input =
                            record.awaiting_input && record.state == SessionState::Running;
                    }
                }
                None => {
                    let title = group.title.clone();
                    let mut tab = Tab::remote(
                        title,
                        kind,
                        group.tab_id.clone(),
                        group.latest_session_id.clone(),
                        group.project_id.clone(),
                        cwd,
                        commands.clone(),
                    );
                    tab.session_ids = group.session_ids.clone();
                    if let Some(record) = latest {
                        tab.state = record.state.as_str().into();
                        tab.exit_code = record.exit_code;
                        tab.command = record.command.clone();
                        tab.rewritten_command = record.rewritten_command.clone();
                        tab.tty = record.tty;
                        if tab.cwd.is_none() && !record.cwd.is_empty() {
                            tab.cwd = Some(PathBuf::from(&record.cwd));
                        }
                        tab.lease_owner = record.lease_owner.clone();
                        tab.awaiting_input =
                            record.awaiting_input && record.state == SessionState::Running;
                    }
                    // Automatic tabs never steal focus.
                    self.projects[project_index].tabs.push(tab);
                    snapshot_requests.push(group.latest_session_id.clone());
                }
            }
        }
        for session_id in snapshot_requests {
            self.request_snapshot(&session_id);
        }
        merge_duplicate_projects(&mut self.projects, &mut self.active_project);
        self.restore_selection();
        // First run with no live human session: open one tab in
        // the initial project. Reconnects with live sessions
        // restore instead of creating duplicates.
        let any_tab = self.projects.iter().any(|project| !project.tabs.is_empty());
        if !restored_human
            && !any_tab
            && self.pending_creates.is_empty()
            && !self.auto_first_tab_requested
        {
            self.auto_first_tab_requested = true;
            let cwd = self.projects[self.active_project].cwd.clone();
            let index = self.active_project;
            self.request_human_tab(index, cwd, None, true);
        }
    }

    fn apply_core_event(&mut self, event: CoreEvent) {
        match event {
            CoreEvent::Connected { records, tabs } => self.apply_connected(records, tabs),
            CoreEvent::Disconnected => {
                self.core_connected = false;
                self.core_status = "Core 未接続（ローカル動作）".into();
                // Degrade: if nothing is open yet, open a local tab
                // so the GUI is usable without Core.
                let any_tab = self.projects.iter().any(|project| !project.tabs.is_empty());
                if !any_tab && self.pending_creates.is_empty() && !self.auto_first_tab_requested {
                    self.auto_first_tab_requested = true;
                    let cwd = self.projects[self.active_project].cwd.clone();
                    let project_id = self.projects[self.active_project].project_id.clone();
                    if let Some(tab) = self.spawn_local_tab(cwd, &project_id) {
                        self.projects[self.active_project].tabs.push(tab);
                    }
                }
            }
            CoreEvent::Chunk {
                session_id,
                seq,
                data,
            } => {
                if let Some(tab) = self.find_tab_mut(&session_id) {
                    if tab.session_id.as_deref() == Some(session_id.as_str()) {
                        if let Backend::Remote(view) = &mut tab.backend {
                            view.feed_chunk(seq, &data);
                        }
                    }
                }
            }
            CoreEvent::Registered {
                session_id,
                kind,
                project_id,
                codex_thread_id,
                command,
                rewritten_command,
                cwd,
                tty,
            } => {
                if kind != "codex" {
                    return;
                }
                let tab_id = format!("codex:{project_id}:{codex_thread_id}");
                if self.hidden_tab_ids.contains(&tab_id) {
                    return;
                }
                let project_index = self.project_index_for(&project_id, None);
                let commands = match &self.core {
                    Some(core) => core.commands.clone(),
                    None => return,
                };
                let snapshot_after;
                let existing = self.projects[project_index]
                    .tabs
                    .iter_mut()
                    .find(|tab| tab.tab_id == tab_id);
                match existing {
                    Some(tab) => {
                        if !tab.session_ids.contains(&session_id) {
                            tab.session_ids.push(session_id.clone());
                        }
                        tab.session_id = Some(session_id.clone());
                        tab.state = "running".into();
                        tab.exit_code = None;
                        tab.awaiting_input = false;
                        tab.command = command;
                        tab.rewritten_command = rewritten_command;
                        tab.tty = tty;
                        if !cwd.is_empty() {
                            tab.cwd = Some(PathBuf::from(&cwd));
                        }
                        let mut header = format!("\r\n--- Codex: {} ---\r\n", tab.command);
                        if tty {
                            header.push_str(
                                "TTY経路の実行です。出力は端末へ直接表示され、このタブには中継されません。中断は可能です。\r\n",
                            );
                        }
                        if let Backend::Remote(view) = &mut tab.backend {
                            view.feed_text(&header);
                        }
                        snapshot_after = true;
                    }
                    None => {
                        let mut tab = Tab::remote(
                            String::new(),
                            TabKind::Codex,
                            tab_id,
                            session_id.clone(),
                            project_id,
                            None,
                            commands,
                        );
                        tab.command = command;
                        tab.rewritten_command = rewritten_command;
                        tab.tty = tty;
                        if !cwd.is_empty() {
                            tab.cwd = Some(PathBuf::from(&cwd));
                        }
                        if tty {
                            tab.summary_pending = Some(
                                "TTY経路の実行です。出力は端末へ直接表示され、このタブには中継されません。中断は可能です。\r\n"
                                    .into(),
                            );
                        }
                        self.projects[project_index].tabs.push(tab);
                        snapshot_after = true;
                    }
                }
                if snapshot_after {
                    self.request_snapshot(&session_id);
                }
                // Refresh aggregation (folding, counts) without
                // moving focus.
                if let Some(core) = &self.core {
                    let _ = core.commands.send(CoreCommand::RefreshList);
                }
            }
            CoreEvent::State {
                session_id,
                state,
                exit_code,
            } => {
                if let Some(tab) = self.find_tab_mut(&session_id) {
                    if tab.session_id.as_deref() == Some(session_id.as_str()) {
                        if state != "running" {
                            tab.awaiting_input = false;
                        }
                        tab.state = state;
                        tab.exit_code = exit_code;
                    }
                }
            }
            CoreEvent::ShellState {
                session_id,
                awaiting_input,
            } => {
                if let Some(tab) = self.find_tab_mut(&session_id) {
                    if tab.session_id.as_deref() == Some(session_id.as_str()) && tab.running() {
                        tab.awaiting_input = awaiting_input;
                    }
                }
            }
            CoreEvent::Resized {
                session_id,
                cols,
                rows,
            } => {
                if let Some(tab) = self.find_tab_mut(&session_id) {
                    if tab.session_id.as_deref() == Some(session_id.as_str()) {
                        tab.adopt_size(TerminalSize {
                            columns: cols,
                            rows,
                        });
                    }
                }
            }
            CoreEvent::Snapshot {
                session_id,
                snapshot_text,
                gap,
                lease_owner,
                interactive,
                held,
            } => {
                if let Some(tab) = self.find_tab_mut(&session_id) {
                    if !lease_owner.is_empty() {
                        tab.lease_owner = lease_owner;
                    }
                    tab.interactive = interactive;
                    tab.held = held;
                }
                if let Some(bundle) = SnapshotBundle::from_text(&snapshot_text) {
                    if let Some(tab) = self.find_tab_mut(&session_id) {
                        if tab.session_id.as_deref() == Some(session_id.as_str()) {
                            // The snapshot grid is authoritative:
                            // restoring its lines into a differently
                            // sized grid wraps/shifts content and
                            // misplaces the cursor.
                            tab.adopt_size(TerminalSize {
                                columns: bundle.current.columns.max(1),
                                rows: bundle.current.rows.max(1),
                            });
                            let lines: Vec<String> = bundle
                                .current
                                .lines
                                .iter()
                                .map(|line| line.text.clone())
                                .collect();
                            if let Backend::Remote(view) = &mut tab.backend {
                                view.restore(
                                    &lines,
                                    bundle.seq,
                                    bundle.pending_tail.clone(),
                                    bundle.current.cursor_line,
                                    bundle.current.cursor_column,
                                );
                                if gap {
                                    view.mark_gap();
                                }
                            }
                            if let Some(summary) = tab.summary_pending.take() {
                                if let Backend::Remote(view) = &mut tab.backend {
                                    view.feed_text(&summary);
                                }
                            }
                        }
                    }
                }
            }
            CoreEvent::Lease {
                session_id,
                lease_owner,
                epoch: _,
                interactive,
                held,
                held_known,
            } => {
                let mut refresh = false;
                if let Some(tab) = self.find_tab_mut(&session_id) {
                    tab.lease_owner = lease_owner;
                    if interactive {
                        tab.interactive = true;
                    }
                    if held_known {
                        tab.held = held;
                    } else {
                        refresh = true;
                    }
                }
                if refresh {
                    if let Some(core) = &self.core {
                        let _ = core.commands.send(CoreCommand::RefreshHeld { session_id });
                    }
                }
            }
            CoreEvent::LeaseConfirmRequired { session_id } => {
                self.pending_lease_confirm = Some(session_id);
            }
            CoreEvent::Created {
                request_id,
                session_id,
            } => {
                if let Some(pending) = self.pending_creates.remove(&request_id) {
                    let commands = match &self.core {
                        Some(core) => core.commands.clone(),
                        None => return,
                    };
                    let project_id = self.projects[pending.project_index].project_id.clone();
                    let mut tab = Tab::remote(
                        String::new(),
                        TabKind::Human,
                        format!("human:{session_id}"),
                        session_id.clone(),
                        project_id,
                        pending.cwd,
                        commands,
                    );
                    tab.summary_pending = pending.summary;
                    let project = &mut self.projects[pending.project_index];
                    project.tabs.push(tab);
                    if pending.focus {
                        project.active_tab = project.tabs.len() - 1;
                    }
                    self.request_snapshot(&session_id);
                    if pending.focus {
                        if let Some(record) = self.pending_rerun.take() {
                            self.active_project = pending.project_index;
                            self.history_target = format!("human:{session_id}");
                            self.history_rerun(&record);
                        }
                    }
                }
            }
            CoreEvent::History {
                records,
                filter,
                corrupt_lines,
            } => {
                self.history_records = records;
                self.history_filter_projects = filter.excluded_projects.join(", ");
                self.history_filter_substrings = filter.excluded_substrings.join(", ");
                self.history_filter = filter;
                self.history_corrupt = corrupt_lines;
            }
            CoreEvent::TabState { jsonl } => self.apply_tab_state(&jsonl),
            CoreEvent::TabRestarted {
                tab_id,
                session_id,
                title,
                cwd,
                cwd_fallback,
                recorded_cwd,
            } => {
                let mut snapshot = None;
                for project in &mut self.projects {
                    for tab in &mut project.tabs {
                        if tab.tab_id == tab_id {
                            if !tab.session_ids.contains(&session_id) {
                                tab.session_ids.push(session_id.clone());
                            }
                            tab.session_id = Some(session_id.clone());
                            tab.state = "running".into();
                            tab.exit_code = None;
                            tab.awaiting_input = false;
                            tab.title = title.clone();
                            if !cwd.is_empty() {
                                tab.cwd = Some(PathBuf::from(&cwd));
                            }
                            snapshot = Some(session_id.clone());
                        }
                    }
                }
                if let Some(session_id) = snapshot {
                    self.request_snapshot(&session_id);
                    self.notice = Some(restart_notice(cwd_fallback, &recorded_cwd, &cwd));
                } else if let Some(core) = &self.core {
                    // Tab not in this window yet: refresh the list
                    // so it appears with the new session.
                    let _ = core.commands.send(CoreCommand::RefreshList);
                }
            }
            CoreEvent::TabEnv {
                tab_id,
                found,
                restore_jsonl,
            } => {
                if let Some(view) = &mut self.env_diff {
                    if view.tab_id == tab_id {
                        view.loading = false;
                        view.state = if found {
                            TabRestoreState::from_text(&restore_jsonl)
                        } else {
                            None
                        };
                    }
                }
            }
            CoreEvent::TabRenamed { tab_id, title } => {
                for project in &mut self.projects {
                    for tab in &mut project.tabs {
                        if tab.tab_id == tab_id {
                            tab.title = title.clone();
                        }
                    }
                }
            }
            CoreEvent::ProjectRenamed { project_id, name } => {
                // Acknowledgement (own rename) or another
                // window's rename: either way the stored name
                // is authoritative now.
                self.pending_project_renames
                    .retain(|(id, stored, _)| !(id == &project_id && stored == &name));
                self.apply_project_rename(&project_id, &name);
            }
            CoreEvent::ProjectRenameFailed { project_id, error } => {
                // Keep the rename pending (resent after the
                // next reconnect) and say so instead of
                // pretending it was saved.
                self.notice = Some(format!(
                    "プロジェクト名を保存できませんでした（再接続時に再送します）: {error}"
                ));
                let _ = project_id;
            }
            CoreEvent::Retention { message } => {
                self.settings_message = Some(message.clone());
                self.notice = Some(message);
            }
            CoreEvent::CreateFailed { request_id, error } => {
                self.spawn_error = Some(error);
                if let Some(pending) = self.pending_creates.remove(&request_id) {
                    let project_id = self.projects[pending.project_index].project_id.clone();
                    if let Some(tab) = self.spawn_local_tab(pending.cwd, &project_id) {
                        let fallback_key = Self::tab_key(&tab);
                        let project = &mut self.projects[pending.project_index];
                        project.tabs.push(tab);
                        if pending.focus {
                            project.active_tab = project.tabs.len() - 1;
                        }
                        if pending.focus {
                            if let Some(record) = self.pending_rerun.take() {
                                self.active_project = pending.project_index;
                                self.history_target = fallback_key;
                                self.history_rerun(&record);
                            }
                        }
                    }
                }
            }
        }
    }

    fn poll_core_events(&mut self) {
        let mut events = Vec::new();
        if let Some(core) = &self.core {
            while let Ok(event) = core.events.try_recv() {
                events.push(event);
            }
        }
        for event in events {
            self.apply_core_event(event);
        }
    }

    /// First-stage handover (X4): open a human tab in the same
    /// project/cwd as the finished Codex tab, carrying the
    /// command, exit code and output tail as history context.
    fn handover_active_codex_tab(&mut self) {
        let project_index = self.active_project;
        let Some(tab) = self.projects[project_index]
            .tabs
            .get(self.projects[project_index].active_tab)
        else {
            return;
        };
        if tab.kind != TabKind::Codex {
            return;
        }
        let cwd = tab
            .cwd
            .clone()
            .or_else(|| self.projects[project_index].cwd.clone());
        let mut summary = String::from("\r\n--- Codex 引き継ぎ ---\r\n");
        if !tab.command.is_empty() {
            summary.push_str(&format!("コマンド: {}\r\n", tab.command));
        }
        summary.push_str(&format!(
            "状態: {}{}\r\n",
            tab.state,
            tab.exit_code
                .map(|code| format!("（終了コード {code}）"))
                .unwrap_or_default()
        ));
        let tail: Vec<String> = tab
            .grid_lines()
            .into_iter()
            .filter(|line| !line.trim().is_empty())
            .collect();
        let start = tail.len().saturating_sub(20);
        for line in &tail[start..] {
            summary.push_str(line);
            summary.push_str("\r\n");
        }
        summary.push_str("--- ここから人間用セッション ---\r\n");
        self.request_human_tab(project_index, cwd, Some(summary), true);
    }

    /// Persist project definitions via Core (single writer).
    /// Core merges instead of replacing, so this window's
    /// possibly stale copy cannot revert another window's
    /// project rename or drop its projects. Display names are
    /// written in stored form (empty = default).
    fn sync_tab_state(&self) {
        if !self.tab_state_loaded {
            return;
        }
        let Some(core) = &self.core else { return };
        let mut lines: Vec<String> = Vec::new();
        for project in &self.projects {
            lines.push(termlink_core::json::encode_object(&[
                (
                    "kind",
                    termlink_core::json::JsonValue::Str("project".into()),
                ),
                (
                    "project_id",
                    termlink_core::json::JsonValue::Str(project.project_id.clone()),
                ),
                (
                    "name",
                    termlink_core::json::JsonValue::Str(stored_project_name(project)),
                ),
                (
                    "cwd",
                    termlink_core::json::JsonValue::Str(
                        project
                            .cwd
                            .as_ref()
                            .map(|path| path.to_string_lossy().to_string())
                            .unwrap_or_default(),
                    ),
                ),
            ]));
        }
        // Hidden Codex tabs are window-local and are not shared
        // through Core tab state: hiding a tab in one window
        // must not hide it in another or in a new window.
        let _ = core.commands.send(CoreCommand::SetTabState {
            jsonl: lines.join("\n"),
        });
    }

    fn apply_tab_state(&mut self, jsonl: &str) {
        for line in jsonl.lines() {
            let Ok(object) = termlink_core::json::decode_object(line) else {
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
                "project" => {
                    let project_id = get("project_id");
                    if project_id.is_empty() {
                        continue;
                    }
                    let cwd = get("cwd");
                    let name = project_display_name(&project_id, &get("name"));
                    // Projects may already exist in this window
                    // (the initial project, or ones restored
                    // from Core sessions, which arrive before
                    // the tab state): their stored display name
                    // must still be applied, or a rename would
                    // not survive a GUI restart.
                    if let Some(project) = self
                        .projects
                        .iter_mut()
                        .find(|project| project_matches_key(project, &project_id))
                    {
                        // A rename this window made while Core
                        // was unreachable wins over the stored
                        // copy until Core acknowledges it.
                        if !self
                            .pending_project_renames
                            .iter()
                            .any(|(id, _, _)| fold_project_key(id) == fold_project_key(&project_id))
                        {
                            project.name = name;
                        }
                        if project.cwd.is_none() && !cwd.is_empty() {
                            project.cwd = Some(PathBuf::from(cwd));
                        }
                        continue;
                    }
                    self.projects.push(Project {
                        name,
                        project_id,
                        cwd: if cwd.is_empty() {
                            None
                        } else {
                            Some(PathBuf::from(cwd))
                        },
                        tabs: Vec::new(),
                        active_tab: 0,
                    });
                }
                // Hidden tabs are window-local; any legacy
                // shared entries are ignored so a new window
                // starts with every tab visible.
                "hidden" => {}
                _ => {}
            }
        }
        merge_duplicate_projects(&mut self.projects, &mut self.active_project);
        self.tab_state_loaded = true;
        self.restore_selection();
        self.flush_pending_project_renames();
    }

    /// (Re)send project renames Core has not acknowledged yet.
    /// Called after (re)connecting, once the tab state has been
    /// applied; the broadcast acknowledgement clears each entry.
    fn flush_pending_project_renames(&mut self) {
        if !self.core_connected {
            return;
        }
        let Some(core) = &self.core else { return };
        for (project_id, name, cwd) in self.pending_project_renames.clone() {
            let _ = core.commands.send(CoreCommand::RenameProject {
                project_id,
                name,
                cwd,
            });
        }
    }

    /// Apply a project display name (own rename or another
    /// window's broadcast). Only the display form changes.
    fn apply_project_rename(&mut self, project_id: &str, stored_name: &str) {
        let display = project_display_name(project_id, stored_name);
        for project in &mut self.projects {
            if fold_project_key(&project.project_id) == fold_project_key(project_id) {
                project.name = display.clone();
            }
        }
        // Renaming onto an existing project's id or name makes
        // the two the same project to the user; merge instead
        // of showing the name twice.
        merge_duplicate_projects(&mut self.projects, &mut self.active_project);
        if self.history_tab_only && self.history_tab_project_id == project_id {
            self.history_tab_label = format!("{} / {}", display, self.history_tab_title);
        }
    }

    /// Start renaming the tab at (project_index, tab_index).
    fn begin_rename_tab(&mut self, project_index: usize, tab_index: usize) {
        if let Some(tab) = self
            .projects
            .get(project_index)
            .and_then(|project| project.tabs.get(tab_index))
        {
            let key = Self::tab_key(tab);
            if !key.is_empty() {
                self.rename_tab = Some((key, tab.display_title()));
            }
        }
    }

    /// Confirm the rename dialog. Empty resets to the default
    /// title. Remote tabs persist through Core (shared by all
    /// windows and across restarts); local fallback tabs keep
    /// the name in memory only.
    fn confirm_rename_tab(&mut self) {
        let Some((key, buffer)) = self.rename_tab.take() else {
            return;
        };
        let Some((project_index, tab_index)) = self.find_tab_position(&key) else {
            return;
        };
        let tab = &mut self.projects[project_index].tabs[tab_index];
        tab.title = sanitized_rename(&buffer, default_tab_title(tab.kind));
        let tab_id = tab.tab_id.clone();
        let stored = tab.title.clone();
        // Local fallback tabs keep the name in memory only;
        // Core does not know their tab id.
        if !tab_id.is_empty() && tab.commands.is_some() {
            if let Some(core) = &self.core {
                let _ = core.commands.send(CoreCommand::RenameTab {
                    tab_id,
                    title: stored,
                });
            }
        }
    }

    fn rename_tab_window(&mut self, ctx: &egui::Context) {
        if self.rename_tab.is_none() {
            return;
        }
        let mut open = true;
        let mut confirm = false;
        let mut cancel = false;
        egui::Window::new("タブ名を変更")
            .collapsible(false)
            .resizable(false)
            .open(&mut open)
            .show(ctx, |ui| {
                if let Some((_, buffer)) = &mut self.rename_tab {
                    let response = ui.add(
                        egui::TextEdit::singleline(buffer)
                            .hint_text("空欄で既定の名前に戻ります")
                            .desired_width(240.0),
                    );
                    response.request_focus();
                    if response.lost_focus()
                        && ui.input(|input| input.key_pressed(egui::Key::Enter))
                    {
                        confirm = true;
                    }
                }
                ui.label("空欄にすると既定の名前（pwsh / Codex）に戻ります。");
                ui.horizontal(|ui| {
                    if ui.button("変更").clicked() {
                        confirm = true;
                    }
                    if ui.button("キャンセル").clicked() {
                        cancel = true;
                    }
                });
            });
        if ctx.input(|input| input.key_pressed(egui::Key::Escape)) {
            cancel = true;
        }
        if cancel || !open {
            self.rename_tab = None;
        } else if confirm {
            self.confirm_rename_tab();
        }
    }

    /// Start renaming the project at `project_index`. The
    /// dialog edits the display name only.
    fn begin_rename_project(&mut self, project_index: usize) {
        if let Some(project) = self.projects.get(project_index) {
            self.rename_project = Some((project.project_id.clone(), project.name.clone()));
        }
    }

    /// Confirm the project rename dialog. Empty (or the
    /// default name) resets to the default display. The name
    /// persists through Core tab state, shared by every window
    /// and across restarts; identity, root and tab/history/hook
    /// linkage are unchanged. While Core is unreachable the
    /// rename stays pending and is resent on reconnect.
    fn confirm_rename_project(&mut self) {
        let Some((project_id, buffer)) = self.rename_project.take() else {
            return;
        };
        let stored = sanitized_rename(&buffer, &project_id);
        let cwd = self
            .projects
            .iter()
            .find(|project| fold_project_key(&project.project_id) == fold_project_key(&project_id))
            .and_then(|project| project.cwd.as_ref())
            .map(|path| path.to_string_lossy().to_string())
            .unwrap_or_default();
        self.apply_project_rename(&project_id, &stored);
        if self.core.is_none() {
            // Local-only mode (selftest): memory only, like a
            // local tab rename.
            return;
        }
        self.pending_project_renames
            .retain(|(id, _, _)| id != &project_id);
        self.pending_project_renames.push((project_id, stored, cwd));
        if self.core_connected {
            self.flush_pending_project_renames();
        } else {
            self.notice = Some("プロジェクト名はCore再接続時に保存されます".into());
        }
    }

    fn rename_project_window(&mut self, ctx: &egui::Context) {
        let Some((project_id, _)) = self.rename_project.clone() else {
            return;
        };
        let mut open = true;
        let mut confirm = false;
        let mut cancel = false;
        egui::Window::new("プロジェクト名を変更")
            .collapsible(false)
            .resizable(false)
            .open(&mut open)
            .show(ctx, |ui| {
                if let Some((_, buffer)) = &mut self.rename_project {
                    let response = ui.add(
                        egui::TextEdit::singleline(buffer)
                            .hint_text("空欄で既定の名前に戻ります")
                            .desired_width(240.0),
                    );
                    response.request_focus();
                    if response.lost_focus()
                        && ui.input(|input| input.key_pressed(egui::Key::Enter))
                    {
                        confirm = true;
                    }
                }
                ui.label(format!(
                    "空欄にすると既定の名前（{project_id}）に戻ります。表示名だけが変わり、プロジェクトの同一性やhook登録は変わりません。"
                ));
                ui.horizontal(|ui| {
                    if ui.button("変更").clicked() {
                        confirm = true;
                    }
                    if ui.button("キャンセル").clicked() {
                        cancel = true;
                    }
                });
            });
        if ctx.input(|input| input.key_pressed(egui::Key::Escape)) {
            cancel = true;
        }
        if cancel || !open {
            self.rename_project = None;
        } else if confirm {
            self.confirm_rename_project();
        }
    }

    fn open_history(&mut self) {
        // Default the re-run target to the tab that is active
        // right now, every time the history opens. Keeping a
        // target chosen in an earlier history session silently
        // re-runs in that old tab (labels are identical pwsh
        // tabs), so the tab the user just opened appears to
        // vanish when selection jumps back to the old tab
        // (2026-12-19 real-device feedback).
        self.history_target = self
            .projects
            .get(self.active_project)
            .and_then(|project| project.tabs.get(project.active_tab))
            .filter(|tab| tab.kind == TabKind::Human && tab.running())
            .map(Self::tab_key)
            .unwrap_or_default();
        if self.history_tab_only {
            // 「このタブのみ」always means the tab active when
            // the history opens.
            self.capture_history_tab_filter();
        }
        self.history_open = true;
        self.refresh_history();
    }

    /// Relative age of a history record for the list label, so
    /// commands from an earlier session of a restarted tab are
    /// recognisable as old instead of looking foreign. Relative
    /// wording avoids a timezone dependency.
    fn history_age_label(ts_ms: i64, now_ms: i64) -> String {
        let diff = (now_ms - ts_ms).max(0);
        let minutes = diff / 60_000;
        if minutes < 1 {
            "たった今".into()
        } else if minutes < 60 {
            format!("{minutes}分前")
        } else if minutes < 60 * 24 {
            format!("{}時間前", minutes / 60)
        } else if minutes < 60 * 24 * 30 {
            format!("{}日前", minutes / (60 * 24))
        } else {
            format!("{}か月前", minutes / (60 * 24 * 30))
        }
    }

    /// Every identifier a tab's history records may carry: the
    /// stable tab id, each session id (legacy records used the
    /// session id as tab_id), and the human tab-id form of
    /// each session.
    fn history_tab_accepted_ids(tab_id: &str, session_ids: &[String]) -> Vec<String> {
        let mut ids: Vec<String> = Vec::new();
        let mut push = |id: String| {
            if !id.is_empty() && !ids.contains(&id) {
                ids.push(id);
            }
        };
        push(tab_id.to_string());
        for session_id in session_ids {
            push(session_id.clone());
            push(format!("human:{session_id}"));
        }
        ids
    }

    /// Capture the active tab as the history filter target.
    /// Returns false (and clears the filter) when the active
    /// tab has no identity to filter by.
    fn capture_history_tab_filter(&mut self) -> bool {
        let captured = self
            .projects
            .get(self.active_project)
            .and_then(|project| {
                project
                    .tabs
                    .get(project.active_tab)
                    .map(|tab| (project.name.clone(), project.project_id.clone(), tab))
            })
            .map(|(project_name, project_id, tab)| {
                let mut session_ids = tab.session_ids.clone();
                if let Some(session_id) = &tab.session_id {
                    if !session_ids.contains(session_id) {
                        session_ids.push(session_id.clone());
                    }
                }
                (
                    format!("{} / {}", project_name, tab.display_title()),
                    project_id,
                    tab.display_title(),
                    Self::history_tab_accepted_ids(&tab.tab_id, &session_ids),
                )
            });
        match captured {
            Some((label, project_id, title, ids)) if !ids.is_empty() => {
                self.history_tab_label = label;
                self.history_tab_project_id = project_id;
                self.history_tab_title = title;
                self.history_tab_ids = ids;
                true
            }
            _ => {
                self.history_tab_only = false;
                self.history_tab_label.clear();
                self.history_tab_project_id.clear();
                self.history_tab_title.clear();
                self.history_tab_ids.clear();
                false
            }
        }
    }

    fn history_tab_filter_ids(&self) -> Vec<String> {
        if self.history_tab_only {
            self.history_tab_ids.clone()
        } else {
            Vec::new()
        }
    }

    fn refresh_history(&mut self) {
        if self.core_connected {
            if let Some(core) = &self.core {
                let _ = core.commands.send(CoreCommand::ListHistory {
                    query: self.history_query.clone(),
                    source: self.history_source.clone(),
                    tab_ids: self.history_tab_filter_ids(),
                });
                return;
            }
        }
        self.refresh_history_local();
    }

    /// Local fallback: ingest shell inboxes into the GUI's own
    /// history segment (record ids deduplicate against Core's
    /// segment later), then read the merged history directly.
    fn refresh_history_local(&mut self) {
        let Some(dir) = self.data_dir.clone() else {
            return;
        };
        let store = DataStore::new(dir.clone(), "gui");
        let filter = store.load_recording_filter();
        let inbox_dir = dir.join("history-inbox");
        if let Ok(entries) = std::fs::read_dir(&inbox_dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.extension().is_some_and(|ext| ext == "jsonl") {
                    if let Ok(text) = std::fs::read_to_string(&path) {
                        for line in text.lines() {
                            if let Some(record) = HistoryRecord::from_line(line) {
                                if filter.should_record(&record.project_id, &record.command) {
                                    let _ = store.append_history(&record);
                                }
                            }
                        }
                    }
                }
            }
        }
        if let Ok(read) = store.read_history() {
            self.history_corrupt = read.corrupt_lines as i64;
            self.history_records = filter_history_by_tab_ids(
                search_history(&read.records, &self.history_query, &self.history_source),
                &self.history_tab_filter_ids(),
            )
            .into_iter()
            .take(500)
            .cloned()
            .collect();
        }
        self.history_filter_projects = filter.excluded_projects.join(", ");
        self.history_filter_substrings = filter.excluded_substrings.join(", ");
        self.history_filter = filter;
    }

    fn history_delete(&mut self, record_id: &str) {
        if self.core_connected {
            if let Some(core) = &self.core {
                let _ = core.commands.send(CoreCommand::DeleteHistory {
                    record_id: record_id.to_string(),
                    query: self.history_query.clone(),
                    source: self.history_source.clone(),
                    tab_ids: self.history_tab_filter_ids(),
                });
                return;
            }
        }
        if let Some(dir) = &self.data_dir {
            let _ = DataStore::new(dir.clone(), "gui").delete_history(record_id);
        }
        self.refresh_history_local();
    }

    fn history_pin(&mut self, record_id: &str, pinned: bool) {
        if self.core_connected {
            if let Some(core) = &self.core {
                let _ = core.commands.send(CoreCommand::PinHistory {
                    record_id: record_id.to_string(),
                    pinned,
                    query: self.history_query.clone(),
                    source: self.history_source.clone(),
                    tab_ids: self.history_tab_filter_ids(),
                });
                return;
            }
        }
        if let Some(dir) = &self.data_dir {
            let ts = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as i64)
                .unwrap_or(0);
            let _ = DataStore::new(dir.clone(), "gui").pin_history(record_id, pinned, ts);
        }
        self.refresh_history_local();
    }

    fn history_save_filter(&mut self) {
        let split = |text: &str| -> Vec<String> {
            text.split(',')
                .map(|item| item.trim().to_string())
                .filter(|item| !item.is_empty())
                .collect()
        };
        self.history_filter.excluded_projects = split(&self.history_filter_projects);
        self.history_filter.excluded_substrings = split(&self.history_filter_substrings);
        if self.core_connected {
            if let Some(core) = &self.core {
                let _ = core.commands.send(CoreCommand::SetRecordingFilter {
                    filter: self.history_filter.clone(),
                    query: self.history_query.clone(),
                    source: self.history_source.clone(),
                    tab_ids: self.history_tab_filter_ids(),
                });
                return;
            }
        }
        if let Some(dir) = &self.data_dir {
            let _ = DataStore::new(dir.clone(), "gui").save_recording_filter(&self.history_filter);
        }
        self.refresh_history_local();
    }

    /// Identity key for a tab, stable across tab insertions and
    /// removals (unlike a project:tab index pair, which silently
    /// points at a different tab when the tab space changes).
    fn tab_key(tab: &Tab) -> String {
        if !tab.tab_id.is_empty() {
            tab.tab_id.clone()
        } else if let Some(session_id) = &tab.session_id {
            format!("session:{session_id}")
        } else {
            String::new()
        }
    }

    /// Human tabs that can receive a re-run, as (key, label).
    /// Keys are tab identities, not positions.
    fn history_targets(&self) -> Vec<(String, String)> {
        let mut targets = Vec::new();
        for project in self.projects.iter() {
            for (index, tab) in project.tabs.iter().enumerate() {
                if tab.kind == TabKind::Human && tab.running() {
                    let key = Self::tab_key(tab);
                    if !key.is_empty() {
                        // Human tabs all read "pwsh"; include the
                        // position and a short session suffix so
                        // the chosen target is identifiable.
                        let suffix = tab
                            .session_id
                            .as_deref()
                            .map(|id| {
                                let tail: String = id
                                    .chars()
                                    .rev()
                                    .take(4)
                                    .collect::<String>()
                                    .chars()
                                    .rev()
                                    .collect();
                                format!(" …{tail}")
                            })
                            .unwrap_or_default();
                        targets.push((
                            key,
                            format!(
                                "{} / {} #{}{}",
                                project.name,
                                tab.display_title(),
                                index + 1,
                                suffix
                            ),
                        ));
                    }
                }
            }
        }
        targets
    }

    /// Locate a tab by identity key.
    fn find_tab_position(&self, key: &str) -> Option<(usize, usize)> {
        for (project_index, project) in self.projects.iter().enumerate() {
            for (tab_index, tab) in project.tabs.iter().enumerate() {
                if Self::tab_key(tab) == key {
                    return Some((project_index, tab_index));
                }
            }
        }
        None
    }

    /// Resolve which tab a history re-run goes to: an explicit
    /// valid choice wins, then the active tab, then the first
    /// human tab. Pure for regression tests.
    fn resolve_history_target(
        target_keys: &[String],
        chosen: &str,
        active_key: &str,
    ) -> Option<String> {
        if target_keys.iter().any(|key| key == chosen) {
            Some(chosen.to_string())
        } else if target_keys.iter().any(|key| key == active_key) {
            Some(active_key.to_string())
        } else {
            target_keys.first().cloned()
        }
    }

    /// A re-run clicked while a focused new tab is still being
    /// created must wait for that tab instead of falling back
    /// to an older tab, unless the user explicitly chose a
    /// different existing target.
    fn should_queue_rerun(
        pending_focus_create: bool,
        target_keys: &[String],
        chosen: &str,
        active_key: &str,
    ) -> bool {
        pending_focus_create
            && !(target_keys.iter().any(|key| key == chosen) && chosen != active_key)
    }

    /// Explicit re-run: move to the recorded cwd, then send the
    /// command. Multi-line commands go through bracketed paste
    /// when available so they arrive as one edit buffer, then
    /// Enter executes. Nothing runs without this action.
    fn history_rerun(&mut self, record: &HistoryRecord) {
        // Resolve the target by tab identity. The chosen tab is
        // the one that both receives the command and becomes the
        // visible tab; re-running never opens a new tab.
        let targets = self.history_targets();
        let target_keys: Vec<String> = targets.iter().map(|(key, _)| key.clone()).collect();
        let active_key = self
            .projects
            .get(self.active_project)
            .and_then(|project| project.tabs.get(project.active_tab))
            .map(Self::tab_key)
            .unwrap_or_default();
        // New tab just requested but not yet created by Core:
        // it is not in the target list yet, so falling back
        // would run in an older tab and move selection away
        // from the new tab. Queue and run in the new tab.
        let pending_focus_create = self.pending_creates.values().any(|pending| pending.focus);
        if Self::should_queue_rerun(
            pending_focus_create,
            &target_keys,
            &self.history_target,
            &active_key,
        ) {
            self.pending_rerun = Some(record.clone());
            self.history_open = false;
            self.notice = Some("新しいタブの作成後に履歴から再実行します".into());
            return;
        }
        let key = Self::resolve_history_target(&target_keys, &self.history_target, &active_key)
            .unwrap_or_default();
        let Some((project_index, tab_index)) = self.find_tab_position(&key) else {
            self.notice = Some("再実行先の人間用タブがありません".into());
            return;
        };
        self.active_project = project_index;
        if let Some(project) = self.projects.get_mut(project_index) {
            project.active_tab = tab_index;
        }
        let Some(tab) = self
            .projects
            .get_mut(project_index)
            .and_then(|project| project.tabs.get_mut(tab_index))
        else {
            return;
        };
        tab.scroll_bottom();
        if !record.cwd_before.is_empty() {
            let escaped = record.cwd_before.replace('\'', "''");
            tab.write_str(&format!("Set-Location -LiteralPath '{escaped}'\r"));
        }
        let bracketed = tab.mode().contains(TermMode::BRACKETED_PASTE);
        match prepare_paste(&record.command, bracketed) {
            PasteAction::Send(bytes) => {
                tab.write_str(&bytes);
                tab.write_str("\r");
            }
            PasteAction::Confirm { text, .. } => {
                // Explicit re-run is the confirmation.
                tab.write_str(&confirmed_paste_bytes(&text));
                tab.write_str("\r");
            }
        }
        self.history_target = key;
        self.history_open = false;
        self.notice = Some("履歴から再実行しました".into());
    }

    fn cycle_tab(&mut self, forward: bool) {
        let project = &mut self.projects[self.active_project];
        if project.tabs.len() < 2 {
            return;
        }
        let len = project.tabs.len();
        project.active_tab = if forward {
            (project.active_tab + 1) % len
        } else {
            (project.active_tab + len - 1) % len
        };
    }

    fn cycle_project(&mut self, forward: bool) {
        if self.projects.len() < 2 {
            return;
        }
        let len = self.projects.len();
        self.active_project = if forward {
            (self.active_project + 1) % len
        } else {
            (self.active_project + len - 1) % len
        };
    }

    fn copy_selection(&mut self, ctx: &egui::Context) -> bool {
        let text = self
            .active_tab_mut()
            .and_then(|session| session.selection_text());
        match text {
            Some(text) if !text.is_empty() => {
                ctx.copy_text(text);
                // Real-device feedback (2026-12-19): copying must
                // be visible, since the clipboard change itself
                // is not. Shown briefly in the status bar.
                self.notice = Some("クリップボードにコピーしました".into());
                self.notice_until = Some(Instant::now() + std::time::Duration::from_millis(2500));
                ctx.request_repaint_after(std::time::Duration::from_millis(2600));
                true
            }
            _ => false,
        }
    }

    /// Whether the active tab has a selection that would
    /// actually copy something. A selection over blank cells
    /// can yield empty text; that counts as no selection for
    /// key routing, so Ctrl+C still interrupts and Enter
    /// still sends instead of being swallowed by a copy of
    /// nothing. Whitespace-only text is non-empty and copies.
    fn has_copyable_selection(&mut self) -> bool {
        self.active_tab_mut()
            .and_then(|session| session.selection_text())
            .map(|text| !text.is_empty())
            .unwrap_or(false)
    }

    /// Copy the selection and clear it, as Windows Terminal
    /// does after a copy action (and as right-click copy
    /// already did here).
    fn copy_selection_and_clear(&mut self, ctx: &egui::Context) -> bool {
        if self.copy_selection(ctx) {
            if let Some(session) = self.active_tab_mut() {
                session.clear_selection();
            }
            true
        } else {
            false
        }
    }

    /// Paste clipboard text into the active session, applying the
    /// bracketed-paste / multi-line confirmation rules.
    fn paste_text(&mut self, text: &str) {
        let bracketed = self
            .active_tab_mut()
            .map(|session| session.mode().contains(TermMode::BRACKETED_PASTE))
            .unwrap_or(false);
        match prepare_paste(text, bracketed) {
            PasteAction::Send(bytes) => {
                if let Some(session) = self.active_tab_mut() {
                    session.scroll_bottom();
                    session.write_str(&bytes);
                }
            }
            PasteAction::Confirm { text, lines } => {
                self.pending_paste = Some((text, lines));
            }
        }
    }

    fn paste_from_clipboard(&mut self) {
        match arboard::Clipboard::new().and_then(|mut clipboard| clipboard.get_text()) {
            Ok(text) => self.paste_text(&text),
            Err(_) => {
                // Empty or non-text clipboard: nothing to paste.
            }
        }
    }

    fn run_search(&mut self) {
        let needle = self.search_text.clone();
        if needle.is_empty() {
            return;
        }
        let before = self.search_last_line;
        let hit = self
            .active_tab_mut()
            .and_then(|session| session.search(&needle, before));
        match hit {
            Some(line) => {
                self.search_last_line = Some(line);
                self.search_status = None;
            }
            None => {
                self.search_last_line = None;
                self.search_status = Some("見つかりませんでした".to_string());
            }
        }
    }

    fn active_tab_human_lease(&self) -> bool {
        self.projects
            .get(self.active_project)
            .and_then(|project| project.tabs.get(project.active_tab))
            .map(|tab| tab.lease_owner == "human")
            .unwrap_or(false)
    }

    fn active_tab_is_codex(&self) -> bool {
        self.projects
            .get(self.active_project)
            .and_then(|project| project.tabs.get(project.active_tab))
            .map(|tab| tab.kind == TabKind::Codex)
            .unwrap_or(false)
    }

    /// UI surfaces that own the keyboard while visible. While
    /// any of them is open, no key/text/IME/paste event may
    /// reach the terminal behind them (2026-12-19 feedback:
    /// typing in the tab-rename dialog also typed into the
    /// terminal, because only search/history/settings were
    /// guarded, and only for plain text).
    fn ui_input_block(&self) -> UiInputBlock {
        UiInputBlock {
            rename: self.rename_tab.is_some() || self.rename_project.is_some(),
            search: self.search_open,
            history: self.history_open,
            settings: self.settings_open,
            hook: self.hook_open,
            interrupt_confirm: self.pending_interrupt.is_some(),
            lease_confirm: self.pending_lease_confirm.is_some(),
            paste_confirm: self.pending_paste.is_some(),
            close_confirm: self.pending_close.is_some(),
            about: self.show_about,
            env_diff: self.env_diff.is_some(),
            startup_script: self.startup_script.is_some(),
        }
    }

    fn handle_input(&mut self, ctx: &egui::Context) {
        if self.selftest.is_some() {
            return;
        }
        let events = ctx.input(|input| input.events.clone());
        let block = self.ui_input_block();
        if block.blocks_terminal_keyboard() {
            // The open surface owns the keyboard: drop every
            // event here so nothing leaks to the human tab or
            // the Codex stdin/lease path behind it. The search
            // bar alone keeps its Escape / Ctrl+Shift+F close.
            self.ime_preedit.clear();
            if block.search_only() {
                for event in &events {
                    if let egui::Event::Key {
                        key,
                        pressed: true,
                        modifiers,
                        ..
                    } = event
                    {
                        let toggle = *key == egui::Key::F
                            && modifiers.ctrl
                            && modifiers.shift
                            && !modifiers.alt;
                        if *key == egui::Key::Escape || toggle {
                            self.search_open = false;
                        }
                    }
                }
            }
            return;
        }
        let mut modifiers = ctx.input(|input| input.modifiers);
        for event in events {
            match event {
                egui::Event::ModifiersChanged(changed) => {
                    modifiers = changed;
                }
                // egui-winit translates Ctrl+C / Ctrl+X into
                // clipboard events and never emits the Key event,
                // so without this arm Ctrl+C silently did
                // nothing in the terminal (2026-12-21 feedback).
                // Dialogs and other keyboard-owning surfaces
                // returned above, so their TextEdit copy/cut
                // still works through the same events.
                egui::Event::Copy => {
                    self.handle_clipboard_key(ctx, true, modifiers);
                }
                egui::Event::Cut => {
                    self.handle_clipboard_key(ctx, false, modifiers);
                }
                egui::Event::Text(text) => {
                    if self.active_tab_is_codex() && !self.active_tab_human_lease() {
                        self.notice = Some("Codexタブへの入力は操作権の取得が必要です".into());
                        continue;
                    }
                    // During IME composition, commit events are the
                    // source of truth; plain text arrives here.
                    if self.ime_preedit.is_empty() {
                        if let Some(session) = self.active_tab_mut() {
                            session.scroll_bottom();
                            session.clear_selection();
                            session.write_str(&text);
                        }
                    }
                }
                egui::Event::Ime(egui::ImeEvent::Preedit { text, .. }) => {
                    self.ime_preedit = text;
                }
                egui::Event::Ime(egui::ImeEvent::Commit(text)) => {
                    self.ime_preedit.clear();
                    if let Some(session) = self.active_tab_mut() {
                        session.scroll_bottom();
                        session.clear_selection();
                        session.write_str(&text);
                    }
                }
                egui::Event::Paste(text) => {
                    self.paste_text(&text);
                }
                egui::Event::Key {
                    key,
                    pressed: true,
                    modifiers,
                    ..
                } => {
                    if self.handle_shortcut(ctx, key, modifiers) {
                        continue;
                    }
                    if let Some(session) = self.active_tab_mut() {
                        let app_cursor = session.mode().contains(TermMode::APP_CURSOR);
                        if let Some(sequence) = encode_key(key, modifiers, app_cursor) {
                            session.scroll_bottom();
                            session.clear_selection();
                            session.write_str(&sequence);
                        }
                    }
                }
                _ => {}
            }
        }
    }

    /// Clipboard events reaching the terminal (no dialog or
    /// other keyboard-owning surface open), following the
    /// Windows Terminal defaults (2026-12-22): Ctrl+C copies
    /// when text is selected and is SIGINT otherwise (the
    /// same event also covers Ctrl+Insert, which egui-winit
    /// does not distinguish from Ctrl+C, so with a selection
    /// it copies and without one it interrupts). Ctrl+X is
    /// the control character, the dedicated Copy key copies
    /// the selection, and Shift+Delete keeps its encoding.
    fn handle_clipboard_key(
        &mut self,
        ctx: &egui::Context,
        is_copy: bool,
        modifiers: egui::Modifiers,
    ) {
        let has_selection = self.has_copyable_selection();
        match clipboard_key_action(is_copy, modifiers, has_selection) {
            ClipboardKeyAction::CtrlC => self.send_ctrl_c(),
            ClipboardKeyAction::CtrlX => {
                if self.active_tab_is_codex() && !self.active_tab_human_lease() {
                    self.notice = Some("Codexタブへの入力は操作権の取得が必要です".into());
                    return;
                }
                if let Some(session) = self.active_tab_mut() {
                    session.scroll_bottom();
                    session.clear_selection();
                    session.write_str("\x18");
                }
            }
            ClipboardKeyAction::ShiftDelete => {
                if let Some(session) = self.active_tab_mut() {
                    if let Some(sequence) = encode_key(egui::Key::Delete, modifiers, false) {
                        session.scroll_bottom();
                        session.clear_selection();
                        session.write_str(&sequence);
                    }
                }
            }
            ClipboardKeyAction::CopySelection => {
                self.copy_selection_and_clear(ctx);
            }
            ClipboardKeyAction::Ignore => {}
        }
    }

    /// Ctrl+C in the active tab. Human tabs and Codex tabs
    /// under a human lease receive the ETX byte, which ConPTY
    /// turns into CTRL_C_EVENT for the foreground program
    /// (verified on hardware 2026-12-21: Start-Sleep, ping -t
    /// and a Python loop all interrupt). A running Codex tab
    /// without the lease takes the same interrupt path as the
    /// interrupt button, which is lease-independent and
    /// honours the confirmation setting.
    fn send_ctrl_c(&mut self) {
        if self.active_tab_is_codex() && !self.active_tab_human_lease() {
            let target = self
                .projects
                .get(self.active_project)
                .and_then(|project| project.tabs.get(project.active_tab))
                .filter(|tab| tab.running())
                .and_then(|tab| tab.session_id.clone());
            match target {
                Some(session_id) => {
                    if self.settings.interrupt_confirm {
                        self.pending_interrupt = Some(session_id);
                    } else if let Some(core) = &self.core {
                        let _ = core.commands.send(CoreCommand::Interrupt { session_id });
                    }
                }
                None => {
                    self.notice = Some("Codexタブへの入力は操作権の取得が必要です".into());
                }
            }
            return;
        }
        if let Some(session) = self.active_tab_mut() {
            session.scroll_bottom();
            session.clear_selection();
            session.write_str("\x03");
        }
    }

    /// GUI shortcuts, intercepted before terminal encoding.
    /// Copy/paste follow the Windows Terminal defaults:
    /// Ctrl+Shift+C/V always copy/paste, Enter copies and
    /// Escape clears while a selection is active, and
    /// Shift+Insert pastes (Ctrl+V arrives as a paste event).
    /// Returns true when handled.
    fn handle_shortcut(
        &mut self,
        ctx: &egui::Context,
        key: egui::Key,
        modifiers: egui::Modifiers,
    ) -> bool {
        let has_selection = self.has_copyable_selection();
        match selection_key_action(key, modifiers, has_selection) {
            SelectionKeyAction::CopySelection => {
                self.copy_selection_and_clear(ctx);
                return true;
            }
            SelectionKeyAction::ClearSelection => {
                if let Some(session) = self.active_tab_mut() {
                    session.clear_selection();
                }
                return true;
            }
            SelectionKeyAction::Paste => {
                self.paste_from_clipboard();
                return true;
            }
            SelectionKeyAction::Pass => {}
        }
        if modifiers.ctrl && modifiers.shift && !modifiers.alt {
            match key {
                egui::Key::C => {
                    self.copy_selection_and_clear(ctx);
                    return true;
                }
                egui::Key::V => {
                    self.paste_from_clipboard();
                    return true;
                }
                egui::Key::A => {
                    if let Some(session) = self.active_tab_mut() {
                        session.select_all();
                    }
                    return true;
                }
                egui::Key::F => {
                    self.search_open = !self.search_open;
                    self.search_last_line = None;
                    self.search_status = None;
                    return true;
                }
                egui::Key::T => {
                    self.add_tab();
                    return true;
                }
                egui::Key::H => {
                    self.open_history();
                    return true;
                }
                _ => {}
            }
        }
        if modifiers.shift && !modifiers.ctrl && !modifiers.alt {
            match key {
                egui::Key::PageUp => {
                    if let Some(session) = self.active_tab_mut() {
                        session.scroll_page(true);
                    }
                    return true;
                }
                egui::Key::PageDown => {
                    if let Some(session) = self.active_tab_mut() {
                        session.scroll_page(false);
                    }
                    return true;
                }
                egui::Key::Home => {
                    if let Some(session) = self.active_tab_mut() {
                        session.scroll_top();
                    }
                    return true;
                }
                egui::Key::End => {
                    if let Some(session) = self.active_tab_mut() {
                        session.scroll_bottom();
                    }
                    return true;
                }
                _ => {}
            }
        }
        false
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum MenuAction {
    NewTab,
    AddProject,
    RenameProject,
    CloseTab,
    Quit,
    Copy,
    Paste,
    SelectAll,
    ClearSelection,
    Search,
    History,
    ToggleRightClickPaste,
    NextTab,
    PrevTab,
    NextProject,
    PrevProject,
    ScrollTop,
    ScrollBottom,
    About,
    HookRegistration,
    Settings,
}

impl App {
    fn apply_menu_action(&mut self, ctx: &egui::Context, action: MenuAction) {
        match action {
            MenuAction::NewTab => self.add_tab(),
            MenuAction::AddProject => self.add_project(),
            MenuAction::RenameProject => {
                let index = self.active_project;
                self.begin_rename_project(index);
            }
            MenuAction::CloseTab => self.close_active_tab(),
            MenuAction::Quit => ctx.send_viewport_cmd(egui::ViewportCommand::Close),
            MenuAction::Copy => {
                self.copy_selection(ctx);
            }
            MenuAction::Paste => self.paste_from_clipboard(),
            MenuAction::SelectAll => {
                if let Some(session) = self.active_tab_mut() {
                    session.select_all();
                }
            }
            MenuAction::ClearSelection => {
                if let Some(session) = self.active_tab_mut() {
                    session.clear_selection();
                }
            }
            MenuAction::Search => {
                self.search_open = true;
                self.search_last_line = None;
            }
            MenuAction::History => self.open_history(),
            MenuAction::ToggleRightClickPaste => {
                self.settings.right_click_paste = !self.settings.right_click_paste;
                self.persist_settings();
            }
            MenuAction::Settings => self.open_settings(),
            MenuAction::NextTab => self.cycle_tab(true),
            MenuAction::PrevTab => self.cycle_tab(false),
            MenuAction::NextProject => self.cycle_project(true),
            MenuAction::PrevProject => self.cycle_project(false),
            MenuAction::ScrollTop => {
                if let Some(session) = self.active_tab_mut() {
                    session.scroll_top();
                }
            }
            MenuAction::ScrollBottom => {
                if let Some(session) = self.active_tab_mut() {
                    session.scroll_bottom();
                }
            }
            MenuAction::About => self.show_about = true,
            MenuAction::HookRegistration => self.open_hook_window(),
        }
    }

    fn menu_bar(&mut self, ui: &mut egui::Ui) {
        let has_selection = self
            .projects
            .get(self.active_project)
            .and_then(|project| project.tabs.get(project.active_tab))
            .map(|tab| tab.has_selection())
            .unwrap_or(false);
        let right_click_paste = self.settings.right_click_paste;
        let mut action: Option<MenuAction> = None;
        egui::Panel::top("menu_bar").show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.menu_button("ファイル", |ui| {
                    if ui.button("新規タブ  Ctrl+Shift+T").clicked() {
                        action = Some(MenuAction::NewTab);
                        ui.close();
                    }
                    if ui.button("プロジェクト追加").clicked() {
                        action = Some(MenuAction::AddProject);
                        ui.close();
                    }
                    if ui.button("プロジェクト名を変更").clicked() {
                        action = Some(MenuAction::RenameProject);
                        ui.close();
                    }
                    if ui.button("タブを閉じる").clicked() {
                        action = Some(MenuAction::CloseTab);
                        ui.close();
                    }
                    ui.separator();
                    if ui.button("設定").clicked() {
                        action = Some(MenuAction::Settings);
                        ui.close();
                    }
                    ui.separator();
                    if ui.button("終了").clicked() {
                        action = Some(MenuAction::Quit);
                        ui.close();
                    }
                });
                ui.menu_button("編集", |ui| {
                    if ui
                        .add_enabled(has_selection, egui::Button::new("コピー  Ctrl+Shift+C"))
                        .clicked()
                    {
                        action = Some(MenuAction::Copy);
                        ui.close();
                    }
                    if ui.button("貼り付け  Ctrl+Shift+V").clicked() {
                        action = Some(MenuAction::Paste);
                        ui.close();
                    }
                    if ui.button("すべて選択  Ctrl+Shift+A").clicked() {
                        action = Some(MenuAction::SelectAll);
                        ui.close();
                    }
                    if ui
                        .add_enabled(has_selection, egui::Button::new("選択解除"))
                        .clicked()
                    {
                        action = Some(MenuAction::ClearSelection);
                        ui.close();
                    }
                    ui.separator();
                    if ui.button("検索  Ctrl+Shift+F").clicked() {
                        action = Some(MenuAction::Search);
                        ui.close();
                    }
                    if ui.button("履歴  Ctrl+Shift+H").clicked() {
                        action = Some(MenuAction::History);
                        ui.close();
                    }
                    ui.separator();
                    let mut checked = right_click_paste;
                    if ui
                        .checkbox(&mut checked, "右クリックで貼り付け（選択中はコピー）")
                        .changed()
                    {
                        action = Some(MenuAction::ToggleRightClickPaste);
                    }
                });
                ui.menu_button("表示", |ui| {
                    if ui.button("次のタブ").clicked() {
                        action = Some(MenuAction::NextTab);
                        ui.close();
                    }
                    if ui.button("前のタブ").clicked() {
                        action = Some(MenuAction::PrevTab);
                        ui.close();
                    }
                    if ui.button("次のプロジェクト").clicked() {
                        action = Some(MenuAction::NextProject);
                        ui.close();
                    }
                    if ui.button("前のプロジェクト").clicked() {
                        action = Some(MenuAction::PrevProject);
                        ui.close();
                    }
                    ui.separator();
                    if ui.button("最上部へスクロール  Shift+Home").clicked() {
                        action = Some(MenuAction::ScrollTop);
                        ui.close();
                    }
                    if ui.button("最下部へスクロール  Shift+End").clicked() {
                        action = Some(MenuAction::ScrollBottom);
                        ui.close();
                    }
                });
                ui.menu_button("Codex連携", |ui| {
                    if ui.button("hook登録・状態").clicked() {
                        action = Some(MenuAction::HookRegistration);
                        ui.close();
                    }
                    if ui.button("履歴").clicked() {
                        action = Some(MenuAction::History);
                        ui.close();
                    }
                });
                ui.menu_button("ヘルプ", |ui| {
                    if ui.button("バージョン情報").clicked() {
                        action = Some(MenuAction::About);
                        ui.close();
                    }
                });
            });
        });
        if let Some(action) = action {
            let ctx = ui.ctx().clone();
            self.apply_menu_action(&ctx, action);
        }
    }

    fn search_bar(&mut self, ui: &mut egui::Ui) {
        if !self.search_open {
            return;
        }
        let mut run = false;
        let mut close = false;
        let frame = bar_frame(ui);
        egui::Panel::top("search_bar").frame(frame).show(ui, |ui| {
            style_bar(ui);
            ui.horizontal(|ui| {
                ui.add_space(8.0);
                ui.label("検索:");
                let edit = ui.add(
                    egui::TextEdit::singleline(&mut self.search_text)
                        .desired_width(240.0)
                        .hint_text("スクロールバックを検索"),
                );
                edit.request_focus();
                if edit.lost_focus() && ui.input(|input| input.key_pressed(egui::Key::Enter)) {
                    run = true;
                }
                if ui.button("次へ").clicked() {
                    run = true;
                }
                if ui.button("閉じる").clicked() {
                    close = true;
                }
                if let Some(status) = &self.search_status {
                    ui.label(status.clone());
                }
            });
        });
        if run {
            self.run_search();
        }
        if close {
            self.search_open = false;
        }
    }

    /// N4 lease controls for the active Codex tab: explicit
    /// acquire/release, interrupt (confirmation provisional),
    /// and held Codex input decided one item at a time. Held
    /// input is never auto-sent (review 1799).
    fn codex_control_bar(&mut self, ui: &mut egui::Ui) {
        let Some(tab) = self
            .projects
            .get(self.active_project)
            .and_then(|project| project.tabs.get(project.active_tab))
        else {
            return;
        };
        if tab.kind != TabKind::Codex {
            return;
        }
        let session_id = tab.session_id.clone().unwrap_or_default();
        let running = tab.running();
        let lease_owner = tab.lease_owner.clone();
        let held = tab.held.clone();
        let command = tab.command.clone();
        let rewritten_command = tab.rewritten_command.clone();
        let tty = tab.tty;
        let state = tab.state.clone();
        let exit_code = tab.exit_code;
        let mut action: Option<CoreCommand> = None;
        let mut interrupt = false;
        // The control bar sits on the dark terminal backdrop,
        // not on a themed panel: with the light UI theme the
        // default text colour is dark and the metadata was
        // unreadable on black (2026-12-19 feedback, still NG
        // after switching weak -> label). Paint an explicit
        // themed panel behind it and force a high-contrast
        // text colour instead of relying on theme defaults.
        let panel_fill = ui.visuals().panel_fill;
        let text_color = metadata_text_color(ui.visuals().dark_mode);
        egui::Frame::new()
            .fill(panel_fill)
            .inner_margin(egui::Margin::symmetric(8, 4))
            .show(ui, |ui| {
                ui.style_mut().visuals.override_text_color = Some(text_color);
            // Original/rewritten correspondence (M6): the approval
            // target is the rewritten command (P0-09), so both are
            // shown, original first.
            if !command.is_empty() {
                ui.horizontal(|ui| {
                    ui.strong("元コマンド:");
                    ui.label(command.replace(['\r', '\n'], " ⏎ "));
                });
            }
            if !rewritten_command.is_empty() {
                ui.horizontal(|ui| {
                    egui::CollapsingHeader::new("書換後コマンド（承認対象）")
                        .id_salt(("rewritten", &session_id))
                        .show(ui, |ui| {
                            ui.label(rewritten_command.replace(['\r', '\n'], " ⏎ "));
                        });
                });
            }
            if state == "exited_unrecorded" {
                ui.horizontal(|ui| {
                    ui.colored_label(
                        warning_color(ui),
                        "終了通知が記録されていません（Core異常終了の可能性）。終了コードは不明です。",
                    );
                });
            } else if !running {
                ui.horizontal(|ui| {
                    ui.label(format!(
                        "状態: {}{}",
                        state,
                        exit_code
                            .map(|code| format!("（終了コード {code}）"))
                            .unwrap_or_default()
                    ));
                });
            }
            if tty {
                ui.horizontal(|ui| {
                    ui.colored_label(
                        warning_color(ui),
                        "TTY経路: 出力はこのタブに中継されず、操作権による入力もできません。中断は可能です。",
                    );
                });
            } else if running {
                ui.horizontal(|ui| {
                    ui.label(
                        "非TTY経路ではCodex側stdinが開始直後にEOFになる場合があります。入力が必要な場合は操作権を取得して送信してください。",
                    );
                });
            }
            ui.horizontal(|ui| {
                ui.label(if lease_owner == "human" {
                    "操作権: 人間（入力可能）"
                } else {
                    "操作権: Codex"
                });
                if running && !tty && lease_owner != "human" && ui.button("操作権を取得").clicked()
                {
                    action = Some(CoreCommand::AcquireLease {
                        session_id: session_id.clone(),
                        confirmed: false,
                    });
                }
                if lease_owner == "human" && ui.button("操作権を返却").clicked() {
                    action = Some(CoreCommand::ReleaseLease {
                        session_id: session_id.clone(),
                    });
                }
                if running && ui.button("中断").clicked() {
                    interrupt = true;
                }
                if !held.is_empty() {
                    ui.label(format!("保留中のCodex入力 {}件", held.len()));
                }
            });
            for item in &held {
                ui.horizontal(|ui| {
                    ui.label(format!(
                        "#{} 世代{} {}",
                        item.id,
                        item.epoch,
                        if item.eof {
                            "EOF".to_string()
                        } else {
                            item.preview.clone()
                        }
                    ));
                    if ui.button("送信").clicked() {
                        action = Some(CoreCommand::HeldDecide {
                            session_id: session_id.clone(),
                            held_id: item.id,
                            send: true,
                        });
                    }
                    if ui.button("破棄").clicked() {
                        action = Some(CoreCommand::HeldDecide {
                            session_id: session_id.clone(),
                            held_id: item.id,
                            send: false,
                        });
                    }
                });
            }
            });
        if interrupt {
            if self.settings.interrupt_confirm {
                self.pending_interrupt = Some(session_id);
            } else if let Some(core) = &self.core {
                let _ = core.commands.send(CoreCommand::Interrupt { session_id });
            }
        }
        if let Some(command) = action {
            if let Some(core) = &self.core {
                let _ = core.commands.send(command);
            }
        }
    }

    /// Codex hook registration UX (M6): register/unregister the
    /// project-local hook definition, show its state, and guide
    /// the trust step that only the user can grant in Codex.
    fn open_hook_window(&mut self) {
        let project = &self.projects[self.active_project];
        let root = project
            .tabs
            .get(project.active_tab)
            .and_then(|tab| tab.cwd.clone())
            .or_else(|| project.cwd.clone());
        if let Some(root) = root {
            self.hook_root = root.to_string_lossy().to_string();
        }
        if self.hook_exe.is_empty() {
            if let Ok(exe) = std::env::current_exe() {
                self.hook_exe = exe.to_string_lossy().to_string();
            }
        }
        self.hook_open = true;
        self.refresh_hook_status();
    }

    fn hook_registration_options(&self) -> RegistrationOptions {
        RegistrationOptions {
            exe_path: PathBuf::from(&self.hook_exe),
            project_id: self.projects[self.active_project].project_id.clone(),
            project_root: if self.hook_root.trim().is_empty() {
                None
            } else {
                Some(PathBuf::from(self.hook_root.trim()))
            },
            data_dir: self.data_dir.clone(),
            record_body: true,
        }
    }

    fn hooks_file_path(&self) -> PathBuf {
        PathBuf::from(self.hook_root.trim())
            .join(".codex")
            .join("hooks.json")
    }

    fn refresh_hook_status(&mut self) {
        if self.hook_root.trim().is_empty() {
            self.hook_status = Some("プロジェクトルートを入力してください。".into());
            return;
        }
        let options = self.hook_registration_options();
        let report = check(&self.hooks_file_path(), &options);
        let mut lines: Vec<String> = Vec::new();
        if report.hooks_file_invalid {
            lines.push(
                "既存のhooks.jsonがJSONとして読めません。壊さないため登録・解除は行いません。"
                    .into(),
            );
        } else if !report.hooks_file_exists {
            lines.push("未登録です（hooks.jsonがありません）。".into());
        } else if report.pre_registered && report.post_registered {
            if report.definition_current {
                lines.push("登録済みで、現在の設定と一致しています。".into());
            } else {
                lines.push(
                    "登録済みですが、現在の設定と定義が異なります。登録を更新した場合は再信頼が必要です。"
                        .into(),
                );
            }
        } else {
            lines.push("TermLinkの登録が不完全です。登録し直してください。".into());
        }
        if !report.registered_exe_path.is_empty() {
            lines.push(format!("登録済みexe: {}", report.registered_exe_path));
        }
        lines.push(format!(
            "exe存在: {} / 書換シミュレーション: {}",
            if report.exe_exists {
                "あり"
            } else {
                "なし"
            },
            if report.rewrite_simulation_ok {
                "正常"
            } else {
                "異常"
            }
        ));
        lines.push(
            "信頼状態はCodex側でのみ確認できます。CLIでこのフォルダを開き、/hooksでPreToolUse/PostToolUseがInstalled 1 / Active 1であることを確認してください。"
                .into(),
        );
        self.hook_status = Some(lines.join("\n"));
    }

    fn hook_register(&mut self) {
        let options = self.hook_registration_options();
        match register(&self.hooks_file_path(), &options) {
            Ok(_) => {
                self.hook_message = Some(
                    "登録しました。次にCodex CLIでこのフォルダを開き、/hooksでPreToolUseとPostToolUseの定義をレビューして信頼してください（両方Installed 1 / Active 1）。定義が変わるたびに再信頼が必要です。"
                        .into(),
                );
            }
            Err(error) => {
                self.hook_message = Some(format!("登録できませんでした: {error}"));
            }
        }
        self.refresh_hook_status();
    }

    fn hook_unregister(&mut self) {
        match unregister(&self.hooks_file_path()) {
            Ok(true) => {
                self.hook_message = Some(
                    "解除しました。他のhookは残しています。なお、既に開いているCodexスレッドには解除が即時反映されません。新しいスレッドから通常実行に戻ります。"
                        .into(),
                );
            }
            Ok(false) => {
                self.hook_message = Some("解除するTermLink登録はありませんでした。".into());
            }
            Err(error) => {
                self.hook_message = Some(format!("解除できませんでした: {error}"));
            }
        }
        self.refresh_hook_status();
    }

    /// Copy this exe to a stable per-user location so hook
    /// definitions keep pointing at the same path across
    /// updates; an unchanged definition keeps its trust.
    fn hook_copy_stable_exe(&mut self) {
        let Some(local) = std::env::var_os("LOCALAPPDATA") else {
            self.hook_message = Some("LOCALAPPDATAが取得できませんでした。".into());
            return;
        };
        let target = PathBuf::from(local)
            .join("TermLink")
            .join("bin")
            .join("termlink.exe");
        let current = match std::env::current_exe() {
            Ok(exe) => exe,
            Err(error) => {
                self.hook_message = Some(format!("現在のexeが取得できませんでした: {error}"));
                return;
            }
        };
        if current == target {
            self.hook_exe = target.to_string_lossy().to_string();
            self.hook_message = Some("既に安定配置のexeで起動しています。".into());
            self.refresh_hook_status();
            return;
        }
        let copied = target
            .parent()
            .map(|parent| std::fs::create_dir_all(parent))
            .transpose()
            .and_then(|_| std::fs::copy(&current, &target));
        match copied {
            Ok(_) => {
                self.hook_exe = target.to_string_lossy().to_string();
                self.hook_message = Some(
                    "安定配置へコピーしました。登録先exeが変わるため、登録更新と再信頼が必要です。次回以降の更新でも同じパスへ上書きコピーすれば、定義が変わらない限り再信頼は不要です。"
                        .into(),
                );
            }
            Err(error) => {
                self.hook_message = Some(format!(
                    "安定配置へコピーできませんでした（実行中でロックされている可能性があります）: {error}"
                ));
            }
        }
        self.refresh_hook_status();
    }

    fn hook_window(&mut self, ctx: &egui::Context) {
        let mut open = true;
        let mut do_register = false;
        let mut do_unregister = false;
        let mut do_check = false;
        let mut do_copy = false;
        let project_name = self.projects[self.active_project].name.clone();
        egui::Window::new("Codex連携: hook登録・状態")
            .open(&mut open)
            .default_width(640.0)
            .show(ctx, |ui| {
                ui.label(format!("プロジェクト: {project_name}"));
                ui.horizontal(|ui| {
                    ui.label("プロジェクトルート:");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.hook_root)
                            .desired_width(420.0)
                            .hint_text("Codexで開くフォルダ"),
                    );
                });
                ui.horizontal(|ui| {
                    ui.label("登録先exe:");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.hook_exe).desired_width(420.0),
                    );
                });
                ui.weak(format!(
                    "hooksファイル: {}",
                    self.hooks_file_path().display()
                ));
                ui.horizontal(|ui| {
                    if ui.button("登録 / 更新").clicked() {
                        do_register = true;
                    }
                    if ui.button("解除").clicked() {
                        do_unregister = true;
                    }
                    if ui.button("状態確認").clicked() {
                        do_check = true;
                    }
                    if ui.button("安定配置へコピーして使う").clicked() {
                        do_copy = true;
                    }
                });
                if let Some(status) = &self.hook_status {
                    ui.separator();
                    ui.label(status.clone());
                }
                if let Some(message) = &self.hook_message {
                    ui.separator();
                    ui.label(message.clone());
                }
                ui.separator();
                ui.weak(
                    "既存の他のhookは壊さずにマージします。exeの場所・プロジェクト・データ保存先が変わると定義が変わり、再信頼が必要です。同じパスへの上書き更新では、定義が変わらない限り再信頼は不要です。",
                );
            });
        self.hook_open = open;
        if do_register {
            self.hook_register();
        }
        if do_unregister {
            self.hook_unregister();
        }
        if do_check {
            self.refresh_hook_status();
        }
        if do_copy {
            self.hook_copy_stable_exe();
        }
    }

    /// Bottom status bar (mockup): Core state, tab counts,
    /// transient notice, history/settings buttons. Shown as a
    /// bottom panel before the terminal area is laid out, so it
    /// is always fully inside the window and the terminal takes
    /// exactly the remaining space on resize. The previous
    /// hand-reserved 24pt was smaller than separator + button
    /// height, which clipped the bar at the initial size
    /// (2026-12-19 real-device feedback).
    fn status_bar(&mut self, ui: &mut egui::Ui) {
        if let Some(until) = self.notice_until {
            if Instant::now() >= until {
                self.notice = None;
                self.notice_until = None;
            }
        }
        egui::Panel::bottom("status_bar").show(ui, |ui| {
            ui.horizontal(|ui| {
                let color = if self.core_connected {
                    accent_color(ui.visuals().dark_mode)
                } else {
                    muted_dot_color(ui.visuals().dark_mode)
                };
                ui.colored_label(color, "●");
                ui.label(self.core_status.clone());
                let human = self
                    .projects
                    .iter()
                    .flat_map(|project| project.tabs.iter())
                    .filter(|tab| tab.kind == TabKind::Human)
                    .count();
                let codex_running = self
                    .projects
                    .iter()
                    .flat_map(|project| project.tabs.iter())
                    .filter(|tab| tab.kind == TabKind::Codex && tab.running())
                    .count();
                ui.label(format!("人間 {human} / Codex実行中 {codex_running}"));
                if let Some(notice) = &self.notice {
                    ui.label(notice.clone());
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.button("設定").clicked() {
                        self.open_settings();
                    }
                    if ui.button("履歴").clicked() {
                        self.open_history();
                    }
                });
            });
        });
    }

    fn dialogs(&mut self, ctx: &egui::Context) {
        if let Some(view) = &self.env_diff {
            if show_env_diff_dialog(ctx, view).0 {
                self.env_diff = None;
            }
        }
        if self.startup_script.is_some() {
            self.startup_script_window(ctx);
        }
        if self.history_open {
            self.history_window(ctx);
        }
        if self.hook_open {
            self.hook_window(ctx);
        }

        if let Some((_project_id, _key, kind, title)) = self.pending_close.clone() {
            match show_close_confirm_dialog(ctx, kind, &title).0 {
                Some(true) => self.confirm_pending_close(),
                Some(false) => self.pending_close = None,
                None => {}
            }
        }
        if let Some(session_id) = self.pending_interrupt.clone() {
            let mut decision: Option<bool> = None;
            egui::Window::new("実行の中断確認")
                .resizable(false)
                .collapsible(false)
                .show(ctx, |ui| {
                    ui.label("実行中のコマンドを中断します。子プロセスも終了します。");
                    ui.horizontal(|ui| {
                        if ui.button("中断する").clicked() {
                            decision = Some(true);
                        }
                        if ui.button("キャンセル").clicked() {
                            decision = Some(false);
                        }
                    });
                });
            match decision {
                Some(true) => {
                    self.pending_interrupt = None;
                    if let Some(core) = &self.core {
                        let _ = core.commands.send(CoreCommand::Interrupt { session_id });
                    }
                }
                Some(false) => self.pending_interrupt = None,
                None => {}
            }
        }
        if let Some(session_id) = self.pending_lease_confirm.clone() {
            let mut decision: Option<bool> = None;
            egui::Window::new("操作権取得の確認")
                .resizable(false)
                .collapsible(false)
                .show(ctx, |ui| {
                    ui.label(
                        "対話シェル/REPL型のセッションです。入力した行が新しいコマンドとして実行されます。",
                    );
                    ui.horizontal(|ui| {
                        if ui.button("理解して取得").clicked() {
                            decision = Some(true);
                        }
                        if ui.button("キャンセル").clicked() {
                            decision = Some(false);
                        }
                    });
                });
            match decision {
                Some(true) => {
                    self.pending_lease_confirm = None;
                    if let Some(core) = &self.core {
                        let _ = core.commands.send(CoreCommand::AcquireLease {
                            session_id,
                            confirmed: true,
                        });
                    }
                }
                Some(false) => self.pending_lease_confirm = None,
                None => {}
            }
        }
        if self.show_about {
            let mut open = true;
            egui::Window::new("バージョン情報")
                .open(&mut open)
                .resizable(false)
                .show(ctx, |ui| {
                    ui.label(format!("TermLink {}", env!("CARGO_PKG_VERSION")));
                    ui.label("Windows向け軽量ターミナル（開発中）");
                });
            self.show_about = open;
        }
        if let Some((text, lines)) = self.pending_paste.clone() {
            let mut decision: Option<bool> = None;
            egui::Window::new("複数行の貼り付け確認")
                .resizable(false)
                .collapsible(false)
                .show(ctx, |ui| {
                    ui.label(format!(
                        "{lines}行のテキストを貼り付けます。改行ごとにコマンドが実行されます。"
                    ));
                    let preview: String = text.chars().take(400).collect();
                    ui.add(
                        egui::TextEdit::multiline(&mut preview.as_str())
                            .desired_rows(6)
                            .desired_width(420.0),
                    );
                    ui.horizontal(|ui| {
                        if ui.button("貼り付ける").clicked() {
                            decision = Some(true);
                        }
                        if ui.button("キャンセル").clicked() {
                            decision = Some(false);
                        }
                    });
                });
            match decision {
                Some(true) => {
                    self.pending_paste = None;
                    if let Some(session) = self.active_tab_mut() {
                        session.scroll_bottom();
                        session.write_str(&confirmed_paste_bytes(&text));
                    }
                }
                Some(false) => self.pending_paste = None,
                None => {}
            }
        }
    }

    fn open_settings(&mut self) {
        self.settings_open = true;
        // Refresh the recording filter view from disk/Core.
        if let Some(dir) = &self.data_dir {
            let filter = DataStore::new(dir.clone(), "gui").load_recording_filter();
            self.history_filter_projects = filter.excluded_projects.join(", ");
            self.history_filter_substrings = filter.excluded_substrings.join(", ");
            self.history_filter = filter;
        }
    }

    /// Settings screen (M7). Every numeric default is provisional
    /// and labelled as such; changes save immediately and apply
    /// where the running process can (font, theme, right click,
    /// interrupt confirmation). Core-side values (lease TTL,
    /// aggregation, retention, residency) are re-read by Core
    /// from the settings file.
    fn settings_window(&mut self, ctx: &egui::Context) {
        if !self.settings_open {
            return;
        }
        let before = self.settings.clone();
        let mut open = true;
        let mut save_filter = false;
        let mut apply_retention = false;
        let mut open_log_dir = false;
        let mut reset_defaults = false;
        let data_dir_text = self
            .data_dir
            .as_ref()
            .map(|dir| dir.to_string_lossy().to_string())
            .unwrap_or_else(|| "（未設定）".into());
        let chunk_bytes = self
            .data_dir
            .as_ref()
            .map(|dir| {
                DataStore::new(dir.clone(), "gui")
                    .chunk_total_bytes()
                    .unwrap_or(0)
            })
            .unwrap_or(0);
        egui::Window::new("設定")
            .open(&mut open)
            .default_width(560.0)
            .default_height(620.0)
            .show(ctx, |ui| {
                egui::ScrollArea::vertical().show(ui, |ui| {
                    ui.weak(
                        "数値の既定値は推奨案の仮置きで、未確定です。「このウィンドウのみ」の項目は保存されず、新しいウィンドウは既定値で開きます。「全体設定」は保存され、すべてのウィンドウとCoreに効きます。",
                    );
                    ui.separator();
                    ui.heading("表示（このウィンドウのみ）");
                    let mut font = self.settings.font_size();
                    if ui
                        .add(
                            egui::Slider::new(&mut font, 8.0..=32.0)
                                .text("フォントサイズ")
                                .step_by(0.5),
                        )
                        .changed()
                    {
                        self.settings.font_size_tenths = (font * 10.0).round() as i64;
                    }
                    ui.horizontal(|ui| {
                        ui.label("テーマ:");
                        if ui
                            .selectable_label(self.settings.theme == "dark", "ダーク")
                            .clicked()
                        {
                            self.settings.theme = "dark".into();
                        }
                        if ui
                            .selectable_label(self.settings.theme == "light", "ライト")
                            .clicked()
                        {
                            self.settings.theme = "light".into();
                        }
                    });
                    ui.checkbox(
                        &mut self.settings.right_click_paste,
                        "右クリックで貼り付け（選択中はコピー）",
                    );
                    ui.separator();
                    ui.heading("記録・ログ（全体設定）");
                    ui.checkbox(
                        &mut self.history_filter.paused,
                        "記録を停止する（履歴・観測を記録しない）",
                    );
                    ui.horizontal(|ui| {
                        ui.label("除外プロジェクトID（カンマ区切り）:");
                        ui.add(
                            egui::TextEdit::singleline(&mut self.history_filter_projects)
                                .desired_width(240.0),
                        );
                    });
                    ui.horizontal(|ui| {
                        ui.label("除外文字列（カンマ区切り）:");
                        ui.add(
                            egui::TextEdit::singleline(&mut self.history_filter_substrings)
                                .desired_width(240.0),
                        );
                    });
                    if ui.button("記録除外を保存").clicked() {
                        save_filter = true;
                    }
                    ui.weak(
                        "秘密値の自動マスキングは行いません。記録除外・停止と保存上限・保持期間で守ります。",
                    );
                    ui.horizontal(|ui| {
                        ui.label("履歴保持件数（仮置き 20,000）:");
                        ui.add(egui::DragValue::new(&mut self.settings.history_limit).range(0..=1_000_000));
                    });
                    ui.checkbox(
                        &mut self.settings.output_body_enabled,
                        "出力本文を保存する（既定オフ。本文は一時表示データとして清掃されます）",
                    );
                    let mut per_run_mib =
                        self.settings.output_body_per_run_bytes as f64 / (1024.0 * 1024.0);
                    if ui
                        .add(
                            egui::DragValue::new(&mut per_run_mib)
                                .range(0.0..=1024.0)
                                .speed(0.1)
                                .prefix("1実行の本文上限 MiB（仮置き 1）: "),
                        )
                        .changed()
                    {
                        self.settings.output_body_per_run_bytes =
                            (per_run_mib * 1024.0 * 1024.0).round() as i64;
                    }
                    let mut total_mib =
                        self.settings.output_body_total_bytes as f64 / (1024.0 * 1024.0);
                    if ui
                        .add(
                            egui::DragValue::new(&mut total_mib)
                                .range(0.0..=65536.0)
                                .speed(1.0)
                                .prefix("本文全体の上限 MiB（仮置き 256）: "),
                        )
                        .changed()
                    {
                        self.settings.output_body_total_bytes =
                            (total_mib * 1024.0 * 1024.0).round() as i64;
                    }
                    ui.horizontal(|ui| {
                        ui.label("保持期間 日（仮置き 30）:");
                        ui.add(egui::DragValue::new(&mut self.settings.retention_days).range(0..=3650));
                    });
                    ui.label(format!("ログ場所: {data_dir_text}"));
                    ui.label(format!(
                        "チャンク使用量: {:.1} MiB",
                        chunk_bytes as f64 / (1024.0 * 1024.0)
                    ));
                    ui.horizontal(|ui| {
                        if ui.button("今すぐ清掃").clicked() {
                            apply_retention = true;
                        }
                        if ui.button("ログフォルダを開く").clicked() {
                            open_log_dir = true;
                        }
                    });
                    ui.separator();
                    ui.heading("Core・タブ（全体設定）");
                    ui.checkbox(
                        &mut self.settings.core_resident,
                        "Coreを常時常駐させる（既定オフ: 必要時起動、無セッションで終了）",
                    );
                    ui.checkbox(
                        &mut self.settings.keep_finished_codex_tabs,
                        "終了したCodexタブを表示し続ける",
                    );
                    ui.horizontal(|ui| {
                        ui.label("短命判定 ms（仮置き 5,000）:");
                        ui.add(egui::DragValue::new(&mut self.settings.short_lived_ms).range(0..=3_600_000));
                    });
                    ui.horizontal(|ui| {
                        ui.label("終了済みタブ表示上限（仮置き 20）:");
                        ui.add(egui::DragValue::new(&mut self.settings.max_finished_tabs).range(0..=1000));
                    });
                    ui.horizontal(|ui| {
                        ui.label("タブ内セッション上限（仮置き 50）:");
                        ui.add(egui::DragValue::new(&mut self.settings.max_sessions_per_tab).range(1..=10_000));
                    });
                    ui.separator();
                    ui.heading("操作権（全体設定）・中断確認（このウィンドウのみ）");
                    ui.horizontal(|ui| {
                        ui.label("操作権リースTTL 秒（仮置き 120）:");
                        ui.add(egui::DragValue::new(&mut self.settings.lease_ttl_secs).range(5..=86_400));
                    });
                    ui.checkbox(
                        &mut self.settings.interrupt_confirm,
                        "中断前に確認ダイアログを出す（仮置き）",
                    );
                    ui.separator();
                    ui.heading("配置（全体設定）");
                    ui.horizontal(|ui| {
                        ui.label("exe配置先（仮置き）:");
                        ui.add(
                            egui::TextEdit::singleline(&mut self.settings.exe_install_dir)
                                .desired_width(320.0),
                        );
                    });
                    ui.weak("配置先の変更は表示と今後の配布（M8）用で、現在のexeは移動しません。");
                    ui.separator();
                    if ui.button("既定値に戻す（選択状態は保持）").clicked() {
                        reset_defaults = true;
                    }
                    if let Some(message) = &self.settings_message {
                        ui.label(message.clone());
                    }
                });
            });
        self.settings_open = open;
        if reset_defaults {
            let selection = (
                self.settings.active_project_id.clone(),
                self.settings.active_tab_id.clone(),
                self.settings.hidden_tab_ids.clone(),
            );
            self.settings = AppSettings::default();
            self.settings.active_project_id = selection.0;
            self.settings.active_tab_id = selection.1;
            self.settings.hidden_tab_ids = selection.2;
        }
        if self.settings != before {
            self.apply_theme();
            self.persist_settings();
            if self.core_connected {
                if let Some(core) = &self.core {
                    let _ = core.commands.send(CoreCommand::RefreshList);
                }
            }
        }
        if save_filter {
            self.history_save_filter();
            self.settings_message = Some("記録除外を保存しました".into());
        }
        if apply_retention {
            if self.core_connected {
                if let Some(core) = &self.core {
                    let _ = core.commands.send(CoreCommand::ApplyRetention);
                }
                self.settings_message = Some("清掃を実行中です".into());
            } else if let Some(dir) = &self.data_dir {
                let store = DataStore::new(dir.clone(), "gui");
                match store.apply_log_retention(&self.settings, std::time::SystemTime::now()) {
                    Ok(report) => {
                        self.settings_message = Some(format!(
                            "清掃完了: チャンク {} 件、観測 {} 件、履歴 {} 件を削除しました",
                            report.chunks_removed,
                            report.observations_removed,
                            report.history_pruned
                        ));
                    }
                    Err(error) => {
                        self.settings_message = Some(format!("清掃に失敗しました: {error}"));
                    }
                }
            }
        }
        if open_log_dir {
            if let Some(dir) = &self.data_dir {
                let _ = std::process::Command::new("explorer.exe").arg(dir).spawn();
            }
        }
    }

    /// History list (M4): unified manual/Codex entries with
    /// search, source filter, pin, delete, explicit re-run to a
    /// chosen human tab, and recording-exclusion controls.
    fn history_window(&mut self, ctx: &egui::Context) {
        let mut open = true;
        let mut refresh = false;
        let mut tab_filter_changed = false;
        let mut save_filter = false;
        let mut rerun: Option<HistoryRecord> = None;
        let mut delete: Option<String> = None;
        let mut pin: Option<(String, bool)> = None;
        let targets = self.history_targets();
        // Records carry the project id (identity); show the
        // current display name for it.
        let project_names: HashMap<String, String> = self
            .projects
            .iter()
            .map(|project| (project.project_id.clone(), project.name.clone()))
            .collect();
        egui::Window::new("履歴")
            .open(&mut open)
            .default_width(720.0)
            .default_height(520.0)
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.label("検索:");
                    let edit = ui.add(
                        egui::TextEdit::singleline(&mut self.history_query)
                            .desired_width(220.0)
                            .hint_text("コマンド・プロジェクト・cwd"),
                    );
                    if edit.changed() {
                        refresh = true;
                    }
                    for (value, label) in [("", "すべて"), ("manual", "人間"), ("codex", "Codex")]
                    {
                        if ui
                            .selectable_label(self.history_source == value, label)
                            .clicked()
                        {
                            self.history_source = value.to_string();
                            refresh = true;
                        }
                    }
                    if ui.button("更新").clicked() {
                        refresh = true;
                    }
                    ui.label(format!("{}件", self.history_records.len()));
                    if self.history_corrupt > 0 {
                        ui.colored_label(
                            warning_color(ui),
                            format!("破損行 {}", self.history_corrupt),
                        );
                    }
                });
                ui.horizontal(|ui| {
                    ui.label("再実行先:");
                    let current = targets
                        .iter()
                        .find(|(key, _)| *key == self.history_target)
                        .map(|(_, label)| label.clone())
                        .unwrap_or_else(|| "（アクティブな人間用タブ）".into());
                    egui::ComboBox::from_id_salt("history_target")
                        .selected_text(current)
                        .show_ui(ui, |ui| {
                            for (key, label) in &targets {
                                if ui
                                    .selectable_label(&self.history_target == key, label)
                                    .clicked()
                                {
                                    self.history_target = key.clone();
                                }
                            }
                        });
                    if targets.is_empty() {
                        ui.label("人間用タブがありません");
                    }
                });
                ui.horizontal(|ui| {
                    if ui
                        .checkbox(&mut self.history_tab_only, "このタブのみ")
                        .changed()
                    {
                        tab_filter_changed = true;
                    }
                    if self.history_tab_only {
                        ui.label(format!("対象: {}", self.history_tab_label));
                    }
                });
                ui.separator();
                egui::ScrollArea::vertical()
                    .max_height(320.0)
                    .show(ui, |ui| {
                        for record in self.history_records.clone() {
                            ui.horizontal(|ui| {
                                let dark_mode = ui.visuals().dark_mode;
                                let (badge, color) = if record.source == "codex" {
                                    ("Codex", accent_color(dark_mode))
                                } else {
                                    ("人間", human_badge_color(dark_mode))
                                };
                                ui.colored_label(color, badge);
                                if record.pinned {
                                    ui.label("★");
                                }
                                let command: String = record
                                    .command
                                    .replace(['\r', '\n'], " ⏎ ")
                                    .chars()
                                    .take(110)
                                    .collect();
                                ui.label(command);
                            });
                            if !record.rewritten_command.is_empty() {
                                egui::CollapsingHeader::new("書換後コマンド（承認対象）")
                                    .id_salt(("history-rewritten", &record.id))
                                    .show(ui, |ui| {
                                        ui.label(
                                            record.rewritten_command.replace(['\r', '\n'], " ⏎ "),
                                        );
                                    });
                            }
                            ui.horizontal(|ui| {
                                ui.weak(format!(
                                    "{} / {} / {} / 終了コード {}",
                                    Self::history_age_label(
                                        record.ts_ms,
                                        std::time::SystemTime::now()
                                            .duration_since(std::time::UNIX_EPOCH)
                                            .map(|d| d.as_millis() as i64)
                                            .unwrap_or(record.ts_ms),
                                    ),
                                    project_names
                                        .get(&record.project_id)
                                        .cloned()
                                        .unwrap_or_else(|| record.project_id.clone()),
                                    record.cwd_before,
                                    record
                                        .exit_code
                                        .map(|code| code.to_string())
                                        .unwrap_or_else(|| "-".into())
                                ));
                                if ui.small_button("再実行").clicked() {
                                    rerun = Some(record.clone());
                                }
                                if ui
                                    .small_button(if record.pinned {
                                        "ピン解除"
                                    } else {
                                        "ピン留め"
                                    })
                                    .clicked()
                                {
                                    pin = Some((record.id.clone(), !record.pinned));
                                }
                                if ui.small_button("削除").clicked() {
                                    delete = Some(record.id.clone());
                                }
                            });
                            ui.separator();
                        }
                        if self.history_records.is_empty() {
                            if self.history_tab_only {
                                ui.label("このタブの履歴がありません。");
                            } else {
                                ui.label("履歴がありません。コマンドを実行すると記録されます。");
                            }
                        }
                    });
                ui.separator();
                ui.label("記録除外（秘密値を含むコマンドを履歴に残さないため）");
                ui.horizontal(|ui| {
                    ui.checkbox(&mut self.history_filter.paused, "記録を一時停止");
                });
                ui.horizontal(|ui| {
                    ui.label("除外プロジェクトID（カンマ区切り）:");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.history_filter_projects)
                            .desired_width(240.0),
                    );
                });
                ui.horizontal(|ui| {
                    ui.label("除外文字列（カンマ区切り）:");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.history_filter_substrings)
                            .desired_width(240.0),
                    );
                    if ui.button("除外設定を保存").clicked() {
                        save_filter = true;
                    }
                });
            });
        self.history_open = open;
        if tab_filter_changed {
            if self.history_tab_only {
                self.capture_history_tab_filter();
            } else {
                self.history_tab_label.clear();
                self.history_tab_project_id.clear();
                self.history_tab_title.clear();
                self.history_tab_ids.clear();
            }
            refresh = true;
        }
        if refresh {
            self.refresh_history();
        }
        if save_filter {
            self.history_save_filter();
        }
        if let Some((record_id, pinned)) = pin {
            self.history_pin(&record_id, pinned);
        }
        if let Some(record_id) = delete {
            self.history_delete(&record_id);
        }
        if let Some(record) = rerun {
            self.history_rerun(&record);
        }
    }

    /// Mouse interaction on the terminal area: drag selection,
    /// double/triple click, right-click copy/paste, wheel scroll.
    fn terminal_mouse(
        &mut self,
        ctx: &egui::Context,
        response: &egui::Response,
        rect: egui::Rect,
        cell_w: f32,
        cell_h: f32,
    ) {
        if self.selftest.is_some() {
            return;
        }
        // Clicks on the terminal behind a dialog must not
        // select or right-click-paste into it. The search bar
        // is a panel, not a modal, so selection stays usable.
        if self.ui_input_block().blocks_terminal_mouse() {
            return;
        }
        let (size, offset) = match self
            .projects
            .get(self.active_project)
            .and_then(|project| project.tabs.get(project.active_tab))
        {
            Some(tab) => (tab.size(), tab.display_offset()),
            None => return,
        };
        let pointer = response.interact_pointer_pos();
        if response.triple_clicked() {
            if let Some(pos) = pointer {
                let (point, side) = widget::cell_at_height(pos, rect, cell_w, cell_h, size, offset);
                if let Some(session) = self.active_tab_mut() {
                    session.start_selection(point, side, SelectionType::Lines);
                }
            }
        } else if response.double_clicked() {
            if let Some(pos) = pointer {
                let (point, side) = widget::cell_at_height(pos, rect, cell_w, cell_h, size, offset);
                if let Some(session) = self.active_tab_mut() {
                    session.start_selection(point, side, SelectionType::Semantic);
                }
            }
        } else if response.drag_started_by(egui::PointerButton::Primary) {
            if let Some(pos) = pointer {
                let press_origin = ctx.input(|input| input.pointer.press_origin());
                let ((start, start_side), (end, end_side)) =
                    drag_selection_points(press_origin, pos, rect, cell_w, cell_h, size, offset);
                if let Some(session) = self.active_tab_mut() {
                    session.start_selection(start, start_side, SelectionType::Simple);
                    session.update_selection(end, end_side);
                }
            }
        } else if response.dragged_by(egui::PointerButton::Primary) {
            if let Some(pos) = pointer {
                let (point, side) = widget::cell_at_height(pos, rect, cell_w, cell_h, size, offset);
                if let Some(session) = self.active_tab_mut() {
                    session.update_selection(point, side);
                }
            }
        } else if response.drag_stopped_by(egui::PointerButton::Primary) {
            if let Some(session) = self.active_tab_mut() {
                if !session.has_selection() {
                    session.clear_selection();
                }
            }
        } else if response.clicked_by(egui::PointerButton::Primary) {
            if let Some(session) = self.active_tab_mut() {
                session.clear_selection();
            }
        }
        if response.clicked_by(egui::PointerButton::Secondary) && self.settings.right_click_paste {
            let has_selection = self
                .active_tab_mut()
                .map(|session| session.has_selection())
                .unwrap_or(false);
            if has_selection {
                if self.copy_selection(ctx) {
                    if let Some(session) = self.active_tab_mut() {
                        session.clear_selection();
                    }
                }
            } else {
                self.paste_from_clipboard();
            }
        }
        if response.hovered() {
            let delta = ctx.input(|input| input.smooth_scroll_delta.y);
            if delta != 0.0 {
                self.wheel_remainder += delta;
                let lines = (self.wheel_remainder / cell_h).trunc();
                if lines != 0.0 {
                    self.wheel_remainder -= lines * cell_h;
                    if let Some(session) = self.active_tab_mut() {
                        session.scroll_lines(lines as i32);
                    }
                }
            }
        }
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        if self.first_frame_ms.is_none() {
            self.first_frame_ms = Some(self.started.elapsed().as_secs_f64() * 1000.0);
        }
        self.poll_core_events();
        let mut restore_reports: Vec<(String, TabRestoreState)> = Vec::new();
        for project in &mut self.projects {
            for tab in &mut project.tabs {
                tab.pump();
                if let Some(state) = tab.poll_local_shell_state() {
                    if !tab.tab_id.is_empty() {
                        restore_reports.push((tab.tab_id.clone(), state));
                    }
                }
            }
        }
        if let Some(dir) = &self.data_dir {
            for (tab_id, state) in &restore_reports {
                let _ = save_tab_restore(dir, tab_id, state);
            }
        }
        release_terminal_keyboard_focus(&ctx, self.ui_input_block());
        self.handle_input(&ctx);
        if self.selftest.is_some() {
            ctx.request_repaint();
            self.step_selftest();
        }

        self.menu_bar(ui);
        self.status_bar(ui);
        self.search_bar(ui);

        // Project selector + shared human/Codex tab bar, after
        // the completion mockup (attachment 24). The menu bar
        // (M3) stays above it.
        let mut close_tab: Option<usize> = None;
        let mut rename_tab: Option<usize> = None;
        let mut rename_project = false;
        let mut restart_tab: Option<usize> = None;
        let mut env_diff_tab: Option<usize> = None;
        let mut startup_script_tab: Option<usize> = None;
        let mut add_tab = false;
        let mut handover = false;
        // The tab bar was drawn directly on the dark root
        // background with theme text: readable in dark, sunk
        // in light. Paint it as an explicit bar panel instead.
        let frame = bar_frame(ui);
        egui::Panel::top("tab_bar").frame(frame).show(ui, |ui| {
            style_bar(ui);
            ui.horizontal(|ui| {
                ui.add_space(8.0);
                let dark_mode = ui.visuals().dark_mode;
                let current_project = &self.projects[self.active_project];
                let current = project_selector_label(
                    &current_project.name,
                    project_status_dot(current_project.tabs.iter().map(|tab| tab.status_dot())),
                    dark_mode,
                );
                let selector = egui::ComboBox::from_id_salt("project_selector")
                    .selected_text(current)
                    .show_ui(ui, |ui| {
                        for index in 0..self.projects.len() {
                            let project = &self.projects[index];
                            let label = project_selector_label(
                                &project.name,
                                project_status_dot(project.tabs.iter().map(|tab| tab.status_dot())),
                                dark_mode,
                            );
                            if ui
                                .selectable_label(self.active_project == index, label)
                                .clicked()
                            {
                                self.active_project = index;
                            }
                        }
                        ui.separator();
                        if ui.button("プロジェクト名を変更").clicked() {
                            rename_project = true;
                            ui.close();
                        }
                        if ui.button("+ Project").clicked() {
                            self.add_project();
                        }
                    });
                // Same gesture as tab rename: right-click the
                // project selector to rename the active project.
                // Not a plain `context_menu`: its default popup
                // id collides with the ComboBox list popup id
                // and breaks left-click opening (see
                // `project_selector_context_menu_id`).
                project_selector_context_menu(&selector.response, |ui| {
                    if ui.button("プロジェクト名を変更").clicked() {
                        rename_project = true;
                        ui.close();
                    }
                });
                ui.separator();
                let project = &mut self.projects[self.active_project];
                for index in 0..project.tabs.len() {
                    let tab = &project.tabs[index];
                    let exited = !tab.running();
                    let title = if tab.state == "exited_unrecorded" {
                        format!("{} (終了・記録なし)", tab.display_title())
                    } else if exited {
                        format!("{} (終了)", tab.display_title())
                    } else {
                        tab.display_title()
                    };
                    // Status dot before the title for every
                    // tab kind (2026-12-26 request): blue
                    // running, green waiting for the user, red
                    // error, invisible placeholder when ended
                    // normally so titles stay aligned and the
                    // dot is never the part that truncates.
                    ui.colored_label(
                        tab_status_dot_color(tab.status_dot(), ui.visuals().dark_mode),
                        "●",
                    );
                    let response = ui.selectable_label(project.active_tab == index, title);
                    if response.clicked() {
                        project.active_tab = index;
                    }
                    if response.double_clicked() {
                        rename_tab = Some(index);
                    }
                    let can_restart = Self::tab_can_restart(tab.kind, tab.running());
                    let is_human = tab.kind == TabKind::Human;
                    response.context_menu(|ui| {
                        if ui.button("名前を変更").clicked() {
                            rename_tab = Some(index);
                            ui.close();
                        }
                        if is_human && ui.button("環境変数の差分").clicked() {
                            env_diff_tab = Some(index);
                            ui.close();
                        }
                        if is_human && ui.button("起動スクリプト…").clicked() {
                            startup_script_tab = Some(index);
                            ui.close();
                        }
                        if can_restart && ui.button("このタブで再開").clicked() {
                            restart_tab = Some(index);
                            ui.close();
                        }
                        if ui.button("タブを閉じる").clicked() {
                            close_tab = Some(index);
                            ui.close();
                        }
                    });
                    if ui.small_button("×").clicked() {
                        close_tab = Some(index);
                    }
                }
                if ui.button("+").clicked() {
                    add_tab = true;
                }
                let active_is_codex = self.projects[self.active_project]
                    .tabs
                    .get(self.projects[self.active_project].active_tab)
                    .map(|tab| tab.kind == TabKind::Codex)
                    .unwrap_or(false);
                if active_is_codex && ui.button("人間用タブで引き継ぐ").clicked() {
                    handover = true;
                }
                let active_can_restart = self.projects[self.active_project]
                    .tabs
                    .get(self.projects[self.active_project].active_tab)
                    .map(|tab| Self::tab_can_restart(tab.kind, tab.running()))
                    .unwrap_or(false);
                if active_can_restart && ui.button("このタブで再開").clicked() {
                    restart_tab = Some(self.projects[self.active_project].active_tab);
                }
                if let Some(error) = &self.spawn_error {
                    ui.colored_label(
                        error_color(ui.visuals().dark_mode),
                        format!("spawn error: {error}"),
                    );
                }
            });
        });
        if add_tab {
            self.add_tab();
        }
        if handover {
            self.handover_active_codex_tab();
        }
        if let Some(index) = close_tab {
            let project_index = self.active_project;
            self.request_close_tab(project_index, index);
        }
        if let Some(index) = rename_tab {
            let project_index = self.active_project;
            self.begin_rename_tab(project_index, index);
        }
        if rename_project {
            let project_index = self.active_project;
            self.begin_rename_project(project_index);
        }
        if let Some(index) = restart_tab {
            let project_index = self.active_project;
            self.restart_tab_at(project_index, index);
        }
        if let Some(index) = env_diff_tab {
            let project_index = self.active_project;
            self.open_env_diff(project_index, index);
        }
        if let Some(index) = startup_script_tab {
            let project_index = self.active_project;
            self.open_startup_script(project_index, index);
        }
        ui.separator();
        self.codex_control_bar(ui);

        // The status bar is a bottom panel shown above, so the
        // terminal area is exactly the remaining space and
        // follows window resizes in both axes.
        let avail = ui.available_size();
        let font_size = self.settings.font_size();
        let mut cell_w = widget::cell_width_size(ui, font_size);
        let mut cell_h = widget::cell_height_for(font_size);
        let mut font_size = font_size;
        let size = widget::cells_for_size_height(avail, cell_w, cell_h);
        if self.selftest.is_none() {
            // Remember the fitted size so tabs created or
            // restarted from this window start at it instead of
            // the 80x24 default.
            self.last_terminal_size = size;
            // Multi-GUI size authority: only the focused window
            // resizes its active tab (and thereby the Core
            // ConPTY/VT grid). Unfocused windows adopt the
            // broadcast size and render that grid scaled to fit,
            // instead of every window resizing every tab to its
            // own size and desynchronising cursor/wrap positions
            // from the program's grid. A tab that just became
            // active in this window is fitted immediately, so
            // switching to it never leaves a grid smaller than
            // the window (unused space below the prompt, output
            // scrolled off the top that would have fitted).
            let focused = ctx.input(|input| input.viewport().focused).unwrap_or(true);
            let active_tab_key = self
                .projects
                .get(self.active_project)
                .and_then(|project| {
                    project
                        .tabs
                        .get(project.active_tab)
                        .map(|tab| format!("{}\u{1}{}", project.project_id, Self::tab_key(tab)))
                })
                .unwrap_or_default();
            let active_tab_changed = active_tab_key != self.last_active_tab_key;
            self.last_active_tab_key = active_tab_key;
            if should_resize_active_tab(focused, active_tab_changed) {
                let project_index = self.active_project;
                let tab_index = self.projects[project_index].active_tab;
                if let Some(tab) = self.projects[project_index].tabs.get_mut(tab_index) {
                    if tab.size() != size {
                        tab.resize(size);
                    }
                }
            }
            // Scale cell metrics down when the authoritative grid
            // is larger than this window, so the whole grid (and
            // its cursor) stays visible and correctly placed.
            if let Some(tab) = self.projects[self.active_project]
                .tabs
                .get(self.projects[self.active_project].active_tab)
            {
                let grid = tab.size();
                let scale_x = avail.x / (grid.columns.max(1) as f32 * cell_w);
                let scale_y = avail.y / (grid.rows.max(1) as f32 * cell_h);
                let scale = scale_x.min(scale_y).min(1.0);
                if scale < 1.0 {
                    cell_w *= scale;
                    cell_h *= scale;
                    font_size *= scale;
                }
            }
        }
        let (rect, response) = ui.allocate_exact_size(avail, egui::Sense::click_and_drag());
        if response.clicked() {
            ui.ctx()
                .memory_mut(|memory| memory.request_focus(response.id));
        }
        self.terminal_mouse(&ctx, &response, rect, cell_w, cell_h);
        let project = &self.projects[self.active_project];
        if let Some(tab) = project.tabs.get(project.active_tab) {
            tab.draw_sized(ui, rect, &self.ime_preedit, cell_w, font_size);
        } else {
            // Explicit terminal backdrop: the white hint must
            // not depend on the root background staying dark.
            ui.painter_at(rect)
                .rect_filled(rect, 0.0, egui::Color32::from_rgb(0x1a, 0x1b, 0x26));
            ui.painter_at(rect).text(
                rect.min,
                egui::Align2::LEFT_TOP,
                "タブがありません。+ で新しいタブを開きます。",
                widget::terminal_font_size(font_size),
                egui::Color32::WHITE,
            );
        }

        self.dialogs(&ctx);
        self.settings_window(&ctx);
        self.rename_tab_window(&ctx);
        self.rename_project_window(&ctx);
        // Tab focus navigation during the frame can land on a
        // button after the release at the top; clear it again
        // so the next frame starts with the terminal owning
        // the keyboard. A surface opened this frame (settings
        // via its button) now blocks, so its focus is kept.
        release_terminal_keyboard_focus(&ctx, self.ui_input_block());
        self.persist_selection_if_changed();
    }
}

// ---------------------------------------------------------------------------
// Selftest: automated verification (TUI display, resize, keys,
// large output). Drives pwsh through the PTY and checks the grid.
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    WaitPrompt,
    Japanese,
    VtColor,
    TuiAltScreen,
    TuiKeyInput,
    Resize,
    Flood,
    SecondTab,
    HistoryRerun,
    Done,
}

struct SelfTest {
    out_path: PathBuf,
    phase: Phase,
    phase_started: Instant,
    results: Vec<(String, String)>,
    alt_screen_observed: bool,
    flood_started: Option<Instant>,
    key_sent: bool,
}

impl SelfTest {
    fn new(out_path: PathBuf) -> SelfTest {
        SelfTest {
            out_path,
            phase: Phase::WaitPrompt,
            phase_started: Instant::now(),
            results: Vec::new(),
            alt_screen_observed: false,
            flood_started: None,
            key_sent: false,
        }
    }

    fn record(&mut self, key: &str, value: impl std::fmt::Display) {
        self.results.push((key.to_string(), value.to_string()));
    }

    fn goto(&mut self, phase: Phase) {
        self.phase = phase;
        self.phase_started = Instant::now();
    }

    fn timed_out(&self, seconds: u64) -> bool {
        self.phase_started.elapsed().as_secs() >= seconds
    }
}

impl App {
    fn grid_contains(&self, needle: &str) -> bool {
        self.projects[self.active_project]
            .tabs
            .first()
            .map(|tab| tab.grid_text().contains(needle))
            .unwrap_or(false)
    }

    fn send(&mut self, text: &str) {
        if let Some(session) = self.active_tab_mut() {
            session.write_str(text);
        }
    }

    fn step_selftest(&mut self) {
        // Watchdog: never leave the window up.
        if self.started.elapsed().as_secs() > 90 {
            if let Some(st) = &mut self.selftest {
                st.record("watchdog_timeout", true);
            }
            self.finish_selftest();
            return;
        }
        let phase = self.selftest.as_ref().unwrap().phase;
        match phase {
            Phase::WaitPrompt => {
                let ready = self.projects[self.active_project]
                    .tabs
                    .first()
                    .map(|tab| tab.bytes_received() > 0)
                    .unwrap_or(false);
                if ready && self.selftest.as_ref().unwrap().timed_out(2) {
                    self.send("Write-Output ('日本語' + 'テストOK')\r");
                    self.selftest.as_mut().unwrap().goto(Phase::Japanese);
                } else if self.selftest.as_ref().unwrap().timed_out(20) {
                    self.selftest
                        .as_mut()
                        .unwrap()
                        .record("prompt_timeout", true);
                    self.finish_selftest();
                }
            }
            Phase::Japanese => {
                if self.grid_contains("日本語テストOK") {
                    self.selftest
                        .as_mut()
                        .unwrap()
                        .record("japanese_output", true);
                    self.send("[Console]::Write(\"`e[31mREDMARK`e[0m`r`n\")\r");
                    self.selftest.as_mut().unwrap().goto(Phase::VtColor);
                } else if self.selftest.as_ref().unwrap().timed_out(15) {
                    self.selftest
                        .as_mut()
                        .unwrap()
                        .record("japanese_output", false);
                    self.finish_selftest();
                }
            }
            Phase::VtColor => {
                if self.grid_contains("REDMARK") {
                    self.selftest
                        .as_mut()
                        .unwrap()
                        .record("vt_color_text", true);
                    // TUI alternate-screen script: enter alt screen,
                    // show a marker, leave, print a restore marker.
                    self.send(
                        "[Console]::Write(\"`e[?1049h`e[HALT-TUI-MARKER\"); \
                         Start-Sleep -Milliseconds 1500; \
                         [Console]::Write(\"`e[?1049l\"); \
                         Write-Output 'AFTER-TUI-MARKER'\r",
                    );
                    self.selftest.as_mut().unwrap().goto(Phase::TuiAltScreen);
                } else if self.selftest.as_ref().unwrap().timed_out(15) {
                    self.selftest
                        .as_mut()
                        .unwrap()
                        .record("vt_color_text", false);
                    self.finish_selftest();
                }
            }
            Phase::TuiAltScreen => {
                if self.grid_contains("ALT-TUI-MARKER") {
                    let st = self.selftest.as_mut().unwrap();
                    if !st.alt_screen_observed {
                        st.alt_screen_observed = true;
                        st.record("tui_alt_marker_visible", true);
                    }
                    if self
                        .selftest
                        .as_ref()
                        .unwrap()
                        .results
                        .iter()
                        .any(|(key, _)| key == "alt_screen_mode_observable")
                    {
                        // Recorded once already.
                    } else {
                        let mode_alt = self.projects[self.active_project]
                            .tabs
                            .first()
                            .map(|tab| tab.mode().contains(TermMode::ALT_SCREEN))
                            .unwrap_or(false);
                        self.selftest
                            .as_mut()
                            .unwrap()
                            .record("alt_screen_mode_observable", mode_alt);
                    }
                }
                if self.grid_contains("AFTER-TUI-MARKER") {
                    let st = self.selftest.as_mut().unwrap();
                    if !st.alt_screen_observed {
                        st.record("tui_alt_marker_visible", false);
                    }
                    st.record("tui_restore_marker", true);
                    self.send(
                        "$k=[Console]::ReadKey($true); Write-Output ('KEYGOT-' + $k.KeyChar)\r",
                    );
                    self.selftest.as_mut().unwrap().goto(Phase::TuiKeyInput);
                } else if self.selftest.as_ref().unwrap().timed_out(20) {
                    self.selftest
                        .as_mut()
                        .unwrap()
                        .record("tui_restore_marker", false);
                    self.finish_selftest();
                }
            }
            Phase::TuiKeyInput => {
                // Send the key once the ReadKey call is likely
                // active. Exactly once: extra keys would echo at
                // the next prompt and corrupt the next command.
                if self.selftest.as_ref().unwrap().timed_out(1)
                    && !self.selftest.as_ref().unwrap().key_sent
                {
                    self.selftest.as_mut().unwrap().key_sent = true;
                    self.send("x");
                }
                if self.grid_contains("KEYGOT-x") {
                    self.selftest
                        .as_mut()
                        .unwrap()
                        .record("tui_key_input", true);
                    if let Some(session) = self.active_tab_mut() {
                        session.resize(TerminalSize {
                            columns: 100,
                            rows: 30,
                        });
                    }
                    self.send(
                        "Write-Output ('W=' + [Console]::WindowWidth + 'x' + [Console]::WindowHeight)\r",
                    );
                    self.selftest.as_mut().unwrap().goto(Phase::Resize);
                } else if self.selftest.as_ref().unwrap().timed_out(15) {
                    self.selftest
                        .as_mut()
                        .unwrap()
                        .record("tui_key_input", false);
                    self.finish_selftest();
                }
            }
            Phase::Resize => {
                if self.grid_contains("W=100x30") {
                    self.selftest
                        .as_mut()
                        .unwrap()
                        .record("resize_100x30", true);
                    self.selftest.as_mut().unwrap().flood_started = Some(Instant::now());
                    self.send(
                        "1..5000 | ForEach-Object { \"flood-line-$_\" }; Write-Output ('FLOOD-' + 'DONE')\r",
                    );
                    self.selftest.as_mut().unwrap().goto(Phase::Flood);
                } else if self.selftest.as_ref().unwrap().timed_out(15) {
                    let tail = self
                        .projects
                        .get(self.active_project)
                        .and_then(|project| project.tabs.first())
                        .map(|tab| {
                            tab.grid_lines()
                                .into_iter()
                                .filter(|line| !line.trim().is_empty())
                                .collect::<Vec<_>>()
                                .join(" | ")
                        })
                        .unwrap_or_default();
                    let st = self.selftest.as_mut().unwrap();
                    st.record("resize_100x30", false);
                    st.record("resize_grid_tail", tail.replace('"', "'"));
                    self.finish_selftest();
                }
            }
            Phase::Flood => {
                if self.grid_contains("FLOOD-DONE") {
                    let st = self.selftest.as_mut().unwrap();
                    let ms = st
                        .flood_started
                        .map(|t| t.elapsed().as_secs_f64() * 1000.0)
                        .unwrap_or(0.0);
                    st.record("flood_5000_lines_ms", format!("{ms:.0}"));
                    // M3: scrollback, selection and search over the
                    // flooded output, checked programmatically.
                    let mut scrollback_ok = false;
                    let mut flood_history = 0usize;
                    let mut selection_ok = false;
                    let mut search_ok = false;
                    if let Some(session) = self.active_tab_mut() {
                        let history = session.history_size();
                        flood_history = history;
                        session.scroll_top();
                        scrollback_ok = history > 0
                            && session.display_offset() == history
                            && session.grid_text().contains("flood-line-");
                        session.select_all();
                        selection_ok = session
                            .selection_text()
                            .map(|text| {
                                text.contains("flood-line-1") && text.contains("FLOOD-DONE")
                            })
                            .unwrap_or(false);
                        session.clear_selection();
                        search_ok = session.search("flood-line-123", None).is_some()
                            && session
                                .selection_text()
                                .map(|text| text.contains("flood-line-123"))
                                .unwrap_or(false);
                        session.clear_selection();
                        session.scroll_bottom();
                    }
                    let st = self.selftest.as_mut().unwrap();
                    st.record("flood_history_size", flood_history);
                    st.record("scrollback_top_visible", scrollback_ok);
                    st.record("selection_all_contains", selection_ok);
                    st.record("search_hit", search_ok);
                    self.add_tab();
                    self.send("Write-Output ('SECOND-' + 'TAB-MARKER')\r");
                    self.selftest.as_mut().unwrap().goto(Phase::SecondTab);
                } else if self.selftest.as_ref().unwrap().timed_out(30) {
                    self.selftest
                        .as_mut()
                        .unwrap()
                        .record("flood_5000_lines_ms", "timeout");
                    self.finish_selftest();
                }
            }
            Phase::SecondTab => {
                let second_ok = self.projects[self.active_project]
                    .tabs
                    .get(1)
                    .map(|tab| tab.grid_text().contains("SECOND-TAB-MARKER"))
                    .unwrap_or(false);
                if second_ok {
                    // M4: history capture from the shell inbox,
                    // then explicit re-run of the Japanese
                    // command into the second tab.
                    self.refresh_history_local();
                    let captured = self
                        .history_records
                        .iter()
                        .any(|record| record.command.contains("SECOND-"));
                    let japanese = self
                        .history_records
                        .iter()
                        .find(|record| record.command.contains("日本語"))
                        .cloned();
                    // The shell inbox is written from the prompt
                    // hook, which can lag the visible output.
                    // Poll until the records land or we time out
                    // instead of sampling once (M8 release check
                    // found this flaky on a clean data directory).
                    if (!captured || japanese.is_none())
                        && !self.selftest.as_ref().unwrap().timed_out(20)
                    {
                        return;
                    }
                    let isolated = !self.grid_contains("SECOND-TAB-MARKER");
                    let st = self.selftest.as_mut().unwrap();
                    st.record("second_tab_output", true);
                    st.record("tab_isolation", isolated);
                    st.record("history_capture", captured);
                    st.record("history_japanese_record", japanese.is_some());
                    match japanese {
                        Some(record) => {
                            self.history_target = format!("{}:1", self.active_project);
                            self.history_rerun(&record);
                            self.selftest.as_mut().unwrap().goto(Phase::HistoryRerun);
                        }
                        None => {
                            st.record("history_rerun_output", false);
                            self.finish_selftest();
                        }
                    }
                } else if self.selftest.as_ref().unwrap().timed_out(20) {
                    self.selftest
                        .as_mut()
                        .unwrap()
                        .record("second_tab_output", false);
                    self.finish_selftest();
                }
            }
            Phase::HistoryRerun => {
                let ok = self.projects[self.active_project]
                    .tabs
                    .get(1)
                    .map(|tab| tab.grid_text().contains("日本語テストOK"))
                    .unwrap_or(false);
                if ok {
                    let st = self.selftest.as_mut().unwrap();
                    st.record("history_rerun_output", true);
                    st.goto(Phase::Done);
                    self.finish_selftest();
                } else if self.selftest.as_ref().unwrap().timed_out(20) {
                    self.selftest
                        .as_mut()
                        .unwrap()
                        .record("history_rerun_output", false);
                    self.finish_selftest();
                }
            }
            Phase::Done => {}
        }
    }

    fn finish_selftest(&mut self) {
        if let Some(st) = &mut self.selftest {
            st.record(
                "first_frame_ms",
                format!("{:.0}", self.first_frame_ms.unwrap_or(0.0)),
            );
            st.record("settings_roundtrip", self.settings_selftest_ok);
            st.record(
                "font_loaded",
                self.font_loaded.clone().unwrap_or_else(|| "none".into()),
            );
            let mut json = String::from("{\n");
            for (index, (key, value)) in st.results.iter().enumerate() {
                let rendered = if value == "true"
                    || value == "false"
                    || value.chars().all(|c| c.is_ascii_digit())
                {
                    value.clone()
                } else {
                    format!("\"{value}\"")
                };
                json.push_str(&format!("  \"{key}\": {rendered}"));
                if index + 1 < st.results.len() {
                    json.push(',');
                }
                json.push('\n');
            }
            json.push_str("}\n");
            let _ = std::fs::write(&st.out_path, json);
        }
        // Exit explicitly: closing the viewport alone can leave the
        // process alive, and the selftest must not leave a window.
        std::process::exit(0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keys(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| value.to_string()).collect()
    }

    #[test]
    fn history_age_label_buckets() {
        let now = 1_000_000_000_000;
        assert_eq!(App::history_age_label(now, now), "たった今");
        assert_eq!(App::history_age_label(now - 5 * 60_000, now), "5分前");
        assert_eq!(App::history_age_label(now - 3 * 3_600_000, now), "3時間前");
        assert_eq!(App::history_age_label(now - 4 * 86_400_000, now), "4日前");
        assert_eq!(
            App::history_age_label(now - 90 * 86_400_000, now),
            "3か月前"
        );
        // Future timestamps clamp instead of going negative.
        assert_eq!(App::history_age_label(now + 60_000, now), "たった今");
    }

    #[test]
    fn history_target_prefers_explicit_then_active_then_first() {
        let targets = keys(&["human:a", "human:b", "human:c"]);
        assert_eq!(
            App::resolve_history_target(&targets, "human:c", "human:b"),
            Some("human:c".into())
        );
        // Stale/invalid choice falls back to the active tab,
        // never silently to the first tab.
        assert_eq!(
            App::resolve_history_target(&targets, "human:gone", "human:b"),
            Some("human:b".into())
        );
        assert_eq!(
            App::resolve_history_target(&targets, "", ""),
            Some("human:a".into())
        );
        assert_eq!(App::resolve_history_target(&[], "", ""), None);
    }

    #[test]
    fn history_tab_filter_ids_cover_stable_and_legacy() {
        let ids = App::history_tab_accepted_ids("human:s1", &keys(&["s1", "s2"]));
        // Stable tab id, both session ids (legacy records), and
        // their human tab-id forms; no duplicates.
        assert_eq!(ids, keys(&["human:s1", "s1", "s2", "human:s2"]));
        // Codex tab: group id plus session ids.
        let ids = App::history_tab_accepted_ids("codex:proj:t1", &keys(&["c1"]));
        assert_eq!(ids, keys(&["codex:proj:t1", "c1", "human:c1"]));
        assert!(App::history_tab_accepted_ids("", &[]).is_empty());
    }

    #[test]
    fn project_rename_is_display_name_only() {
        // Stored form: empty means the default display (the
        // project id); clearing or typing the default back
        // resets, exactly like tab rename.
        assert_eq!(project_display_name("proj-a", ""), "proj-a");
        assert_eq!(project_display_name("proj-a", "Alpha"), "Alpha");
        assert_eq!(sanitized_rename("", "proj-a"), "");
        assert_eq!(sanitized_rename("  ", "proj-a"), "");
        assert_eq!(sanitized_rename("proj-a", "proj-a"), "");
        assert_eq!(sanitized_rename("  Alpha  ", "proj-a"), "Alpha");
        assert_eq!(sanitized_rename("a\tb\nc", "proj-a"), "abc");
        let long = "あ".repeat(100);
        assert_eq!(sanitized_rename(&long, "proj-a").chars().count(), 64);
        // The stored form round-trips through the display name
        // without touching identity or root.
        let project = Project {
            name: "Alpha".into(),
            project_id: "proj-a".into(),
            cwd: Some(PathBuf::from("C:\\work\\a")),
            tabs: Vec::new(),
            active_tab: 0,
        };
        assert_eq!(stored_project_name(&project), "Alpha");
        assert_eq!(
            project_display_name(&project.project_id, &stored_project_name(&project)),
            "Alpha"
        );
        let defaulted = Project {
            name: "proj-a".into(),
            ..project
        };
        assert_eq!(stored_project_name(&defaulted), "");
        assert_eq!(defaulted.project_id, "proj-a");
    }

    #[test]
    fn ctrl_c_copies_with_selection_and_interrupts_without() {
        // Regression: egui-winit turns Ctrl+C into
        // Event::Copy and never emits the Key event, so
        // Ctrl+C did nothing in the terminal (2026-12-21).
        // Windows Terminal semantics (2026-12-22): the same
        // event copies when text is selected and interrupts
        // otherwise. Ctrl+Insert arrives as the same event
        // and cannot be distinguished, so it shares this
        // routing. Dialogs never reach this routing (the
        // UiInputBlock guard returns first), so their
        // TextEdit copy/cut is unaffected.
        let mods = |ctrl: bool, shift: bool, alt: bool| egui::Modifiers {
            ctrl,
            shift,
            alt,
            ..Default::default()
        };
        assert_eq!(
            clipboard_key_action(true, mods(true, false, false), false),
            ClipboardKeyAction::CtrlC
        );
        assert_eq!(
            clipboard_key_action(true, mods(true, false, false), true),
            ClipboardKeyAction::CopySelection
        );
        assert_eq!(
            clipboard_key_action(false, mods(true, false, false), true),
            ClipboardKeyAction::CtrlX
        );
        // Dedicated Copy key (no modifiers) still copies;
        // Shift+Delete keeps its key encoding.
        assert_eq!(
            clipboard_key_action(true, mods(false, false, false), true),
            ClipboardKeyAction::CopySelection
        );
        assert_eq!(
            clipboard_key_action(false, mods(false, true, false), false),
            ClipboardKeyAction::ShiftDelete
        );
        // Ctrl+Shift+C/V never arrive as clipboard events
        // (they stay Key events for the GUI shortcuts); if
        // they ever did, they must not become SIGINT.
        assert_eq!(
            clipboard_key_action(true, mods(true, true, false), true),
            ClipboardKeyAction::Ignore
        );
        assert_eq!(
            clipboard_key_action(false, mods(true, false, true), false),
            ClipboardKeyAction::Ignore
        );
    }

    #[test]
    fn enter_and_escape_act_on_selection_only() {
        // Windows Terminal defaults (2026-12-22): with a
        // selection, Enter copies and Escape clears it;
        // without one both pass through to the terminal
        // encoding (newline / ESC). Shift+Insert pastes
        // regardless of selection. This routing is shared by
        // human and Codex tabs and does not consult the
        // lease, so copying works on a Codex tab without the
        // lease while Ctrl+C without a selection still takes
        // the interrupt path in send_ctrl_c.
        let mods = |ctrl: bool, shift: bool, alt: bool| egui::Modifiers {
            ctrl,
            shift,
            alt,
            ..Default::default()
        };
        let plain = mods(false, false, false);
        assert_eq!(
            selection_key_action(egui::Key::Enter, plain, true),
            SelectionKeyAction::CopySelection
        );
        assert_eq!(
            selection_key_action(egui::Key::Enter, plain, false),
            SelectionKeyAction::Pass
        );
        assert_eq!(
            selection_key_action(egui::Key::Escape, plain, true),
            SelectionKeyAction::ClearSelection
        );
        assert_eq!(
            selection_key_action(egui::Key::Escape, plain, false),
            SelectionKeyAction::Pass
        );
        // Modified Enter/Escape keep their terminal encoding
        // even with a selection.
        assert_eq!(
            selection_key_action(egui::Key::Enter, mods(false, true, false), true),
            SelectionKeyAction::Pass
        );
        assert_eq!(
            selection_key_action(egui::Key::Escape, mods(true, false, false), true),
            SelectionKeyAction::Pass
        );
        assert_eq!(
            selection_key_action(egui::Key::Insert, mods(false, true, false), false),
            SelectionKeyAction::Paste
        );
        assert_eq!(
            selection_key_action(egui::Key::Insert, mods(false, true, false), true),
            SelectionKeyAction::Paste
        );
        assert_eq!(
            selection_key_action(egui::Key::Insert, plain, true),
            SelectionKeyAction::Pass
        );
    }

    #[test]
    fn focused_settings_button_does_not_reactivate_from_terminal_keys() {
        // Regression (2026-12-22): the settings window opened
        // by itself during keyboard-only use. A button clicked
        // once keeps egui focus, so Enter/Space typed into the
        // terminal re-activated it. While the terminal owns
        // the keyboard the focus is released before widgets
        // run, so those keys cannot click the button; while a
        // keyboard-owning surface is open, focus is kept.
        let ctx = egui::Context::default();
        ctx.set_fonts(egui::FontDefinitions::empty());
        let clicks = std::cell::Cell::new(0usize);
        let button_id = std::cell::Cell::new(egui::Id::NULL);
        let mut time = 0.0_f64;
        let mut frame = |events: Vec<egui::Event>, block: UiInputBlock| {
            time += 0.5;
            release_terminal_keyboard_focus(&ctx, block);
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(800.0, 600.0),
                )),
                time: Some(time),
                events,
                ..Default::default()
            };
            let output = ctx.run_ui(input, |ui| {
                let response = ui.button("設定");
                button_id.set(response.id);
                if response.clicked() {
                    clicks.set(clicks.get() + 1);
                }
            });
            output.drop_without_applying_deltas();
            release_terminal_keyboard_focus(&ctx, block);
        };
        let key = |key: egui::Key| {
            vec![
                egui::Event::Key {
                    key,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: egui::Modifiers::default(),
                },
                egui::Event::Key {
                    key,
                    physical_key: None,
                    pressed: false,
                    repeat: false,
                    modifiers: egui::Modifiers::default(),
                },
            ]
        };
        let terminal = UiInputBlock::default();
        let settings = UiInputBlock {
            settings: true,
            ..Default::default()
        };

        frame(Vec::new(), terminal);
        // Simulate the earlier click leaving focus on the
        // button, then typing in the terminal.
        ctx.memory_mut(|memory| memory.request_focus(button_id.get()));
        for key_code in [egui::Key::Enter, egui::Key::Space, egui::Key::Tab] {
            ctx.memory_mut(|memory| memory.request_focus(button_id.get()));
            frame(key(key_code), terminal);
            assert_eq!(clicks.get(), 0, "{key_code:?} re-activated the button");
            assert_eq!(ctx.memory(|memory| memory.focused()), None);
        }
        // With a keyboard-owning surface open, focus and
        // button activation keep working as usual.
        ctx.memory_mut(|memory| memory.request_focus(button_id.get()));
        frame(key(egui::Key::Enter), settings);
        assert_eq!(clicks.get(), 1);
    }

    #[test]
    fn only_ended_human_tabs_can_restart() {
        assert!(App::tab_can_restart(TabKind::Human, false));
        assert!(!App::tab_can_restart(TabKind::Human, true));
        assert!(!App::tab_can_restart(TabKind::Codex, false));
        assert!(!App::tab_can_restart(TabKind::Codex, true));
    }

    #[test]
    fn rerun_queues_for_pending_new_tab() {
        let targets = keys(&["human:a", "human:b"]);
        // New tab requested (focus) but not created yet, and no
        // explicit different target: queue for the new tab.
        assert!(App::should_queue_rerun(true, &targets, "", "human:b"));
        assert!(App::should_queue_rerun(
            true, &targets, "human:b", "human:b"
        ));
        // Explicit different existing target runs there now.
        assert!(!App::should_queue_rerun(
            true, &targets, "human:a", "human:b"
        ));
        // No pending create: never queue.
        assert!(!App::should_queue_rerun(false, &targets, "", "human:b"));
    }

    fn contrast_ratio(a: egui::Color32, b: egui::Color32) -> f64 {
        fn luminance(color: egui::Color32) -> f64 {
            let channel = |value: u8| {
                let value = value as f64 / 255.0;
                if value <= 0.03928 {
                    value / 12.92
                } else {
                    ((value + 0.055) / 1.055).powf(2.4)
                }
            };
            0.2126 * channel(color.r()) + 0.7152 * channel(color.g()) + 0.0722 * channel(color.b())
        }
        let (hi, lo) = {
            let (x, y) = (luminance(a), luminance(b));
            if x >= y {
                (x, y)
            } else {
                (y, x)
            }
        };
        (hi + 0.05) / (lo + 0.05)
    }

    #[test]
    fn bar_palette_is_high_contrast_on_both_themes() {
        // Tab/search bar text, selected tab, dots, badges and
        // warning/error text must stay readable on the explicit
        // bar fill in both themes (light theme tab text sank
        // into the dark root background, 2026-12-19).
        for dark_mode in [true, false] {
            let fill = bar_fill(dark_mode);
            let text = bar_text_color(dark_mode);
            assert!(
                contrast_ratio(text, fill) > 7.0,
                "bar text dark={dark_mode}"
            );
            assert!(
                contrast_ratio(text, selected_tab_fill(dark_mode)) > 4.5,
                "selected tab dark={dark_mode}"
            );
            for (name, color) in [
                ("accent", accent_color(dark_mode)),
                ("running dot", running_dot_color(dark_mode)),
                ("muted dot", muted_dot_color(dark_mode)),
                ("error", error_color(dark_mode)),
                ("human badge", human_badge_color(dark_mode)),
                ("warning", warning_color_for(dark_mode)),
            ] {
                assert!(
                    contrast_ratio(color, fill) > 4.5,
                    "{name} dark={dark_mode} ratio={}",
                    contrast_ratio(color, fill)
                );
            }
        }
    }

    #[test]
    fn theme_setting_pins_preference_over_system() {
        // Regression: set_visuals alone left the preference on
        // System, so a light OS theme started the window light
        // despite the dark setting (2026-12-19 feedback).
        let ctx = egui::Context::default();
        apply_theme_to(&ctx, "dark");
        assert_eq!(ctx.theme(), egui::Theme::Dark);
        assert!(ctx.global_style().visuals.dark_mode);
        apply_theme_to(&ctx, "light");
        assert_eq!(ctx.theme(), egui::Theme::Light);
        assert!(!ctx.global_style().visuals.dark_mode);
        // Unknown values fall back to dark, like sanitized().
        apply_theme_to(&ctx, "neon");
        assert_eq!(ctx.theme(), egui::Theme::Dark);
    }

    #[test]
    fn metadata_text_is_high_contrast_on_both_themes() {
        // Luminance distance from the panel extremes must be
        // large; weak theme colours failed this in practice.
        let dark = metadata_text_color(true);
        assert!(dark.r() > 0xe0 && dark.g() > 0xe0 && dark.b() > 0xe0);
        let light = metadata_text_color(false);
        assert!(light.r() < 0x30 && light.g() < 0x30 && light.b() < 0x30);
    }

    #[test]
    fn ui_surfaces_block_terminal_keyboard() {
        // Regression: typing in the tab-rename dialog also
        // typed into the terminal behind it (2026-12-19).
        // Every keyboard-owning surface must block routing.
        assert!(!UiInputBlock::default().blocks_terminal_keyboard());
        for block in [
            UiInputBlock {
                rename: true,
                ..Default::default()
            },
            UiInputBlock {
                search: true,
                ..Default::default()
            },
            UiInputBlock {
                history: true,
                ..Default::default()
            },
            UiInputBlock {
                settings: true,
                ..Default::default()
            },
            UiInputBlock {
                hook: true,
                ..Default::default()
            },
            UiInputBlock {
                interrupt_confirm: true,
                ..Default::default()
            },
            UiInputBlock {
                lease_confirm: true,
                ..Default::default()
            },
            UiInputBlock {
                paste_confirm: true,
                ..Default::default()
            },
            UiInputBlock {
                close_confirm: true,
                ..Default::default()
            },
            UiInputBlock {
                about: true,
                ..Default::default()
            },
            UiInputBlock {
                env_diff: true,
                ..Default::default()
            },
            UiInputBlock {
                startup_script: true,
                ..Default::default()
            },
        ] {
            assert!(block.blocks_terminal_keyboard());
        }
        // Search alone keeps terminal mouse selection; modal
        // surfaces (even combined with search) do not.
        let search = UiInputBlock {
            search: true,
            ..Default::default()
        };
        assert!(search.search_only());
        assert!(!search.blocks_terminal_mouse());
        let rename = UiInputBlock {
            rename: true,
            ..Default::default()
        };
        assert!(rename.blocks_terminal_mouse());
        let both = UiInputBlock {
            search: true,
            rename: true,
            ..Default::default()
        };
        assert!(!both.search_only());
        assert!(both.blocks_terminal_mouse());
    }

    #[test]
    fn project_selector_left_click_list_right_click_menu() {
        // Regression (2026-12-21): the selector's right-click
        // rename menu used the default context-menu popup id,
        // which is the same id egui gives the ComboBox list
        // popup (`response.id.with("popup")`). Left click
        // opened the list and the context menu closed it in
        // the same frame; right click opened both at once.
        // Drive the real widgets headlessly and check that
        // left click opens only the list and right click
        // opens only the menu.
        let ctx = egui::Context::default();
        ctx.set_fonts(egui::FontDefinitions::empty());
        let selector_rect = std::cell::Cell::new(egui::Rect::NOTHING);
        let list_popup_id = std::cell::Cell::new(egui::Id::NULL);
        let menu_popup_id = std::cell::Cell::new(egui::Id::NULL);
        let mut time = 0.0_f64;
        let mut frame = |events: Vec<egui::Event>| {
            time += 0.5;
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(800.0, 600.0),
                )),
                time: Some(time),
                events,
                ..Default::default()
            };
            let output = ctx.run_ui(input, |ui| {
                let selector = egui::ComboBox::from_id_salt("project_selector")
                    .selected_text("TermLink")
                    .show_ui(ui, |ui| {
                        let _ = ui.selectable_label(true, "TermLink");
                        let _ = ui.button("プロジェクト名を変更");
                    });
                selector_rect.set(selector.response.rect);
                list_popup_id.set(selector.response.id.with("popup"));
                menu_popup_id.set(project_selector_context_menu_id(&selector.response));
                project_selector_context_menu(&selector.response, |ui| {
                    let _ = ui.button("プロジェクト名を変更");
                });
            });
            output.drop_without_applying_deltas();
        };
        let click = |frame: &mut dyn FnMut(Vec<egui::Event>),
                     pos: egui::Pos2,
                     button: egui::PointerButton| {
            frame(vec![egui::Event::PointerMoved(pos)]);
            frame(vec![egui::Event::PointerButton {
                pos,
                button,
                pressed: true,
                modifiers: egui::Modifiers::default(),
            }]);
            frame(vec![egui::Event::PointerButton {
                pos,
                button,
                pressed: false,
                modifiers: egui::Modifiers::default(),
            }]);
        };

        frame(Vec::new());
        assert_ne!(list_popup_id.get(), menu_popup_id.get());
        let center = selector_rect.get().center();
        assert!(selector_rect.get().contains(center));

        // Left click: only the project list opens.
        click(&mut frame, center, egui::PointerButton::Primary);
        assert!(egui::Popup::is_id_open(&ctx, list_popup_id.get()));
        assert!(!egui::Popup::is_id_open(&ctx, menu_popup_id.get()));

        // Right click: only the rename menu opens.
        click(&mut frame, center, egui::PointerButton::Secondary);
        assert!(!egui::Popup::is_id_open(&ctx, list_popup_id.get()));
        assert!(egui::Popup::is_id_open(&ctx, menu_popup_id.get()));

        // Left click again: back to only the list. Click the
        // left edge: the rename menu opened at the pointer
        // covers the selector centre.
        let left_edge = egui::pos2(selector_rect.get().left() + 4.0, center.y);
        click(&mut frame, left_edge, egui::PointerButton::Primary);
        assert!(egui::Popup::is_id_open(&ctx, list_popup_id.get()));
        assert!(!egui::Popup::is_id_open(&ctx, menu_popup_id.get()));
    }

    fn test_project(name: &str, project_id: &str, tab_ids: &[&str]) -> Project {
        let (commands, _receiver) = std::sync::mpsc::channel::<CoreCommand>();
        Project {
            name: name.to_string(),
            project_id: project_id.to_string(),
            cwd: None,
            tabs: tab_ids
                .iter()
                .map(|tab_id| {
                    Tab::remote(
                        String::new(),
                        TabKind::Human,
                        tab_id.to_string(),
                        format!("session-{tab_id}"),
                        project_id.to_string(),
                        None,
                        commands.clone(),
                    )
                })
                .collect(),
            active_tab: 0,
        }
    }

    #[test]
    fn duplicate_projects_merge_keeping_every_tab() {
        // Regression (2026-12-22): adding a project and
        // renaming it to CodexBridge showed CodexBridge twice,
        // because the renamed project (id "Project 1", display
        // name "CodexBridge") and the session-registered
        // project (id "CodexBridge") were treated as different
        // projects. TermLink/termlink differed only by case.
        let mut projects = vec![
            test_project("TermLink", "TermLink", &[]),
            test_project("CodexBridge", "Project 1", &["human:a"]),
            test_project("termlink", "termlink", &["human:b", "codex:termlink:t"]),
            test_project("CodexBridge", "CodexBridge", &["codex:CodexBridge:t"]),
            test_project("TaskHub", "Project 2", &["human:c"]),
        ];
        projects[2].cwd = Some(PathBuf::from("repo-root"));
        let mut active = 3usize;
        merge_duplicate_projects(&mut projects, &mut active);
        let names: Vec<&str> = projects.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, ["TermLink", "CodexBridge", "TaskHub"]);
        // Every tab survives the merge, in survivor order.
        let tab_ids: Vec<&str> = projects
            .iter()
            .flat_map(|p| p.tabs.iter().map(|t| t.tab_id.as_str()))
            .collect();
        assert_eq!(
            tab_ids,
            [
                "human:b",
                "codex:termlink:t",
                "human:a",
                "codex:CodexBridge:t",
                "human:c"
            ]
        );
        // The empty initial placeholder adopted the absorbed
        // project's root; selection followed the merged
        // CodexBridge project and its active tab.
        assert_eq!(projects[0].cwd, Some(PathBuf::from("repo-root")));
        assert_eq!(active, 1);
        assert_eq!(
            projects[1].tabs[projects[1].active_tab].tab_id,
            "codex:CodexBridge:t"
        );
        // Idempotent: merging again changes nothing.
        merge_duplicate_projects(&mut projects, &mut active);
        assert_eq!(projects.len(), 3);
        assert_eq!(active, 1);
    }

    #[test]
    fn project_identity_matches_id_or_name_case_insensitively() {
        let renamed = test_project("CodexBridge", "Project 1", &[]);
        assert!(project_matches_key(&renamed, "CodexBridge"));
        assert!(project_matches_key(&renamed, "codexbridge"));
        assert!(project_matches_key(&renamed, "Project 1"));
        assert!(project_matches_key(&renamed, " project 1 "));
        assert!(!project_matches_key(&renamed, "TaskHub"));
        assert!(!project_matches_key(&renamed, ""));
        let initial = test_project("TermLink", "TermLink", &[]);
        assert!(projects_are_duplicates(
            &initial,
            &test_project("termlink", "termlink", &[])
        ));
        assert!(!projects_are_duplicates(
            &initial,
            &test_project("TaskHub", "Project 2", &[])
        ));
    }

    #[test]
    fn next_project_name_skips_used_numbers() {
        // Regression (2026-12-22): the add-project counter
        // restarted at 1 every GUI start and reused ids.
        let projects = vec![
            test_project("CodexBridge", "Project 1", &[]),
            test_project("TaskHub", "Project 2", &[]),
            test_project("Project 4", "Project 4", &[]),
        ];
        assert_eq!(next_project_name(&projects), "Project 3");
        assert_eq!(next_project_name(&[]), "Project 1");
        // A display name alone also reserves the number.
        let projects = vec![test_project("Project 1", "other", &[])];
        assert_eq!(next_project_name(&projects), "Project 2");
    }

    #[test]
    fn drag_selection_anchors_at_press_origin() {
        // Regression (2026-12-22): drag_started fires only
        // after the pointer moves past egui's 6pt click
        // distance; anchoring there shifted the selection
        // start almost a character from the press point.
        let rect = egui::Rect::from_min_size(egui::pos2(8.0, 88.0), egui::vec2(960.0, 520.0));
        let size = TerminalSize {
            columns: 114,
            rows: 30,
        };
        // Press in column 10, drag started 7pt later (column
        // 11): the anchor stays in column 10.
        let press = egui::pos2(8.0 + 10.0 * 8.4 + 4.0, 88.0 + 5.0 * 17.0 + 8.0);
        let current = press + egui::vec2(7.0, 0.0);
        let ((start, _), (end, _)) =
            drag_selection_points(Some(press), current, rect, 8.4, 17.0, size, 0);
        assert_eq!(start.column.0, 10);
        assert_eq!(start.line.0, 5);
        assert_eq!(end.column.0, 11);
        // Without a press origin the current position anchors.
        let ((start, _), _) = drag_selection_points(None, current, rect, 8.4, 17.0, size, 0);
        assert_eq!(start.column.0, 11);
        // Scrolled up: both points shift into history lines.
        let ((start, _), (end, _)) =
            drag_selection_points(Some(press), current, rect, 8.4, 17.0, size, 3);
        assert_eq!(start.line.0, 2);
        assert_eq!(end.line.0, 2);
    }

    #[test]
    fn resize_authority_focus_or_tab_switch() {
        assert!(should_resize_active_tab(true, false));
        assert!(should_resize_active_tab(false, true));
        assert!(should_resize_active_tab(true, true));
        // An unfocused window showing the same tab must not
        // fight the focused window over the grid size.
        assert!(!should_resize_active_tab(false, false));
    }
    #[test]
    fn tab_status_dot_definitions() {
        // Running, no waiting signal: blue. This includes a
        // human tab whose shell integration has not reported
        // yet; stdin blocking is never guessed green.
        assert_eq!(
            tab_status_dot("running", None, false, 0),
            TabStatusDot::Running
        );
        // Shell at its prompt, or held Codex input waiting
        // for a decision: green, and it wins over blue.
        assert_eq!(
            tab_status_dot("running", None, true, 0),
            TabStatusDot::AwaitingInput
        );
        assert_eq!(
            tab_status_dot("running", None, false, 2),
            TabStatusDot::AwaitingInput
        );
        // Error endings: red. Normal endings: no dot.
        assert_eq!(
            tab_status_dot("exited", Some(1), false, 0),
            TabStatusDot::Error
        );
        assert_eq!(
            tab_status_dot("interrupted", Some(130), false, 0),
            TabStatusDot::Error
        );
        assert_eq!(
            tab_status_dot("exited_unrecorded", None, true, 1),
            TabStatusDot::Error
        );
        assert_eq!(
            tab_status_dot("exited", Some(0), false, 0),
            TabStatusDot::None
        );
        assert_eq!(tab_status_dot("exited", None, false, 0), TabStatusDot::None);
        // A stale awaiting flag never turns an ended tab green.
        assert_eq!(
            tab_status_dot("exited", Some(0), true, 0),
            TabStatusDot::None
        );
    }

    #[test]
    fn project_status_dot_aggregates_tab_dots() {
        use TabStatusDot::*;
        // Blue only, green only.
        assert_eq!(project_status_dot([Running]), Running);
        assert_eq!(project_status_dot([AwaitingInput]), AwaitingInput);
        // Blue wins over green, in either order.
        assert_eq!(project_status_dot([Running, AwaitingInput]), Running);
        assert_eq!(project_status_dot([AwaitingInput, Running]), Running);
        // Red never colours the project dot.
        assert_eq!(project_status_dot([Error]), None);
        assert_eq!(project_status_dot([Error, AwaitingInput]), AwaitingInput);
        assert_eq!(project_status_dot([Error, Running]), Running);
        // No blue or green tab: no dot.
        assert_eq!(project_status_dot([None, None]), None);
        assert_eq!(project_status_dot([]), None);
    }

    #[test]
    fn project_selector_label_dot_follows_aggregated_state() {
        for dark_mode in [true, false] {
            let running = project_selector_label("TermLink", TabStatusDot::Running, dark_mode);
            assert_eq!(running.text, "● TermLink");
            assert_eq!(
                running.sections[0].format.color,
                running_dot_color(dark_mode)
            );
            let awaiting =
                project_selector_label("TermLink", TabStatusDot::AwaitingInput, dark_mode);
            assert_eq!(awaiting.text, "● TermLink");
            assert_eq!(awaiting.sections[0].format.color, accent_color(dark_mode));
            let idle = project_selector_label("TermLink", TabStatusDot::None, dark_mode);
            assert_eq!(idle.text, "TermLink");
        }
    }

    #[test]
    fn shell_state_inbox_lines_parse() {
        assert_eq!(
            shell_state_from_inbox_line(r#"{"kind":"shell_state","state":"idle","ts":1}"#),
            Some(true)
        );
        assert_eq!(
            shell_state_from_inbox_line(r#"{"kind":"shell_state","state":"busy","ts":1}"#),
            Some(false)
        );
        // History records sharing the inbox are not shell state.
        assert_eq!(
            shell_state_from_inbox_line(r#"{"kind":"history","command":"ls"}"#),
            None
        );
        assert_eq!(shell_state_from_inbox_line("not json"), None);
    }

    #[test]
    fn close_confirmation_only_for_running_tabs() {
        assert!(close_needs_confirmation(true));
        assert!(!close_needs_confirmation(false));
        // Confirmed close resolves by identity, not position.
        let projects = vec![
            test_project("A", "proj-a", &["human:a"]),
            test_project("B", "proj-b", &["human:b", "human:c"]),
        ];
        assert_eq!(
            App::close_target(&projects, "proj-b", "human:c"),
            Some((1, 1))
        );
        assert_eq!(App::close_target(&projects, "proj-b", "human:a"), None);
        assert_eq!(App::close_target(&projects, "proj-b", ""), None);
        assert_eq!(App::close_target(&projects, "proj-x", "human:c"), None);
    }

    #[test]
    fn close_confirm_dialog_cancel_is_default() {
        // Headless real-widget test: Enter/Escape cancel, the
        // cancel button cancels, only clicking 閉じる confirms.
        let ctx = egui::Context::default();
        ctx.set_fonts(egui::FontDefinitions::empty());
        let mut time = 0.0_f64;
        let mut frame = |events: Vec<egui::Event>| {
            time += 0.5;
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(800.0, 600.0),
                )),
                time: Some(time),
                events,
                ..Default::default()
            };
            let mut result = (None, egui::Rect::NOTHING, egui::Rect::NOTHING);
            let output = ctx.run_ui(input, |ui| {
                result = show_close_confirm_dialog(ui.ctx(), TabKind::Human, "pwsh");
            });
            output.drop_without_applying_deltas();
            result
        };
        let key = |key: egui::Key| {
            vec![egui::Event::Key {
                key,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::default(),
            }]
        };
        let click =
            |frame: &mut dyn FnMut(Vec<egui::Event>) -> (Option<bool>, egui::Rect, egui::Rect),
             pos: egui::Pos2| {
                frame(vec![egui::Event::PointerMoved(pos)]);
                frame(vec![egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::default(),
                }]);
                frame(vec![egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::default(),
                }])
                .0
            };

        let (decision, cancel_rect, close_rect) = frame(Vec::new());
        assert_eq!(decision, None);
        assert!(cancel_rect.width() > 0.0 && close_rect.width() > 0.0);
        // Enter cancels (never confirms), Escape cancels.
        assert_eq!(frame(key(egui::Key::Enter)).0, Some(false));
        assert_eq!(frame(key(egui::Key::Escape)).0, Some(false));
        // Typing for the terminal does not decide anything.
        assert_eq!(frame(vec![egui::Event::Text("ls\r".into())]).0, None);
        // Buttons: cancel cancels, close confirms.
        assert_eq!(click(&mut frame, cancel_rect.center()), Some(false));
        assert_eq!(click(&mut frame, close_rect.center()), Some(true));
    }
    #[test]
    fn restart_notice_names_the_fallback() {
        assert_eq!(
            restart_notice(false, "C:\\gone", "C:\\root"),
            "タブを再開しました"
        );
        let gone = restart_notice(true, "C:\\gone", "C:\\root");
        assert!(
            gone.contains("C:\\gone") && gone.contains("C:\\root"),
            "{gone}"
        );
        let unrecorded = restart_notice(true, "", "C:\\root");
        assert!(unrecorded.contains("記録がない"), "{unrecorded}");
    }

    #[test]
    fn env_diff_dialog_renders_and_closes() {
        // Headless real-widget test (2026-12-26): the dialog
        // renders cwd, added/changed/removed rows, an empty
        // value and an excluded secret row, and closes via
        // its button and Escape but not Enter or typing.
        let ctx = egui::Context::default();
        ctx.set_fonts(egui::FontDefinitions::empty());
        let view = EnvDiffView {
            tab_id: "human:a".into(),
            title: "pwsh".into(),
            loading: false,
            state: Some(TabRestoreState {
                cwd: "C:\\work\\sub".into(),
                entries: vec![
                    termlink_core::EnvDiffEntry {
                        name: "ADDED".into(),
                        kind: EnvChangeKind::Added,
                        value: Some("v".into()),
                    },
                    termlink_core::EnvDiffEntry {
                        name: "EMPTIED".into(),
                        kind: EnvChangeKind::Changed,
                        value: Some(String::new()),
                    },
                    termlink_core::EnvDiffEntry {
                        name: "REMOVED".into(),
                        kind: EnvChangeKind::Removed,
                        value: None,
                    },
                ],
                excluded: vec![termlink_core::ExcludedEnvEntry {
                    name: "MY_TOKEN".into(),
                    kind: EnvChangeKind::Changed,
                }],
                omitted: 0,
                updated_ms: 0,
            }),
        };
        let mut time = 0.0_f64;
        let mut frame = |events: Vec<egui::Event>| {
            time += 0.5;
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(900.0, 700.0),
                )),
                time: Some(time),
                events,
                ..Default::default()
            };
            let mut result = (false, egui::Rect::NOTHING);
            let output = ctx.run_ui(input, |ui| {
                result = show_env_diff_dialog(ui.ctx(), &view);
            });
            output.drop_without_applying_deltas();
            result
        };
        let key = |key: egui::Key| {
            vec![egui::Event::Key {
                key,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::default(),
            }]
        };
        let (close, close_rect) = frame(Vec::new());
        assert!(!close);
        assert!(close_rect.width() > 0.0 && close_rect.height() > 0.0);
        // Enter and terminal typing do not close it; Escape does.
        assert!(!frame(key(egui::Key::Enter)).0);
        assert!(!frame(vec![egui::Event::Text("ls\r".into())]).0);
        assert!(frame(key(egui::Key::Escape)).0);
        // The close button closes it.
        frame(vec![egui::Event::PointerMoved(close_rect.center())]);
        frame(vec![egui::Event::PointerButton {
            pos: close_rect.center(),
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: egui::Modifiers::default(),
        }]);
        let (close, _) = frame(vec![egui::Event::PointerButton {
            pos: close_rect.center(),
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::default(),
        }]);
        assert!(close);

        // No-diff and no-record states render too.
        for state in [
            Some(TabRestoreState {
                cwd: "C:\\work".into(),
                ..Default::default()
            }),
            None,
        ] {
            let view = EnvDiffView {
                tab_id: "human:a".into(),
                title: "pwsh".into(),
                loading: false,
                state,
            };
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(900.0, 700.0),
                )),
                time: Some(99.0),
                ..Default::default()
            };
            let output = ctx.run_ui(input, |ui| {
                let _ = show_env_diff_dialog(ui.ctx(), &view);
            });
            output.drop_without_applying_deltas();
        }
    }

    #[test]
    fn startup_script_dialog_actions() {
        // Headless real-widget test (2026-12-26): the dialog
        // renders current registration and error, typing and
        // Enter-in-field / save / clear / Escape produce the
        // right actions, and terminal typing alone decides
        // nothing (UiInputBlock keeps it from the terminal).
        // Inline entry (same day): switching to direct input
        // shows the kind radios and the multi-line field,
        // typing and Enter go into the body without saving,
        // switching back keeps both buffers, and only the
        // selected form is what `registration` would save.
        let ctx = egui::Context::default();
        ctx.set_fonts(egui::FontDefinitions::empty());
        let mut view = StartupScriptView::new(
            "human:a".into(),
            "pwsh".into(),
            Some(StartupScript::Path("C:\\init.ps1".into())),
            Some("ファイルが見つかりません".into()),
        );
        assert_eq!(view.mode, StartupScriptMode::Path);
        assert_eq!(view.path_buffer, "C:\\init.ps1");
        let mut time = 0.0_f64;
        let mut frame = |view: &mut StartupScriptView, events: Vec<egui::Event>| {
            time += 0.5;
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(900.0, 900.0),
                )),
                time: Some(time),
                events,
                ..Default::default()
            };
            let mut result = (
                StartupScriptAction::None,
                StartupScriptDialogRects::default(),
            );
            let output = ctx.run_ui(input, |ui| {
                result = show_startup_script_dialog(ui.ctx(), view);
            });
            output.drop_without_applying_deltas();
            result
        };
        let click = |view: &mut StartupScriptView,
                     frame: &mut dyn FnMut(
            &mut StartupScriptView,
            Vec<egui::Event>,
        )
            -> (StartupScriptAction, StartupScriptDialogRects),
                     pos: egui::Pos2| {
            frame(view, vec![egui::Event::PointerMoved(pos)]);
            frame(
                view,
                vec![egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::default(),
                }],
            );
            frame(
                view,
                vec![egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::default(),
                }],
            )
            .0
        };
        let (action, rects) = frame(&mut view, Vec::new());
        assert_eq!(action, StartupScriptAction::None);
        assert!(rects.save.width() > 0.0 && rects.clear.width() > 0.0);
        assert!(rects.path_mode.width() > 0.0 && rects.inline_mode.width() > 0.0);
        // Typing into the path field edits that buffer only.
        let (action, _) = frame(&mut view, vec![egui::Event::Text("x".into())]);
        assert_eq!(action, StartupScriptAction::None);
        assert!(view.path_buffer.ends_with('x'), "{}", view.path_buffer);
        assert!(view.body_buffer.is_empty());

        // Switch to direct input: kind radios and the
        // multi-line field appear, typing lands in the body.
        assert_eq!(
            click(&mut view, &mut frame, rects.inline_mode.center()),
            StartupScriptAction::None
        );
        assert_eq!(view.mode, StartupScriptMode::Inline);
        let (_, rects) = frame(&mut view, Vec::new());
        assert!(rects.powershell_kind.width() > 0.0 && rects.batch_kind.width() > 0.0);
        let (action, _) = frame(&mut view, vec![egui::Event::Text("$env:TL_X = '1'".into())]);
        assert_eq!(action, StartupScriptAction::None);
        assert_eq!(view.body_buffer, "$env:TL_X = '1'");
        // Enter in the body field is a newline, never a
        // save, and (via UiInputBlock) never reaches the
        // terminal behind the dialog.
        let (action, _) = frame(
            &mut view,
            vec![egui::Event::Key {
                key: egui::Key::Enter,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::default(),
            }],
        );
        assert_eq!(action, StartupScriptAction::None);
        assert!(
            view.body_buffer.contains('\n'),
            "Enter must insert a newline: {:?}",
            view.body_buffer
        );
        let (action, _) = frame(
            &mut view,
            vec![egui::Event::Text("Set-Location C:\\work".into())],
        );
        assert_eq!(action, StartupScriptAction::None);
        assert!(view.body_buffer.ends_with("Set-Location C:\\work"));
        // The path buffer is untouched by inline typing.
        assert!(view.path_buffer.ends_with('x'), "{}", view.path_buffer);

        // Kind selection is a real radio switch.
        let (_, rects) = frame(&mut view, Vec::new());
        assert_eq!(
            click(&mut view, &mut frame, rects.batch_kind.center()),
            StartupScriptAction::None
        );
        assert_eq!(view.inline_kind, StartupScriptKind::Batch);
        let (_, rects) = frame(&mut view, Vec::new());
        assert_eq!(
            click(&mut view, &mut frame, rects.powershell_kind.center()),
            StartupScriptAction::None
        );
        assert_eq!(view.inline_kind, StartupScriptKind::PowerShell);

        // Only the selected form would be saved.
        assert_eq!(
            view.registration(),
            Ok(StartupScript::Inline {
                kind: StartupScriptKind::PowerShell,
                body: view.body_buffer.clone(),
            })
        );

        // Switching back to path keeps both buffers; the
        // (invalid) path is now what would be validated,
        // so the valid body does not rescue the save.
        let (_, rects) = frame(&mut view, Vec::new());
        assert_eq!(
            click(&mut view, &mut frame, rects.path_mode.center()),
            StartupScriptAction::None
        );
        assert_eq!(view.mode, StartupScriptMode::Path);
        assert!(view.path_buffer.ends_with('x'), "{}", view.path_buffer);
        assert!(view.body_buffer.contains("Set-Location"));
        assert!(view.registration().is_err());

        // Save and clear buttons produce their actions.
        let (_, rects) = frame(&mut view, Vec::new());
        assert_eq!(
            click(&mut view, &mut frame, rects.save.center()),
            StartupScriptAction::Save
        );
        let (_, rects) = frame(&mut view, Vec::new());
        assert_eq!(
            click(&mut view, &mut frame, rects.clear.center()),
            StartupScriptAction::Clear
        );
        // Escape cancels.
        let (action, _) = frame(
            &mut view,
            vec![egui::Event::Key {
                key: egui::Key::Escape,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::default(),
            }],
        );
        assert_eq!(action, StartupScriptAction::Cancel);
    }

    #[test]
    fn startup_script_view_seeding_and_body_validation() {
        // An inline registration opens the dialog in inline
        // mode with kind and body seeded; no registration
        // opens in path mode.
        let inline = StartupScriptView::new(
            "human:a".into(),
            "pwsh".into(),
            Some(StartupScript::Inline {
                kind: StartupScriptKind::Batch,
                body: "set TL_X=1\r\n".into(),
            }),
            None,
        );
        assert_eq!(inline.mode, StartupScriptMode::Inline);
        assert_eq!(inline.inline_kind, StartupScriptKind::Batch);
        assert_eq!(inline.body_buffer, "set TL_X=1\r\n");
        assert!(inline.path_buffer.is_empty());
        assert_eq!(
            inline.registration(),
            Ok(StartupScript::Inline {
                kind: StartupScriptKind::Batch,
                body: "set TL_X=1\r\n".into(),
            })
        );

        let mut empty = StartupScriptView::new("human:a".into(), "pwsh".into(), None, None);
        assert_eq!(empty.mode, StartupScriptMode::Path);
        empty.mode = StartupScriptMode::Inline;
        let message = empty.registration().unwrap_err();
        assert!(message.contains("本文"), "{message}");
        // Oversized bodies are refused with the reason, so
        // the dialog can show it instead of saving.
        empty.body_buffer = "a".repeat(MAX_STARTUP_SCRIPT_BODY_BYTES + 1);
        let message = empty.registration().unwrap_err();
        assert!(message.contains("上限"), "{message}");
    }
}

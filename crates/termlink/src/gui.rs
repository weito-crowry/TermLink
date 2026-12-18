//! TermLink GUI: projects, tabs and terminal sessions.
//!
//! A project groups tabs (R02); each tab is one pwsh session under
//! ConPTY. M2 built the foundation (project/tab skeleton, session
//! management, rendering, key encoding, IME). M3 adds the menu
//! bar, text selection, copy/paste with multi-line confirmation,
//! scrollback display and simple search. Shell integration and
//! history UI are M4, and tab-state persistence arrives with M4.

use std::path::PathBuf;
use std::time::Instant;

use eframe::egui;
use termlink_terminal::paste::{confirmed_paste_bytes, prepare_paste, PasteAction};
use termlink_terminal::session::SessionConfig;
use termlink_terminal::widget;
use termlink_terminal::{encode_key, SelectionType, Session, TermMode, TerminalSize};

struct Tab {
    title: String,
    session: Session,
}

struct Project {
    name: String,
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
    if selftest.is_none() {
        // Start Core on demand (N1). GUI sessions still live in
        // this process until N3; Core presence is what later
        // reconnect and Codex auto-tab work builds on. Failure
        // is non-fatal: the GUI keeps working without Core.
        std::thread::spawn(|| {
            if let Ok(exe) = std::env::current_exe() {
                let data_dir = std::env::var("LOCALAPPDATA")
                    .ok()
                    .filter(|dir| !dir.is_empty())
                    .map(|dir| PathBuf::from(dir).join("TermLink").join("data"));
                termlink_host::ensure_core(
                    &exe,
                    termlink_host::DEFAULT_PIPE_NAME,
                    data_dir.as_deref(),
                );
            }
        });
    }
    let native_options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([960.0, 600.0])
            .with_title("TermLink"),
        ..Default::default()
    };
    eframe::run_native(
        "termlink",
        native_options,
        Box::new(move |cc| {
            let font_loaded = widget::load_japanese_font(&cc.egui_ctx);
            let mut app = App::new(cc.egui_ctx.clone(), selftest.clone());
            app.font_loaded = font_loaded;
            Ok(Box::new(app))
        }),
    )
    .map_err(|e| format!("eframe: {e}"))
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
    next_project_number: usize,
    /// Right-click behaviour (M3 proposal, final specification
    /// pending real-device confirmation): when enabled, right
    /// click pastes, or copies when text is selected. Persisted
    /// settings arrive in M7; this is in-memory for now.
    right_click_paste: bool,
    /// Multi-line paste waiting for confirmation: (text, lines).
    pending_paste: Option<(String, usize)>,
    show_about: bool,
    search_open: bool,
    search_text: String,
    search_last_line: Option<i32>,
    search_status: Option<String>,
    wheel_remainder: f32,
}

impl App {
    fn new(ctx: egui::Context, selftest: Option<PathBuf>) -> App {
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
            next_project_number: 1,
            right_click_paste: true,
            pending_paste: None,
            show_about: false,
            search_open: false,
            search_text: String::new(),
            search_last_line: None,
            search_status: None,
            wheel_remainder: 0.0,
        };
        app.add_project();
        app
    }

    fn spawn_tab(&mut self, cwd: Option<PathBuf>) -> Option<Tab> {
        let ctx = self.ctx.clone();
        let config = SessionConfig {
            cwd,
            env: Vec::new(),
        };
        match Session::spawn(TerminalSize::default(), &config, move || {
            ctx.request_repaint();
        }) {
            Ok(session) => Some(Tab {
                title: "pwsh".to_string(),
                session,
            }),
            Err(e) => {
                self.spawn_error = Some(e);
                None
            }
        }
    }

    fn add_project(&mut self) {
        let cwd = std::env::var_os("USERPROFILE").map(PathBuf::from);
        let name = format!("Project {}", self.next_project_number);
        self.next_project_number += 1;
        let tab = self.spawn_tab(cwd.clone());
        self.projects.push(Project {
            name,
            cwd,
            tabs: tab.into_iter().collect(),
            active_tab: 0,
        });
        self.active_project = self.projects.len() - 1;
    }

    fn add_tab(&mut self) {
        let cwd = self.projects[self.active_project].cwd.clone();
        if let Some(tab) = self.spawn_tab(cwd) {
            let project = &mut self.projects[self.active_project];
            project.tabs.push(tab);
            project.active_tab = project.tabs.len() - 1;
        }
    }

    fn active_session_mut(&mut self) -> Option<&mut Session> {
        let project = self.projects.get_mut(self.active_project)?;
        project
            .tabs
            .get_mut(project.active_tab)
            .map(|tab| &mut tab.session)
    }

    fn close_active_tab(&mut self) {
        let project = &mut self.projects[self.active_project];
        if project.tabs.is_empty() {
            return;
        }
        let index = project.active_tab.min(project.tabs.len() - 1);
        project.tabs.remove(index);
        if project.active_tab >= project.tabs.len() && !project.tabs.is_empty() {
            project.active_tab = project.tabs.len() - 1;
        }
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
            .active_session_mut()
            .and_then(|session| session.selection_text());
        match text {
            Some(text) if !text.is_empty() => {
                ctx.copy_text(text);
                true
            }
            _ => false,
        }
    }

    /// Paste clipboard text into the active session, applying the
    /// bracketed-paste / multi-line confirmation rules.
    fn paste_text(&mut self, text: &str) {
        let bracketed = self
            .active_session_mut()
            .map(|session| session.mode().contains(TermMode::BRACKETED_PASTE))
            .unwrap_or(false);
        match prepare_paste(text, bracketed) {
            PasteAction::Send(bytes) => {
                if let Some(session) = self.active_session_mut() {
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
            .active_session_mut()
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

    fn handle_input(&mut self, ctx: &egui::Context) {
        if self.selftest.is_some() {
            return;
        }
        let events = ctx.input(|input| input.events.clone());
        for event in events {
            match event {
                egui::Event::Text(text) => {
                    if self.search_open {
                        continue;
                    }
                    // During IME composition, commit events are the
                    // source of truth; plain text arrives here.
                    if self.ime_preedit.is_empty() {
                        if let Some(session) = self.active_session_mut() {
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
                    if !self.search_open {
                        if let Some(session) = self.active_session_mut() {
                            session.scroll_bottom();
                            session.clear_selection();
                            session.write_str(&text);
                        }
                    }
                }
                egui::Event::Paste(text) => {
                    if !self.search_open {
                        self.paste_text(&text);
                    }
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
                    if self.search_open {
                        continue;
                    }
                    if let Some(session) = self.active_session_mut() {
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

    /// GUI shortcuts, intercepted before terminal encoding.
    /// Ctrl+C stays SIGINT; copy/paste use Ctrl+Shift+C/V as in
    /// other terminals. Returns true when handled.
    fn handle_shortcut(
        &mut self,
        ctx: &egui::Context,
        key: egui::Key,
        modifiers: egui::Modifiers,
    ) -> bool {
        if modifiers.ctrl && modifiers.shift && !modifiers.alt {
            match key {
                egui::Key::C => {
                    self.copy_selection(ctx);
                    return true;
                }
                egui::Key::V => {
                    self.paste_from_clipboard();
                    return true;
                }
                egui::Key::A => {
                    if let Some(session) = self.active_session_mut() {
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
                _ => {}
            }
        }
        if modifiers.shift && !modifiers.ctrl && !modifiers.alt {
            match key {
                egui::Key::PageUp => {
                    if let Some(session) = self.active_session_mut() {
                        session.scroll_page(true);
                    }
                    return true;
                }
                egui::Key::PageDown => {
                    if let Some(session) = self.active_session_mut() {
                        session.scroll_page(false);
                    }
                    return true;
                }
                egui::Key::Home => {
                    if let Some(session) = self.active_session_mut() {
                        session.scroll_top();
                    }
                    return true;
                }
                egui::Key::End => {
                    if let Some(session) = self.active_session_mut() {
                        session.scroll_bottom();
                    }
                    return true;
                }
                _ => {}
            }
        }
        if self.search_open && key == egui::Key::Escape {
            self.search_open = false;
            return true;
        }
        false
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum MenuAction {
    NewTab,
    AddProject,
    CloseTab,
    Quit,
    Copy,
    Paste,
    SelectAll,
    ClearSelection,
    Search,
    ToggleRightClickPaste,
    NextTab,
    PrevTab,
    NextProject,
    PrevProject,
    ScrollTop,
    ScrollBottom,
    About,
}

impl App {
    fn apply_menu_action(&mut self, ctx: &egui::Context, action: MenuAction) {
        match action {
            MenuAction::NewTab => self.add_tab(),
            MenuAction::AddProject => self.add_project(),
            MenuAction::CloseTab => self.close_active_tab(),
            MenuAction::Quit => ctx.send_viewport_cmd(egui::ViewportCommand::Close),
            MenuAction::Copy => {
                self.copy_selection(ctx);
            }
            MenuAction::Paste => self.paste_from_clipboard(),
            MenuAction::SelectAll => {
                if let Some(session) = self.active_session_mut() {
                    session.select_all();
                }
            }
            MenuAction::ClearSelection => {
                if let Some(session) = self.active_session_mut() {
                    session.clear_selection();
                }
            }
            MenuAction::Search => {
                self.search_open = true;
                self.search_last_line = None;
            }
            MenuAction::ToggleRightClickPaste => {
                self.right_click_paste = !self.right_click_paste;
            }
            MenuAction::NextTab => self.cycle_tab(true),
            MenuAction::PrevTab => self.cycle_tab(false),
            MenuAction::NextProject => self.cycle_project(true),
            MenuAction::PrevProject => self.cycle_project(false),
            MenuAction::ScrollTop => {
                if let Some(session) = self.active_session_mut() {
                    session.scroll_top();
                }
            }
            MenuAction::ScrollBottom => {
                if let Some(session) = self.active_session_mut() {
                    session.scroll_bottom();
                }
            }
            MenuAction::About => self.show_about = true,
        }
    }

    fn menu_bar(&mut self, ui: &mut egui::Ui) {
        let has_selection = self
            .projects
            .get(self.active_project)
            .and_then(|project| project.tabs.get(project.active_tab))
            .map(|tab| tab.session.has_selection())
            .unwrap_or(false);
        let right_click_paste = self.right_click_paste;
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
                    if ui.button("タブを閉じる").clicked() {
                        action = Some(MenuAction::CloseTab);
                        ui.close();
                    }
                    ui.separator();
                    // Settings screen is M7; shown disabled so the
                    // menu shape is stable.
                    ui.add_enabled(false, egui::Button::new("設定（M7）"));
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
        ui.horizontal(|ui| {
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
        if run {
            self.run_search();
        }
        if close {
            self.search_open = false;
        }
    }

    fn dialogs(&mut self, ctx: &egui::Context) {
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
                    if let Some(session) = self.active_session_mut() {
                        session.scroll_bottom();
                        session.write_str(&confirmed_paste_bytes(&text));
                    }
                }
                Some(false) => self.pending_paste = None,
                None => {}
            }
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
    ) {
        if self.selftest.is_some() {
            return;
        }
        let (size, offset) = match self
            .projects
            .get(self.active_project)
            .and_then(|project| project.tabs.get(project.active_tab))
        {
            Some(tab) => (tab.session.size(), tab.session.display_offset()),
            None => return,
        };
        let pointer = response.interact_pointer_pos();
        if response.triple_clicked() {
            if let Some(pos) = pointer {
                let (point, side) = widget::cell_at(pos, rect, cell_w, size, offset);
                if let Some(session) = self.active_session_mut() {
                    session.start_selection(point, side, SelectionType::Lines);
                }
            }
        } else if response.double_clicked() {
            if let Some(pos) = pointer {
                let (point, side) = widget::cell_at(pos, rect, cell_w, size, offset);
                if let Some(session) = self.active_session_mut() {
                    session.start_selection(point, side, SelectionType::Semantic);
                }
            }
        } else if response.drag_started_by(egui::PointerButton::Primary) {
            if let Some(pos) = pointer {
                let (point, side) = widget::cell_at(pos, rect, cell_w, size, offset);
                if let Some(session) = self.active_session_mut() {
                    session.start_selection(point, side, SelectionType::Simple);
                }
            }
        } else if response.dragged_by(egui::PointerButton::Primary) {
            if let Some(pos) = pointer {
                let (point, side) = widget::cell_at(pos, rect, cell_w, size, offset);
                if let Some(session) = self.active_session_mut() {
                    session.update_selection(point, side);
                }
            }
        } else if response.drag_stopped_by(egui::PointerButton::Primary) {
            if let Some(session) = self.active_session_mut() {
                if !session.has_selection() {
                    session.clear_selection();
                }
            }
        } else if response.clicked_by(egui::PointerButton::Primary) {
            if let Some(session) = self.active_session_mut() {
                session.clear_selection();
            }
        }
        if response.clicked_by(egui::PointerButton::Secondary) && self.right_click_paste {
            let has_selection = self
                .active_session_mut()
                .map(|session| session.has_selection())
                .unwrap_or(false);
            if has_selection {
                if self.copy_selection(ctx) {
                    if let Some(session) = self.active_session_mut() {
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
                let lines = (self.wheel_remainder / widget::CELL_HEIGHT).trunc();
                if lines != 0.0 {
                    self.wheel_remainder -= lines * widget::CELL_HEIGHT;
                    if let Some(session) = self.active_session_mut() {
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
        for project in &mut self.projects {
            for tab in &mut project.tabs {
                tab.session.pump();
            }
        }
        self.handle_input(&ctx);
        if self.selftest.is_some() {
            ctx.request_repaint();
            self.step_selftest();
        }

        self.menu_bar(ui);
        self.search_bar(ui);

        // Project bar.
        ui.horizontal(|ui| {
            for index in 0..self.projects.len() {
                let name = self.projects[index].name.clone();
                if ui
                    .selectable_label(self.active_project == index, name)
                    .clicked()
                {
                    self.active_project = index;
                }
            }
            if ui.button("+ Project").clicked() {
                self.add_project();
            }
            if let Some(error) = &self.spawn_error {
                ui.colored_label(egui::Color32::RED, format!("spawn error: {error}"));
            }
        });

        // Tab bar for the active project.
        let mut close_tab: Option<usize> = None;
        ui.horizontal(|ui| {
            let project = &mut self.projects[self.active_project];
            for index in 0..project.tabs.len() {
                let exited = !project.tabs[index].session.is_running();
                let title = if exited {
                    format!("{} (終了)", project.tabs[index].title)
                } else {
                    project.tabs[index].title.clone()
                };
                if ui
                    .selectable_label(project.active_tab == index, title)
                    .clicked()
                {
                    project.active_tab = index;
                }
                if ui.small_button("×").clicked() {
                    close_tab = Some(index);
                }
            }
            if ui.button("+").clicked() {
                self.add_tab();
            }
        });
        if let Some(index) = close_tab {
            let project = &mut self.projects[self.active_project];
            if index < project.tabs.len() {
                // Dropping the tab kills its shell process.
                project.tabs.remove(index);
                if project.active_tab >= project.tabs.len() && !project.tabs.is_empty() {
                    project.active_tab = project.tabs.len() - 1;
                }
            }
        }
        ui.separator();

        let avail = ui.available_size();
        let cell_w = widget::cell_width(ui);
        let size = widget::cells_for_size(avail, cell_w);
        if self.selftest.is_none() {
            for project in &mut self.projects {
                for tab in &mut project.tabs {
                    tab.session.resize(size);
                }
            }
        }
        let (rect, response) = ui.allocate_exact_size(avail, egui::Sense::click_and_drag());
        if response.clicked() {
            ui.ctx()
                .memory_mut(|memory| memory.request_focus(response.id));
        }
        self.terminal_mouse(&ctx, &response, rect, cell_w);
        let project = &self.projects[self.active_project];
        if let Some(tab) = project.tabs.get(project.active_tab) {
            widget::draw_session(ui, rect, &tab.session, &self.ime_preedit, cell_w);
        } else {
            ui.painter_at(rect).text(
                rect.min,
                egui::Align2::LEFT_TOP,
                "タブがありません。+ で新しいタブを開きます。",
                widget::terminal_font(),
                egui::Color32::WHITE,
            );
        }
        self.dialogs(&ctx);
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
    Done,
}

struct SelfTest {
    out_path: PathBuf,
    phase: Phase,
    phase_started: Instant,
    results: Vec<(String, String)>,
    alt_screen_observed: bool,
    flood_started: Option<Instant>,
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
            .map(|tab| tab.session.grid_text().contains(needle))
            .unwrap_or(false)
    }

    fn send(&mut self, text: &str) {
        if let Some(session) = self.active_session_mut() {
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
                    .map(|tab| tab.session.bytes_received() > 0)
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
                            .map(|tab| tab.session.mode().contains(TermMode::ALT_SCREEN))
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
                // Send the key once the ReadKey call is likely active.
                if self.selftest.as_ref().unwrap().timed_out(1) && !self.grid_contains("KEYGOT-x") {
                    self.send("x");
                }
                if self.grid_contains("KEYGOT-x") {
                    self.selftest
                        .as_mut()
                        .unwrap()
                        .record("tui_key_input", true);
                    if let Some(session) = self.active_session_mut() {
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
                        "1..5000 | ForEach-Object { \"flood-line-$_\" }; Write-Output 'FLOOD-DONE'\r",
                    );
                    self.selftest.as_mut().unwrap().goto(Phase::Flood);
                } else if self.selftest.as_ref().unwrap().timed_out(15) {
                    self.selftest
                        .as_mut()
                        .unwrap()
                        .record("resize_100x30", false);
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
                    let mut selection_ok = false;
                    let mut search_ok = false;
                    if let Some(session) = self.active_session_mut() {
                        let history = session.history_size();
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
                    .map(|tab| tab.session.grid_text().contains("SECOND-TAB-MARKER"))
                    .unwrap_or(false);
                if second_ok {
                    let isolated = !self.grid_contains("SECOND-TAB-MARKER");
                    let st = self.selftest.as_mut().unwrap();
                    st.record("second_tab_output", true);
                    st.record("tab_isolation", isolated);
                    st.goto(Phase::Done);
                    self.finish_selftest();
                } else if self.selftest.as_ref().unwrap().timed_out(20) {
                    self.selftest
                        .as_mut()
                        .unwrap()
                        .record("second_tab_output", false);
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

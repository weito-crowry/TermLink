//! TermLink GUI: projects, tabs and terminal sessions (M2).
//!
//! A project groups tabs (R02); each tab is one pwsh session under
//! ConPTY. M2 is the foundation: project/tab skeleton, session
//! management, rendering, key encoding and IME. Selection and
//! scrollback are M3, shell integration and history UI are M4, and
//! tab-state persistence arrives with M4.

use std::path::PathBuf;
use std::time::Instant;

use eframe::egui;
use termlink_terminal::session::SessionConfig;
use termlink_terminal::widget;
use termlink_terminal::{encode_key, Session, TermMode, TerminalSize};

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

    fn handle_input(&mut self, ctx: &egui::Context) {
        if self.selftest.is_some() {
            return;
        }
        let events = ctx.input(|input| input.events.clone());
        for event in events {
            match event {
                egui::Event::Text(text) => {
                    // During IME composition, commit events are the
                    // source of truth; plain text arrives here.
                    if self.ime_preedit.is_empty() {
                        if let Some(session) = self.active_session_mut() {
                            session.write_str(&text);
                        }
                    }
                }
                egui::Event::Ime(egui::ImeEvent::Preedit { text, .. }) => {
                    self.ime_preedit = text;
                }
                egui::Event::Ime(egui::ImeEvent::Commit(text)) => {
                    self.ime_preedit.clear();
                    if let Some(session) = self.active_session_mut() {
                        session.write_str(&text);
                    }
                }
                egui::Event::Paste(text) => {
                    if let Some(session) = self.active_session_mut() {
                        let bracketed = session.mode().contains(TermMode::BRACKETED_PASTE);
                        if bracketed {
                            session.write_str(&format!("\x1b[200~{text}\x1b[201~"));
                        } else {
                            session.write_str(&text);
                        }
                    }
                }
                egui::Event::Key {
                    key,
                    pressed: true,
                    modifiers,
                    ..
                } => {
                    if let Some(session) = self.active_session_mut() {
                        let app_cursor = session.mode().contains(TermMode::APP_CURSOR);
                        if let Some(sequence) = encode_key(key, modifiers, app_cursor) {
                            session.write_str(&sequence);
                        }
                    }
                }
                _ => {}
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
        let (rect, response) = ui.allocate_exact_size(avail, egui::Sense::click());
        if response.clicked() {
            ui.ctx()
                .memory_mut(|memory| memory.request_focus(response.id));
        }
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
    }
}

// ---------------------------------------------------------------------------
// Selftest: automated M2 verification (TUI display, resize, keys,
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

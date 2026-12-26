//! One terminal session: ConPTY + pwsh + alacritty_terminal grid.
//!
//! Based on the T-01 prototype measurements. Two findings are load
//! bearing:
//!
//! - ConPTY starts by querying the cursor position (ESC[6n) and does
//!   not render child output until the terminal replies, so
//!   `Event::PtyWrite` replies must be written back to the PTY.
//!   Discarding them (VoidListener) leaves an empty grid.
//! - Through ConPTY the alternate screen is handled inside conhost;
//!   the client only receives diff rendering and cannot observe
//!   ALT_SCREEN mode. Rendering must therefore not depend on
//!   detecting alternate-screen entry or exit.

use std::ffi::OsString;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::mpsc::{channel, Receiver, Sender};

use alacritty_terminal::event::{Event, EventListener};
use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::grid::Scroll;
use alacritty_terminal::index::{Column, Line, Point, Side};
use alacritty_terminal::selection::{Selection, SelectionType};
use alacritty_terminal::term::cell::Flags;
use alacritty_terminal::term::{Term, TermMode};
use alacritty_terminal::vte::ansi::Processor;
use portable_pty::{native_pty_system, Child, CommandBuilder, MasterPty, PtySize};

use crate::TerminalSize;

impl Dimensions for TerminalSize {
    fn total_lines(&self) -> usize {
        self.rows as usize
    }
    fn screen_lines(&self) -> usize {
        self.rows as usize
    }
    fn columns(&self) -> usize {
        self.columns as usize
    }
}

/// Forwards terminal-generated replies (Device Attributes, cursor
/// position reports, ...) back to the PTY.
#[derive(Clone)]
#[doc(hidden)]
pub struct PtyWriteListener {
    tx: Sender<String>,
}

impl EventListener for PtyWriteListener {
    fn send_event(&self, event: Event) {
        if let Event::PtyWrite(text) = event {
            let _ = self.tx.send(text);
        }
    }
}

/// How to start a session's shell.
#[derive(Debug, Clone, Default)]
pub struct SessionConfig {
    /// Working directory for the shell. `None` inherits ours.
    pub cwd: Option<PathBuf>,
    /// Extra environment variables for the shell.
    pub env: Vec<(String, String)>,
    /// Restored per-tab environment diff (2026-12-26):
    /// variables to set on top of the parent environment,
    /// empty values included, and variables to remove so
    /// they start undefined. Applied before `env`, so
    /// TermLink's own variables always win. Only the
    /// restarting tab's own diff is passed; a new tab or
    /// another project never sees it.
    pub restore_env: Vec<(String, String)>,
    pub remove_env: Vec<String>,
    /// Shell integration script dot-sourced at spawn (M4
    /// history capture). Loaded only inside this session; the
    /// user's profile is never modified.
    pub init_script: Option<PathBuf>,
}

/// Build the child environment from the parent process
/// environment plus explicit overrides.
///
/// portable-pty's `CommandBuilder` base environment re-reads
/// the registry User/Machine environment on Windows and merges
/// it over the parent process environment. That resurrects
/// variables Windows deliberately did not propagate (a user
/// variable registered with an empty value is absent from
/// ordinary process environment blocks, yet came back as an
/// empty string inside TermLink shells) and reverts values the
/// parent process changed. Clearing the base and replaying the
/// parent environment keeps the three states exact: undefined
/// stays undefined, an explicit empty value stays empty, and
/// a defined value is carried unchanged. Explicit overrides
/// (TERM, TERMLINK_*) are applied last; name matching is
/// case-insensitive on Windows, as the OS requires.
fn apply_environment(
    cmd: &mut CommandBuilder,
    parent: Vec<(OsString, OsString)>,
    remove: &[String],
    restore: &[(String, String)],
    explicit: &[(String, String)],
) {
    cmd.env_clear();
    for (key, value) in parent {
        // A restored removal deletes the variable outright:
        // undefined, not empty. Matching is case-insensitive
        // (Windows environment names are), and per-drive
        // hidden variables (`=C:`) are never removal targets
        // because the diff only carries ordinary names.
        if remove
            .iter()
            .any(|name| name.eq_ignore_ascii_case(&key.to_string_lossy()))
        {
            continue;
        }
        cmd.env(key, value);
    }
    for (key, value) in restore {
        cmd.env(key, value);
    }
    for (key, value) in explicit {
        cmd.env(key, value);
    }
}

/// The current process environment, exactly as inherited.
/// `std::env::vars_os` reads the process environment block on
/// Windows, including hidden per-drive variables (`=C:`) and
/// empty values, matching ordinary process creation.
fn parent_environment() -> Vec<(OsString, OsString)> {
    std::env::vars_os().collect()
}

/// A live terminal session. Dropping it kills the shell process so
/// closing a tab never leaves a child behind.
pub struct Session {
    term: Term<PtyWriteListener>,
    processor: Processor,
    writer: Box<dyn Write + Send>,
    master: Box<dyn MasterPty + Send>,
    child: Box<dyn Child + Send + Sync>,
    rx: Receiver<Vec<u8>>,
    pty_write_rx: Receiver<String>,
    size: TerminalSize,
    bytes_received: u64,
}

impl Session {
    /// Spawn pwsh under ConPTY at the given size.
    ///
    /// `on_output` is called from the reader thread whenever output
    /// arrives; the GUI passes a repaint request.
    pub fn spawn(
        size: TerminalSize,
        config: &SessionConfig,
        on_output: impl Fn() + Send + 'static,
    ) -> Result<Session, String> {
        let pty_system = native_pty_system();
        let pair = pty_system
            .openpty(PtySize {
                rows: size.rows,
                cols: size.columns,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|e| format!("openpty: {e}"))?;

        let mut cmd = CommandBuilder::new("pwsh.exe");
        cmd.args(["-NoLogo"]);
        if let Some(init_script) = &config.init_script {
            // Single-quoted PowerShell path; embedded single
            // quotes are doubled. -NoExit keeps the interactive
            // session after dot-sourcing.
            let escaped = init_script.to_string_lossy().replace('\'', "''");
            cmd.args(["-NoExit", "-Command", &format!(". '{escaped}'")]);
        }
        if let Some(cwd) = &config.cwd {
            cmd.cwd(cwd);
        }
        let mut explicit = vec![("TERM".to_string(), "xterm-256color".to_string())];
        explicit.extend(config.env.iter().cloned());
        apply_environment(
            &mut cmd,
            parent_environment(),
            &config.remove_env,
            &config.restore_env,
            &explicit,
        );
        let child = pair
            .slave
            .spawn_command(cmd)
            .map_err(|e| format!("spawn pwsh: {e}"))?;
        drop(pair.slave);

        let mut reader = pair
            .master
            .try_clone_reader()
            .map_err(|e| format!("clone reader: {e}"))?;
        let writer = pair
            .master
            .take_writer()
            .map_err(|e| format!("take writer: {e}"))?;

        let (tx, rx) = channel::<Vec<u8>>();
        std::thread::spawn(move || {
            let mut buf = [0u8; 16384];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        if tx.send(buf[..n].to_vec()).is_err() {
                            break;
                        }
                        on_output();
                    }
                    Err(_) => break,
                }
            }
        });

        let (pty_write_tx, pty_write_rx) = channel::<String>();
        let term = Term::new(
            crate::terminal_config(),
            &size,
            PtyWriteListener { tx: pty_write_tx },
        );
        Ok(Session {
            term,
            processor: Processor::new(),
            writer,
            master: pair.master,
            child,
            rx,
            pty_write_rx,
            size,
            bytes_received: 0,
        })
    }

    /// Drain pending PTY output into the grid. Returns bytes consumed.
    pub fn pump(&mut self) -> usize {
        self.pump_observed(&mut |_| {})
    }

    /// Like `pump`, but each raw chunk is also handed to
    /// `observer` before grid processing. Core uses this to keep
    /// its authoritative VT state and sequence-numbered diffs
    /// (design v2.1 section 5.4) while this session keeps owning
    /// the ConPTY and answering terminal queries.
    /// Bounded per call so a flooding command cannot starve the
    /// caller; remaining output is consumed on the next call.
    pub fn pump_observed(&mut self, observer: &mut dyn FnMut(&[u8])) -> usize {
        const MAX_BYTES_PER_PUMP: usize = 1 << 20;
        let mut total = 0;
        while total < MAX_BYTES_PER_PUMP {
            match self.rx.try_recv() {
                Ok(chunk) => {
                    total += chunk.len();
                    self.bytes_received += chunk.len() as u64;
                    observer(&chunk);
                    self.processor.advance(&mut self.term, &chunk);
                }
                Err(_) => break,
            }
        }
        while let Ok(reply) = self.pty_write_rx.try_recv() {
            let _ = self.writer.write_all(reply.as_bytes());
            let _ = self.writer.flush();
        }
        total
    }

    /// Send input bytes to the shell.
    pub fn write_str(&mut self, text: &str) {
        self.write_bytes(text.as_bytes());
    }

    /// Send raw input bytes to the shell (Core stdin injection).
    pub fn write_bytes(&mut self, bytes: &[u8]) {
        let _ = self.writer.write_all(bytes);
        let _ = self.writer.flush();
    }

    /// Shell process id, for Job Object containment by the owner.
    pub fn child_pid(&self) -> Option<u32> {
        self.child.process_id()
    }

    /// Resize the PTY and the grid together.
    pub fn resize(&mut self, size: TerminalSize) {
        if size == self.size {
            return;
        }
        self.size = size;
        let _ = self.master.resize(PtySize {
            rows: size.rows,
            cols: size.columns,
            pixel_width: 0,
            pixel_height: 0,
        });
        self.term.resize(size);
    }

    pub fn size(&self) -> TerminalSize {
        self.size
    }

    pub fn term(&self) -> &Term<PtyWriteListener> {
        &self.term
    }

    pub fn term_mut(&mut self) -> &mut Term<PtyWriteListener> {
        &mut self.term
    }

    /// Lines of scrollback history currently held.
    pub fn history_size(&self) -> usize {
        self.term.grid().history_size()
    }

    /// How far the view is scrolled up from the bottom (0 = live).
    pub fn display_offset(&self) -> usize {
        self.term.grid().display_offset()
    }

    /// Scroll the view by `delta` lines (positive = up into
    /// history). Returns the new display offset.
    pub fn scroll_lines(&mut self, delta: i32) -> usize {
        self.term.scroll_display(Scroll::Delta(delta));
        self.display_offset()
    }

    pub fn scroll_page(&mut self, up: bool) -> usize {
        self.term
            .scroll_display(if up { Scroll::PageUp } else { Scroll::PageDown });
        self.display_offset()
    }

    pub fn scroll_top(&mut self) -> usize {
        self.term.scroll_display(Scroll::Top);
        self.display_offset()
    }

    pub fn scroll_bottom(&mut self) {
        self.term.scroll_display(Scroll::Bottom);
    }

    /// Start a selection at a grid point. `ty` is Simple for drag,
    /// Semantic for double-click (word), Lines for triple-click.
    pub fn start_selection(&mut self, point: Point, side: Side, ty: SelectionType) {
        self.term.selection = Some(Selection::new(ty, point, side));
    }

    pub fn update_selection(&mut self, point: Point, side: Side) {
        if let Some(selection) = &mut self.term.selection {
            selection.update(point, side);
        }
    }

    pub fn clear_selection(&mut self) {
        self.term.selection = None;
    }

    pub fn has_selection(&self) -> bool {
        self.term
            .selection
            .as_ref()
            .map(|selection| !selection.is_empty())
            .unwrap_or(false)
    }

    /// Selected text, with wrapped lines rejoined and wide
    /// characters intact. `None` when nothing is selected.
    pub fn selection_text(&self) -> Option<String> {
        self.term.selection_to_string()
    }

    /// Select the whole scrollback plus screen.
    pub fn select_all(&mut self) {
        let top = Point::new(Line(-(self.history_size() as i32)), Column(0));
        let bottom = Point::new(
            Line(self.size.rows.saturating_sub(1) as i32),
            Column(self.size.columns.saturating_sub(1) as usize),
        );
        let mut selection = Selection::new(SelectionType::Simple, top, Side::Left);
        selection.update(bottom, Side::Right);
        self.term.selection = Some(selection);
    }

    /// Find `needle` in scrollback + screen, searching upward
    /// from `before` (exclusive) when given. On a hit, scrolls
    /// the line into view, selects the match, and returns its
    /// grid line. Case-insensitive for ASCII.
    pub fn search(&mut self, needle: &str, before: Option<i32>) -> Option<i32> {
        let hit = search_grid(&self.term, needle, before)?;
        let (line, start_col, end_col) = hit;
        // Bring the line into view: display_offset such that the
        // line is visible, ideally near the top third.
        let rows = self.size.rows as i32;
        let target_offset = (-line + rows / 3).clamp(0, self.history_size() as i32);
        let delta = target_offset - self.display_offset() as i32;
        if delta != 0 {
            self.scroll_lines(delta);
        }
        let start = Point::new(Line(line), Column(start_col));
        let end = Point::new(Line(line), Column(end_col));
        let mut selection = Selection::new(SelectionType::Simple, start, Side::Left);
        selection.update(end, Side::Right);
        self.term.selection = Some(selection);
        Some(line)
    }

    /// Current terminal modes (application cursor, bracketed paste...).
    /// Note ALT_SCREEN is not observable through ConPTY.
    pub fn mode(&self) -> TermMode {
        *self.term.mode()
    }

    pub fn bytes_received(&self) -> u64 {
        self.bytes_received
    }

    /// Exit code once the shell has finished, if it has.
    pub fn exit_code(&mut self) -> Option<u32> {
        match self.child.try_wait() {
            Ok(Some(status)) => Some(status.exit_code()),
            _ => None,
        }
    }

    pub fn is_running(&mut self) -> bool {
        self.exit_code().is_none()
    }

    /// Visible grid lines as text (wide-character spacers skipped).
    pub fn grid_lines(&self) -> Vec<String> {
        grid_lines(&self.term, self.size)
    }

    /// Scrollback plus visible screen as text lines, trailing
    /// blank lines trimmed: what a restarted tab inherits.
    /// Memory-only; attributes are not carried.
    pub fn restore_lines(&self) -> Vec<String> {
        let grid = self.term.grid();
        let history = grid.history_size() as i32;
        let rows = grid.screen_lines() as i32;
        let columns = grid.columns();
        let mut lines = Vec::new();
        for row in -history..rows {
            let mut line = String::new();
            for col in 0..columns {
                let cell = &grid[Line(row)][Column(col)];
                if cell
                    .flags
                    .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
                {
                    continue;
                }
                line.push(if cell.c.is_control() && cell.c != '\t' {
                    ' '
                } else {
                    cell.c
                });
            }
            lines.push(line.trim_end().to_string());
        }
        while lines.last().is_some_and(|line| line.is_empty()) {
            lines.pop();
        }
        if lines.len() > 2000 {
            lines.drain(..lines.len() - 2000);
        }
        lines
    }

    /// Seed this fresh session's grid with the previous
    /// session's lines plus a separator (local-fallback
    /// restart). Call before the first pump so the restored
    /// screen precedes the new shell's output.
    pub fn seed_restored(&mut self, lines: &[String]) {
        if lines.iter().all(|line| line.is_empty()) {
            return;
        }
        let mut text = lines.join("\r\n");
        text.push_str("\r\n── ここから再開（上の画面は前回セッションの復元）──\r\n");
        self.processor.advance(&mut self.term, text.as_bytes());
    }

    pub fn grid_text(&self) -> String {
        self.grid_lines().join("\n")
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.child.kill();
    }
}

/// Extract visible lines from a grid, honouring the scrollback
/// display offset. Shared with tests and the selftest.
pub fn grid_lines<T>(term: &Term<T>, size: TerminalSize) -> Vec<String> {
    let grid = term.grid();
    let offset = grid.display_offset() as i32;
    let mut lines = Vec::with_capacity(size.rows as usize);
    for row in 0..size.rows as usize {
        let mut line = String::new();
        for col in 0..size.columns as usize {
            let cell = &grid[Line(row as i32 - offset)][Column(col)];
            if cell
                .flags
                .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
            {
                continue;
            }
            line.push(cell.c);
        }
        lines.push(line.trim_end().to_string());
    }
    lines
}

/// Search a grid (history + screen) for `needle`, upward from
/// `before` (exclusive) or from the bottom when `None`. Returns
/// (line, start_column, end_column) in grid coordinates. Column
/// mapping accounts for wide characters occupying two cells.
pub fn search_grid<T>(
    term: &Term<T>,
    needle: &str,
    before: Option<i32>,
) -> Option<(i32, usize, usize)> {
    if needle.is_empty() {
        return None;
    }
    let grid = term.grid();
    let history = grid.history_size() as i32;
    let rows = grid.screen_lines() as i32;
    let columns = grid.columns();
    let needle_lower = needle.to_lowercase();
    let top = -history;
    let bottom = rows - 1;
    let start_line = before.map(|line| line - 1).unwrap_or(bottom);
    let mut line = start_line.min(bottom);
    // Two passes: upward from the start, then wrap to the bottom.
    for pass in 0..2 {
        let (from, to) = if pass == 0 {
            (line, top)
        } else {
            (bottom, start_line + 1)
        };
        let mut current = from;
        while current >= to {
            // Build the line text with a char-index -> column map.
            let mut text = String::new();
            let mut col_of_char: Vec<usize> = Vec::new();
            for col in 0..columns {
                let cell = &grid[Line(current)][Column(col)];
                if cell
                    .flags
                    .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
                {
                    continue;
                }
                col_of_char.push(col);
                text.push(cell.c);
            }
            let haystack = text.to_lowercase();
            if let Some(byte_pos) = haystack.find(&needle_lower) {
                let char_pos = haystack[..byte_pos].chars().count();
                let char_len = needle.chars().count();
                if char_pos + char_len <= col_of_char.len() && char_len > 0 {
                    let start_col = col_of_char[char_pos];
                    let end_col = col_of_char[char_pos + char_len - 1];
                    return Some((current, start_col, end_col));
                }
            }
            current -= 1;
        }
        line = bottom;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use alacritty_terminal::event::VoidListener;
    use alacritty_terminal::vte::ansi::Processor;

    fn term_with(lines: &[&str]) -> Term<VoidListener> {
        let size = TerminalSize {
            columns: 40,
            rows: 5,
        };
        let mut term = Term::new(crate::terminal_config(), &size, VoidListener);
        let mut processor: Processor = Processor::new();
        for line in lines {
            processor.advance(&mut term, format!("{line}\r\n").as_bytes());
        }
        term
    }

    #[test]
    fn search_finds_in_scrollback_and_wraps() {
        let mut lines: Vec<String> = (0..20).map(|i| format!("line-{i}")).collect();
        lines[3] = "needle-here".to_string();
        let refs: Vec<&str> = lines.iter().map(|s| s.as_str()).collect();
        let term = term_with(&refs);
        assert!(term.grid().history_size() > 0);
        let hit = search_grid(&term, "NEEDLE", None).expect("hit");
        assert_eq!(term.grid()[Line(hit.0)][Column(hit.1)].c, 'n');
        // Searching above the hit wraps around to the same hit.
        let wrapped = search_grid(&term, "needle", Some(hit.0)).expect("wrap");
        assert_eq!(wrapped.0, hit.0);
        assert!(search_grid(&term, "absent", None).is_none());
        assert!(search_grid(&term, "", None).is_none());
    }

    #[test]
    fn search_columns_account_for_wide_characters() {
        let term = term_with(&["日本語abc"]);
        let hit = search_grid(&term, "abc", None).expect("hit");
        // Three wide chars occupy columns 0..6, so 'a' is column 6.
        assert_eq!(hit.1, 6);
        assert_eq!(hit.2, 8);
    }

    fn built_command(parent: Vec<(&str, &str)>, explicit: Vec<(&str, &str)>) -> CommandBuilder {
        built_command_restore(parent, Vec::new(), Vec::new(), explicit)
    }

    fn built_command_restore(
        parent: Vec<(&str, &str)>,
        remove: Vec<&str>,
        restore: Vec<(&str, &str)>,
        explicit: Vec<(&str, &str)>,
    ) -> CommandBuilder {
        let mut cmd = CommandBuilder::new("pwsh.exe");
        let parent = parent
            .into_iter()
            .map(|(key, value)| (OsString::from(key), OsString::from(value)))
            .collect();
        let remove = remove
            .into_iter()
            .map(|name| name.to_string())
            .collect::<Vec<_>>();
        let restore = restore
            .into_iter()
            .map(|(key, value)| (key.to_string(), value.to_string()))
            .collect::<Vec<_>>();
        let explicit = explicit
            .into_iter()
            .map(|(key, value)| (key.to_string(), value.to_string()))
            .collect::<Vec<_>>();
        apply_environment(&mut cmd, parent, &remove, &restore, &explicit);
        cmd
    }

    #[test]
    fn environment_undefined_stays_undefined() {
        // ENV-01 / ENV-08: a variable absent from the parent
        // must not be generated, even as an empty string. The
        // registry is not consulted, so a variable registered
        // empty for the user stays absent here.
        let cmd = built_command(vec![("PATH", "C:\\bin")], vec![]);
        assert!(cmd.get_env("TERMLINK_ENV_TEST_ABSENT").is_none());
        assert!(cmd.get_env("CONTROL_PLANE_TUNNEL_ID").is_none());
    }

    #[test]
    fn environment_empty_and_defined_are_preserved() {
        // ENV-02 / ENV-03 / ENV-05.
        let cmd = built_command(
            vec![
                ("TERMLINK_ENV_TEST_EMPTY", ""),
                ("TERMLINK_ENV_TEST_VALUE", "hello"),
            ],
            vec![("TERMLINK_ENV_TEST_EXPLICIT_EMPTY", "")],
        );
        assert_eq!(
            cmd.get_env("TERMLINK_ENV_TEST_EMPTY"),
            Some(std::ffi::OsStr::new(""))
        );
        assert_eq!(
            cmd.get_env("TERMLINK_ENV_TEST_VALUE"),
            Some(std::ffi::OsStr::new("hello"))
        );
        assert_eq!(
            cmd.get_env("TERMLINK_ENV_TEST_EXPLICIT_EMPTY"),
            Some(std::ffi::OsStr::new(""))
        );
    }

    #[test]
    fn environment_explicit_override_wins_case_insensitively() {
        // ENV-06 (explicit override) / ENV-12.
        let cmd = built_command(
            vec![("Termlink_Env_Test_Override", "parent")],
            vec![("TERMLINK_ENV_TEST_OVERRIDE", "explicit")],
        );
        assert_eq!(
            cmd.get_env("termlink_env_test_override"),
            Some(std::ffi::OsStr::new("explicit"))
        );
        let matches = cmd
            .iter_full_env_as_str()
            .filter(|(key, _)| key.eq_ignore_ascii_case("TERMLINK_ENV_TEST_OVERRIDE"))
            .count();
        assert_eq!(matches, 1);
    }
    #[test]
    fn environment_restore_diff_applies_three_states() {
        // Tab restart restore: a removed variable starts
        // undefined (not empty), an emptied one starts empty,
        // added/changed take the recorded value, and
        // TermLink's explicit variables still win over the
        // restored diff. Name matching is case-insensitive.
        let cmd = built_command_restore(
            vec![
                ("TL_REMOVED", "parent"),
                ("TL_EMPTIED", "parent"),
                ("TL_CHANGED", "parent"),
                ("TL_KEPT", "parent"),
                ("Termlink_Tab_Id", "parent"),
            ],
            vec!["tl_removed"],
            vec![
                ("TL_EMPTIED", ""),
                ("TL_CHANGED", "restored"),
                ("TL_ADDED", "new"),
                ("TERMLINK_TAB_ID", "restored-should-lose"),
            ],
            vec![("TERMLINK_TAB_ID", "human:tab")],
        );
        assert!(cmd.get_env("TL_REMOVED").is_none());
        assert_eq!(cmd.get_env("TL_EMPTIED"), Some(std::ffi::OsStr::new("")));
        assert_eq!(
            cmd.get_env("TL_CHANGED"),
            Some(std::ffi::OsStr::new("restored"))
        );
        assert_eq!(cmd.get_env("TL_ADDED"), Some(std::ffi::OsStr::new("new")));
        assert_eq!(cmd.get_env("TL_KEPT"), Some(std::ffi::OsStr::new("parent")));
        assert_eq!(
            cmd.get_env("TERMLINK_TAB_ID"),
            Some(std::ffi::OsStr::new("human:tab"))
        );
    }
}

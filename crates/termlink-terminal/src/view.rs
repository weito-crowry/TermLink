//! Remote session mirror: a grid fed by Core chunk events and
//! snapshot restoration (design v2.1 section 5.4, N3).
//!
//! The GUI does not own Core sessions; it renders this mirror.
//! Chunks carry sequence numbers so duplicates after a snapshot
//! are dropped and gaps are explicit instead of silently
//! producing a wrong screen.

use alacritty_terminal::event::VoidListener;
use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::grid::Scroll;
use alacritty_terminal::index::{Column, Line, Point, Side};
use alacritty_terminal::selection::{Selection, SelectionType};
use alacritty_terminal::term::{Term, TermMode};
use alacritty_terminal::vte::ansi::Processor;

use crate::session::{grid_lines, search_grid};
use crate::TerminalSize;

pub struct ViewSession {
    term: Term<VoidListener>,
    processor: Processor,
    size: TerminalSize,
    bytes_received: u64,
    last_seq: u64,
    pending_tail: Vec<u8>,
    gap: bool,
}

impl ViewSession {
    pub fn new(size: TerminalSize) -> ViewSession {
        ViewSession {
            term: Term::new(crate::terminal_config(), &size, VoidListener),
            processor: Processor::new(),
            size,
            bytes_received: 0,
            last_seq: 0,
            pending_tail: Vec::new(),
            gap: false,
        }
    }

    /// Restore from snapshot text lines (history lines followed
    /// by screen lines). Attributes are not reconstructed; the
    /// following chunk diffs render with full fidelity again.
    /// `pending_tail` is prepended to the first chunk after the
    /// snapshot, per experiment X3.
    pub fn restore(
        &mut self,
        lines: &[String],
        seq: u64,
        pending_tail: Vec<u8>,
        cursor_line: i32,
        cursor_column: usize,
    ) {
        self.term = Term::new(crate::terminal_config(), &self.size, VoidListener);
        self.processor = Processor::new();
        // Join without a trailing newline: a final CRLF scrolls
        // the restored screen up one row, leaving the content
        // one row above where the cursor is placed below.
        let text = lines.join("\r\n");
        self.processor.advance(&mut self.term, text.as_bytes());
        // Place the cursor where the snapshot had it (screen
        // coordinates, 1-based for CSI).
        let row = (cursor_line + 1).clamp(1, self.size.rows as i32);
        let col = (cursor_column + 1).clamp(1, self.size.columns as usize);
        let sequence = format!("\x1b[{row};{col}H");
        self.processor.advance(&mut self.term, sequence.as_bytes());
        self.last_seq = seq;
        self.pending_tail = pending_tail;
        self.gap = false;
    }

    /// Feed one sequence-numbered chunk. Returns false when the
    /// chunk was already included in the snapshot (duplicate).
    pub fn feed_chunk(&mut self, seq: u64, data: &[u8]) -> bool {
        if seq <= self.last_seq {
            return false;
        }
        if self.last_seq > 0 && seq > self.last_seq + 1 {
            self.gap = true;
        }
        self.last_seq = seq;
        self.feed_bytes(data);
        true
    }

    pub fn feed_bytes(&mut self, data: &[u8]) {
        let mut bytes = std::mem::take(&mut self.pending_tail);
        bytes.extend_from_slice(data);
        self.bytes_received += bytes.len() as u64;
        self.processor.advance(&mut self.term, &bytes);
    }

    pub fn feed_text(&mut self, text: &str) {
        self.feed_bytes(text.as_bytes());
    }

    pub fn last_seq(&self) -> u64 {
        self.last_seq
    }

    pub fn has_gap(&self) -> bool {
        self.gap
    }

    pub fn mark_gap(&mut self) {
        self.gap = true;
    }

    pub fn resize(&mut self, size: TerminalSize) {
        if size == self.size {
            return;
        }
        self.size = size;
        self.term.resize(size);
    }

    pub fn size(&self) -> TerminalSize {
        self.size
    }

    pub fn term(&self) -> &Term<VoidListener> {
        &self.term
    }

    pub fn history_size(&self) -> usize {
        self.term.grid().history_size()
    }

    pub fn display_offset(&self) -> usize {
        self.term.grid().display_offset()
    }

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

    pub fn selection_text(&self) -> Option<String> {
        self.term.selection_to_string()
    }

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

    pub fn search(&mut self, needle: &str, before: Option<i32>) -> Option<i32> {
        let hit = search_grid(&self.term, needle, before)?;
        let (line, start_col, end_col) = hit;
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

    pub fn mode(&self) -> TermMode {
        *self.term.mode()
    }

    pub fn bytes_received(&self) -> u64 {
        self.bytes_received
    }

    pub fn grid_lines(&self) -> Vec<String> {
        grid_lines(&self.term, self.size)
    }

    /// Current cursor position as (line, column), screen
    /// coordinates. Used by tests and diagnostics.
    pub fn cursor_point(&self) -> (i32, usize) {
        let point = self.term.grid().cursor.point;
        (point.line.0, point.column.0)
    }

    pub fn grid_text(&self) -> String {
        self.grid_lines().join("\n")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn view() -> ViewSession {
        ViewSession::new(TerminalSize {
            columns: 40,
            rows: 10,
        })
    }

    #[test]
    fn chunk_dedupe_and_gap() {
        let mut view = view();
        assert!(view.feed_chunk(1, b"one\r\n"));
        assert!(!view.feed_chunk(1, b"one\r\n"));
        assert!(view.feed_chunk(3, b"three\r\n"));
        assert!(view.has_gap());
        assert_eq!(view.last_seq(), 3);
        assert!(view.grid_text().contains("three"));
    }

    #[test]
    fn restore_places_cursor_on_prompt_line() {
        // History lines plus a full screen whose last line is
        // the prompt: content and cursor must agree after
        // restore (regression: trailing CRLF shifted content).
        let mut view = view(); // 40x10
        let mut lines: Vec<String> = (0..5).map(|i| format!("history-{i}")).collect();
        for i in 0..9 {
            lines.push(format!("screen-{i}"));
        }
        lines.push("PS C:\\> input".to_string());
        view.restore(&lines, 5, Vec::new(), 9, 12);
        assert_eq!(view.cursor_point(), (9, 12));
        let grid = view.grid_lines();
        assert_eq!(grid[9].trim_end(), "PS C:\\> input", "{grid:?}");
        assert_eq!(grid[0].trim_end(), "screen-0", "{grid:?}");
    }

    #[test]
    fn restore_then_diff_with_pending_tail() {
        let mut view = view();
        let lines = vec!["history-line".to_string(), "screen-line".to_string()];
        // Pending tail is the first byte of a split Japanese char.
        let text = "日本語";
        view.restore(&lines, 5, text.as_bytes()[..1].to_vec(), 1, 0);
        assert!(view.grid_text().contains("screen-line"));
        assert!(!view.feed_chunk(5, b"duplicate"));
        assert!(view.feed_chunk(6, &text.as_bytes()[1..]));
        assert!(view.grid_text().contains("日本語"), "{}", view.grid_text());
    }
}

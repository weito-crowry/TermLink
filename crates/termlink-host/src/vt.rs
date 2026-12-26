//! VT state held by Core for one session (design v2.1 section 5.4,
//! experiment X3).
//!
//! Reconnect restoration uses the bundle X3 measured at diff 0:
//! main-screen cache captured at alternate-screen entry, current
//! grid snapshot, pending tail (incomplete UTF-8 / escape bytes at
//! the stream end) and sequence-numbered chunk diffs. Raw byte
//! ring replay alone was measured insufficient (diff 24), so it is
//! never used as the restoration base.
//!
//! `alacritty_terminal` cannot expose the inactive (main) grid
//! while the alternate screen is active, so this module watches
//! the byte stream for alternate-screen enter/exit sequences and
//! caches the main grid before feeding an enter sequence. A chunk
//! may contain several transitions; feeding is segmented at each
//! transition so none is missed.

use std::collections::VecDeque;
use std::sync::mpsc::{channel, Receiver, Sender};

use alacritty_terminal::event::{Event, EventListener};
use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::index::{Column, Line};
use alacritty_terminal::term::cell::Flags;
use alacritty_terminal::term::{Term, TermMode};
use alacritty_terminal::vte::ansi::{Color, Processor};

use termlink_core::json::{base64_decode, base64_encode};
use termlink_terminal::TerminalSize;

/// Chunk ring capacity per session, in bytes. Diffs older than the
/// ring are reported as an explicit gap plus a resync snapshot.
pub const CHUNK_RING_BYTES: usize = 256 * 1024;
/// History lines included in one snapshot at most.
pub const SNAPSHOT_HISTORY_LINES: usize = 2000;

#[derive(Clone)]
struct ReplyListener {
    tx: Sender<String>,
}

impl EventListener for ReplyListener {
    fn send_event(&self, event: Event) {
        // Terminal queries (DSR cursor position and friends) must be
        // answered even while no GUI is attached, or pwsh stalls
        // before its prompt (X3 finding). Replies are queued for
        // the session owner to write back to the child.
        if let Event::PtyWrite(text) = event {
            let _ = self.tx.send(text);
        }
    }
}

/// One run of cells sharing attributes, for compact snapshots.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CellRun {
    pub start: usize,
    pub len: usize,
    pub fg: String,
    pub bg: String,
    pub flags: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotLine {
    pub text: String,
    pub runs: Vec<CellRun>,
}

/// A captured grid: history lines followed by screen lines.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GridSnapshot {
    pub columns: u16,
    pub rows: u16,
    pub history_lines: usize,
    pub cursor_line: i32,
    pub cursor_column: usize,
    pub lines: Vec<SnapshotLine>,
}

/// Everything a reconnecting GUI needs to restore one session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotBundle {
    /// Sequence number of the last chunk included in this bundle.
    pub seq: u64,
    pub alt_screen: bool,
    /// Main grid captured at alternate-screen entry; present only
    /// while the alternate screen is active.
    pub main: Option<GridSnapshot>,
    pub current: GridSnapshot,
    /// Incomplete trailing bytes (partial UTF-8 or escape). The
    /// receiver prepends these to the first diff chunk.
    pub pending_tail: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Chunk {
    pub seq: u64,
    pub stream: String,
    pub data: Vec<u8>,
}

/// A requested diff range fell out of the ring.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Gap {
    pub requested: u64,
    pub oldest: u64,
    pub current: u64,
}

fn color_token(color: Color) -> String {
    match color {
        Color::Named(named) => format!("n{}", named as u32),
        Color::Indexed(index) => format!("i{index}"),
        Color::Spec(rgb) => format!("r{},{},{}", rgb.r, rgb.g, rgb.b),
    }
}

fn capture_grid<T>(term: &Term<T>, size: TerminalSize) -> GridSnapshot {
    let grid = term.grid();
    let history = grid.history_size().min(SNAPSHOT_HISTORY_LINES);
    let rows = size.rows as usize;
    let columns = size.columns as usize;
    let mut lines = Vec::with_capacity(history + rows);
    for line_index in (-(history as i32))..(rows as i32) {
        let mut text = String::new();
        let mut runs: Vec<CellRun> = Vec::new();
        for col in 0..columns {
            let cell = &grid[Line(line_index)][Column(col)];
            if !cell
                .flags
                .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
            {
                text.push(cell.c);
            }
            let fg = color_token(cell.fg);
            let bg = color_token(cell.bg);
            let flags = cell.flags.bits() as u32;
            match runs.last_mut() {
                Some(run) if run.fg == fg && run.bg == bg && run.flags == flags => {
                    run.len += 1;
                }
                _ => runs.push(CellRun {
                    start: col,
                    len: 1,
                    fg,
                    bg,
                    flags,
                }),
            }
        }
        lines.push(SnapshotLine {
            text: text.trim_end().to_string(),
            runs,
        });
    }
    let cursor = grid.cursor.point;
    GridSnapshot {
        columns: size.columns,
        rows: size.rows,
        history_lines: history,
        cursor_line: cursor.line.0,
        cursor_column: cursor.column.0,
        lines,
    }
}

/// Alternate-screen enter/exit sequences recognised in the stream.
/// DECSET/DECRST 47, 1047 and 1049 (the last also saves cursor
/// and clears). Returns (offset, length, entering).
fn find_alt_transition(bytes: &[u8]) -> Option<(usize, usize, bool)> {
    let mut index = 0;
    while index + 2 < bytes.len() {
        if bytes[index] == 0x1b && bytes[index + 1] == b'[' && bytes[index + 2] == b'?' {
            let mut end = index + 3;
            while end < bytes.len() && (bytes[end].is_ascii_digit() || bytes[end] == b';') {
                end += 1;
            }
            if end < bytes.len() && (bytes[end] == b'h' || bytes[end] == b'l') {
                let params = &bytes[index + 3..end];
                let touches_alt = params
                    .split(|byte| *byte == b';')
                    .any(|param| param == b"47" || param == b"1047" || param == b"1049");
                if touches_alt {
                    return Some((index, end + 1 - index, bytes[end] == b'h'));
                }
                index = end + 1;
                continue;
            }
        }
        index += 1;
    }
    None
}

/// Length of the incomplete trailing sequence: a partial UTF-8
/// character or an unterminated escape sequence at the end.
fn pending_tail_len(bytes: &[u8]) -> usize {
    // Incomplete escape sequence at the end.
    if let Some(esc) = bytes.iter().rposition(|byte| *byte == 0x1b) {
        let tail = &bytes[esc..];
        if tail.len() == 1 {
            return 1;
        }
        if tail[1] == b'[' {
            let complete = tail[2..].iter().any(|byte| (0x40..=0x7e).contains(byte));
            if !complete {
                return tail.len();
            }
        } else if tail[1] == b']' {
            let terminated =
                tail.windows(2).any(|pair| pair == [0x1b, b'\\']) || tail.contains(&0x07);
            if !terminated {
                return tail.len();
            }
        }
    }
    // Incomplete UTF-8 character at the end.
    let mut back = 1;
    while back <= 4 && back <= bytes.len() {
        let byte = bytes[bytes.len() - back];
        if byte < 0x80 {
            return 0;
        }
        if byte >= 0xc0 {
            let width = if byte >= 0xf0 {
                4
            } else if byte >= 0xe0 {
                3
            } else {
                2
            };
            return if width > back { back } else { 0 };
        }
        back += 1;
    }
    0
}

/// Authoritative VT state for one session, owned by Core.
pub struct VtState {
    term: Term<ReplyListener>,
    processor: Processor,
    reply_rx: Receiver<String>,
    size: TerminalSize,
    seq: u64,
    ring: VecDeque<Chunk>,
    ring_bytes: usize,
    main_cache: Option<GridSnapshot>,
    tail: Vec<u8>,
}

impl VtState {
    pub fn new(size: TerminalSize) -> VtState {
        let (tx, reply_rx) = channel::<String>();
        let term = Term::new(
            termlink_terminal::terminal_config(),
            &size,
            ReplyListener { tx },
        );
        VtState {
            term,
            processor: Processor::new(),
            reply_rx,
            size,
            seq: 0,
            ring: VecDeque::new(),
            ring_bytes: 0,
            main_cache: None,
            tail: Vec::new(),
        }
    }

    pub fn seq(&self) -> u64 {
        self.seq
    }

    pub fn size(&self) -> TerminalSize {
        self.size
    }

    pub fn alt_screen(&self) -> bool {
        self.term.mode().contains(TermMode::ALT_SCREEN)
    }

    /// Feed one output chunk. Returns its sequence number.
    /// Segmentation at alternate-screen transitions keeps the
    /// main-screen cache correct even when a chunk enters and
    /// leaves the alternate screen several times.
    pub fn feed(&mut self, stream: &str, data: &[u8]) -> u64 {
        self.seq += 1;
        let seq = self.seq;
        self.ring_bytes += data.len();
        self.ring.push_back(Chunk {
            seq,
            stream: stream.to_string(),
            data: data.to_vec(),
        });
        while self.ring_bytes > CHUNK_RING_BYTES {
            match self.ring.pop_front() {
                Some(old) => self.ring_bytes -= old.data.len(),
                None => break,
            }
        }

        let mut rest = data;
        loop {
            match find_alt_transition(rest) {
                Some((offset, length, entering)) => {
                    if offset > 0 {
                        self.processor.advance(&mut self.term, &rest[..offset]);
                    }
                    if entering && !self.alt_screen() {
                        self.main_cache = Some(capture_grid(&self.term, self.size));
                    }
                    self.processor
                        .advance(&mut self.term, &rest[offset..offset + length]);
                    if !entering && !self.alt_screen() {
                        self.main_cache = None;
                    }
                    rest = &rest[offset + length..];
                }
                None => {
                    if !rest.is_empty() {
                        self.processor.advance(&mut self.term, rest);
                    }
                    break;
                }
            }
        }

        // Track the incomplete trailing bytes across chunk borders.
        let mut joined = std::mem::take(&mut self.tail);
        joined.extend_from_slice(data);
        let keep = pending_tail_len(&joined);
        self.tail = joined[joined.len() - keep..].to_vec();
        seq
    }

    pub fn resize(&mut self, size: TerminalSize) {
        if size == self.size {
            return;
        }
        self.size = size;
        self.term.resize(size);
        if let Some(main) = &mut self.main_cache {
            main.columns = size.columns;
            main.rows = size.rows;
        }
    }

    /// Terminal query replies (DSR etc.) waiting to be written
    /// back to the child process.
    pub fn drain_replies(&mut self) -> Vec<String> {
        let mut replies = Vec::new();
        while let Ok(reply) = self.reply_rx.try_recv() {
            replies.push(reply);
        }
        replies
    }

    pub fn snapshot(&self) -> SnapshotBundle {
        SnapshotBundle {
            seq: self.seq,
            alt_screen: self.alt_screen(),
            main: if self.alt_screen() {
                self.main_cache.clone()
            } else {
                None
            },
            current: capture_grid(&self.term, self.size),
            pending_tail: self.tail.clone(),
        }
    }

    /// Chunks with sequence numbers greater than `after_seq`.
    /// A range that fell out of the ring is an explicit gap; the
    /// caller resyncs from a fresh snapshot instead of guessing.
    pub fn diff_since(&self, after_seq: u64) -> Result<Vec<Chunk>, Gap> {
        if after_seq >= self.seq {
            return Ok(Vec::new());
        }
        let oldest = self
            .ring
            .front()
            .map(|chunk| chunk.seq)
            .unwrap_or(self.seq + 1);
        if after_seq + 1 < oldest {
            return Err(Gap {
                requested: after_seq + 1,
                oldest,
                current: self.seq,
            });
        }
        Ok(self
            .ring
            .iter()
            .filter(|chunk| chunk.seq > after_seq)
            .cloned()
            .collect())
    }

    /// Text lines of the screen a restarted tab should inherit:
    /// scrollback plus visible screen, trailing blank lines
    /// trimmed. While the alternate screen is active the cached
    /// main screen wins, so a TUI that died mid-screen does not
    /// replace the shell screen the user left. Attributes are
    /// not carried (same limit as snapshot restore); this is
    /// memory-only and never persisted.
    pub fn restore_lines(&self) -> Vec<String> {
        let bundle = self.snapshot();
        let grid = match &bundle.main {
            Some(main) if bundle.alt_screen => main,
            _ => &bundle.current,
        };
        let mut lines: Vec<String> = grid
            .lines
            .iter()
            .map(|line| {
                line.text
                    .chars()
                    .map(|ch| {
                        if ch.is_control() && ch != '\t' {
                            ' '
                        } else {
                            ch
                        }
                    })
                    .collect::<String>()
                    .trim_end()
                    .to_string()
            })
            .collect();
        while lines.last().is_some_and(|line| line.is_empty()) {
            lines.pop();
        }
        if lines.len() > SNAPSHOT_HISTORY_LINES {
            lines.drain(..lines.len() - SNAPSHOT_HISTORY_LINES);
        }
        lines
    }

    /// Seed a fresh session's screen with the previous
    /// session's lines plus a separator, so a restarted tab
    /// shows its past screen above the new prompt and the
    /// restored part scrolls into scrollback (selectable and
    /// copyable like ordinary output). No-op for empty lines.
    pub fn seed_restored(&mut self, lines: &[String]) {
        if lines.iter().all(|line| line.is_empty()) {
            return;
        }
        let mut text = lines.join("\r\n");
        text.push_str("\r\n── ここから再開（上の画面は前回セッションの復元）──\r\n");
        self.feed("stdout", text.as_bytes());
        let _ = self.drain_replies();
    }

    pub fn grid_text(&self) -> String {
        let snapshot = capture_grid(&self.term, self.size);
        snapshot
            .lines
            .iter()
            .map(|line| line.text.as_str())
            .collect::<Vec<_>>()
            .join("\n")
    }
}

impl GridSnapshot {
    fn write_text(&self, out: &mut String) {
        out.push_str(&format!(
            "grid {} {} {} {} {}\n",
            self.columns, self.rows, self.history_lines, self.cursor_line, self.cursor_column
        ));
        for line in &self.lines {
            let runs = line
                .runs
                .iter()
                .map(|run| {
                    format!(
                        "{}:{}:{}:{}:{}",
                        run.start, run.len, run.fg, run.bg, run.flags
                    )
                })
                .collect::<Vec<_>>()
                .join(";");
            out.push_str(&format!(
                "line {} {}\n",
                base64_encode(line.text.as_bytes()),
                if runs.is_empty() {
                    "-".to_string()
                } else {
                    runs
                }
            ));
        }
    }

    fn read_text(lines: &mut std::iter::Peekable<std::str::Lines<'_>>) -> Option<GridSnapshot> {
        let header = lines.next()?;
        let fields: Vec<&str> = header.split_whitespace().collect();
        if fields.len() != 6 || fields[0] != "grid" {
            return None;
        }
        let columns: u16 = fields[1].parse().ok()?;
        let rows: u16 = fields[2].parse().ok()?;
        let history_lines: usize = fields[3].parse().ok()?;
        let cursor_line: i32 = fields[4].parse().ok()?;
        let cursor_column: usize = fields[5].parse().ok()?;
        let mut snapshot_lines = Vec::with_capacity(history_lines + rows as usize);
        for _ in 0..(history_lines + rows as usize) {
            let line = lines.next()?;
            let mut parts = line.splitn(3, ' ');
            if parts.next()? != "line" {
                return None;
            }
            let text = String::from_utf8(base64_decode(parts.next()?)?).ok()?;
            let runs_text = parts.next()?;
            let mut runs = Vec::new();
            if runs_text != "-" {
                for run_text in runs_text.split(';') {
                    let fields: Vec<&str> = run_text.split(':').collect();
                    if fields.len() != 5 {
                        return None;
                    }
                    runs.push(CellRun {
                        start: fields[0].parse().ok()?,
                        len: fields[1].parse().ok()?,
                        fg: fields[2].to_string(),
                        bg: fields[3].to_string(),
                        flags: fields[4].parse().ok()?,
                    });
                }
            }
            snapshot_lines.push(SnapshotLine { text, runs });
        }
        Some(GridSnapshot {
            columns,
            rows,
            history_lines,
            cursor_line,
            cursor_column,
            lines: snapshot_lines,
        })
    }
}

impl SnapshotBundle {
    /// Line-based text form carried inside one protocol frame.
    /// Kept dependency-free like the rest of the record formats.
    pub fn to_text(&self) -> String {
        let mut out = String::from("bundle v1\n");
        out.push_str(&format!(
            "meta {} {} {}\n",
            self.seq,
            if self.alt_screen { 1 } else { 0 },
            if self.pending_tail.is_empty() {
                "-".to_string()
            } else {
                base64_encode(&self.pending_tail)
            }
        ));
        if let Some(main) = &self.main {
            out.push_str("main\n");
            main.write_text(&mut out);
        }
        out.push_str("current\n");
        self.current.write_text(&mut out);
        out
    }

    pub fn from_text(text: &str) -> Option<SnapshotBundle> {
        let mut lines = text.lines().peekable();
        if lines.next()? != "bundle v1" {
            return None;
        }
        let meta = lines.next()?;
        let fields: Vec<&str> = meta.split_whitespace().collect();
        if fields.len() != 4 || fields[0] != "meta" {
            return None;
        }
        let seq: u64 = fields[1].parse().ok()?;
        let alt_screen = fields[2] == "1";
        let pending_tail = if fields[3] == "-" {
            Vec::new()
        } else {
            base64_decode(fields[3])?
        };
        let main = if lines.peek() == Some(&"main") {
            lines.next();
            Some(GridSnapshot::read_text(&mut lines)?)
        } else {
            None
        };
        if lines.next()? != "current" {
            return None;
        }
        let current = GridSnapshot::read_text(&mut lines)?;
        Some(SnapshotBundle {
            seq,
            alt_screen,
            main,
            current,
            pending_tail,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state() -> VtState {
        VtState::new(TerminalSize {
            columns: 40,
            rows: 10,
        })
    }

    #[test]
    fn alt_screen_bundle_keeps_main_cache() {
        let mut vt = state();
        vt.feed("stdout", b"main-marker\r\n");
        vt.feed("stdout", b"\x1b[?1049h\x1b[Halt-marker");
        let bundle = vt.snapshot();
        assert!(bundle.alt_screen);
        let main = bundle.main.expect("main cache");
        assert!(main
            .lines
            .iter()
            .any(|line| line.text.contains("main-marker")));
        assert!(bundle
            .current
            .lines
            .iter()
            .any(|line| line.text.contains("alt-marker")));
        vt.feed("stdout", b"\x1b[?1049l");
        let bundle = vt.snapshot();
        assert!(!bundle.alt_screen);
        assert!(bundle.main.is_none());
        assert!(bundle
            .current
            .lines
            .iter()
            .any(|line| line.text.contains("main-marker")));
    }

    #[test]
    fn multiple_transitions_in_one_chunk() {
        let mut vt = state();
        vt.feed(
            "stdout",
            b"first\r\n\x1b[?1049halt1\x1b[?1049lsecond\r\n\x1b[?1049halt2",
        );
        let bundle = vt.snapshot();
        assert!(bundle.alt_screen);
        let main = bundle.main.expect("main cache");
        assert!(main.lines.iter().any(|line| line.text.contains("second")));
        assert!(bundle
            .current
            .lines
            .iter()
            .any(|line| line.text.contains("alt2")));
    }

    #[test]
    fn pending_tail_tracks_split_utf8_and_escape() {
        let mut vt = state();
        let text = "日本語";
        let bytes = text.as_bytes();
        vt.feed("stdout", &bytes[..4]); // first char + 1 byte of second
        assert_eq!(vt.snapshot().pending_tail, bytes[3..4].to_vec());
        vt.feed("stdout", &bytes[4..]);
        assert!(vt.snapshot().pending_tail.is_empty());
        vt.feed("stdout", b"\x1b[?104");
        assert_eq!(vt.snapshot().pending_tail, b"\x1b[?104".to_vec());
    }

    #[test]
    fn diff_since_reports_gap() {
        let mut vt = state();
        let big = vec![b'x'; CHUNK_RING_BYTES];
        vt.feed("stdout", &big);
        vt.feed("stdout", b"after");
        assert!(vt.diff_since(0).is_err());
        let diff = vt.diff_since(1).unwrap();
        assert_eq!(diff.len(), 1);
        assert_eq!(diff[0].data, b"after".to_vec());
        assert!(vt.diff_since(2).unwrap().is_empty());
    }

    #[test]
    fn bundle_text_round_trips() {
        let mut vt = state();
        vt.feed("stdout", "履歴テスト\r\n".as_bytes());
        vt.feed("stdout", b"\x1b[?1049h\x1b[31mred\x1b[0m");
        let bundle = vt.snapshot();
        let restored = SnapshotBundle::from_text(&bundle.to_text()).expect("parse");
        assert_eq!(restored, bundle);
    }

    #[test]
    fn seed_restored_keeps_previous_screen_above_separator() {
        let mut old = state();
        for i in 0..15 {
            old.feed("stdout", format!("line-{i}\r\n").as_bytes());
        }
        let lines = old.restore_lines();
        assert!(lines.iter().any(|line| line.contains("line-0")));
        assert!(lines.iter().any(|line| line.contains("line-14")));
        assert!(lines.last().is_some_and(|line| !line.is_empty()));

        let mut new = state();
        new.seed_restored(&lines);
        new.feed("stdout", b"PS C:\\> ");
        let text = new.grid_text();
        assert!(text.contains("ここから再開"), "{text}");
        assert!(text.contains("PS C:"), "{text}");
        // Restored lines survive in the snapshot history too.
        let bundle = new.snapshot();
        assert!(bundle
            .current
            .lines
            .iter()
            .any(|line| line.text.contains("line-0")));
    }

    #[test]
    fn restore_lines_prefers_main_screen_over_alt() {
        let mut vt = state();
        vt.feed("stdout", b"shell-marker\r\n");
        vt.feed("stdout", b"\x1b[?1049h\x1b[Htui-marker");
        let lines = vt.restore_lines();
        assert!(lines.iter().any(|line| line.contains("shell-marker")));
        assert!(!lines.iter().any(|line| line.contains("tui-marker")));
    }

    #[test]
    fn seed_restored_empty_is_noop() {
        let mut vt = state();
        vt.seed_restored(&[]);
        vt.seed_restored(&[String::new(), String::new()]);
        assert_eq!(vt.seq(), 0);
    }

    #[test]
    fn dsr_query_produces_reply() {
        let mut vt = state();
        vt.feed("stdout", b"\x1b[6n");
        let replies = vt.drain_replies();
        assert_eq!(replies.len(), 1);
        assert!(replies[0].contains('R'), "{:?}", replies);
    }
}

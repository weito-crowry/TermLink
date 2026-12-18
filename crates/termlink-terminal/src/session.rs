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

use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::mpsc::{channel, Receiver, Sender};

use alacritty_terminal::event::{Event, EventListener};
use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::index::{Column, Line};
use alacritty_terminal::term::cell::Flags;
use alacritty_terminal::term::{Config, Term, TermMode};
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
        cmd.env("TERM", "xterm-256color");
        if let Some(cwd) = &config.cwd {
            cmd.cwd(cwd);
        }
        for (key, value) in &config.env {
            cmd.env(key, value);
        }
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
            Config::default(),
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
    /// Bounded per call so a flooding command cannot starve the UI;
    /// remaining output is consumed on the next frame.
    pub fn pump(&mut self) -> usize {
        const MAX_BYTES_PER_PUMP: usize = 1 << 20;
        let mut total = 0;
        while total < MAX_BYTES_PER_PUMP {
            match self.rx.try_recv() {
                Ok(chunk) => {
                    total += chunk.len();
                    self.bytes_received += chunk.len() as u64;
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
        let _ = self.writer.write_all(text.as_bytes());
        let _ = self.writer.flush();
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

    pub fn grid_text(&self) -> String {
        self.grid_lines().join("\n")
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.child.kill();
    }
}

/// Extract visible lines from a grid. Shared with tests.
pub fn grid_lines<T>(term: &Term<T>, size: TerminalSize) -> Vec<String> {
    let grid = term.grid();
    let mut lines = Vec::with_capacity(size.rows as usize);
    for row in 0..size.rows as usize {
        let mut line = String::new();
        for col in 0..size.columns as usize {
            let cell = &grid[Line(row as i32)][Column(col)];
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

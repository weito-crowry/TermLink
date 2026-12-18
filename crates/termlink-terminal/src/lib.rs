//! TermLink terminal widget.
//!
//! The GUI is Rust + egui (glow renderer) with `alacritty_terminal`
//! as the terminal engine and `portable-pty` (ConPTY) for sessions.
//! That combination was measured in the T-01 prototype: fast startup,
//! low memory, and Japanese IME input confirmed on real hardware.
//!
//! M2 builds the foundation: session management, grid rendering,
//! key encoding, font fallback and IME integration. M3 adds
//! selection, copy/paste (bracketed paste, multi-line
//! confirmation), scrollback display and simple search. Shell
//! integration and history UI are M4.

pub mod keys;
pub mod paste;
pub mod session;
pub mod view;
pub mod widget;

pub use alacritty_terminal::index::{Point, Side};
pub use alacritty_terminal::selection::SelectionType;
pub use alacritty_terminal::term::TermMode;
pub use keys::encode_key;
pub use session::{Session, SessionConfig};
pub use view::ViewSession;

/// Terminal session dimensions, in character cells.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TerminalSize {
    pub columns: u16,
    pub rows: u16,
}

impl Default for TerminalSize {
    fn default() -> Self {
        TerminalSize {
            columns: 80,
            rows: 24,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alacritty_terminal::event::VoidListener;
    use alacritty_terminal::term::{Config, Term, TermMode};
    use alacritty_terminal::vte::ansi::Processor;

    #[test]
    fn default_size_is_80x24() {
        assert_eq!(
            TerminalSize::default(),
            TerminalSize {
                columns: 80,
                rows: 24
            }
        );
    }

    fn feed(term: &mut Term<VoidListener>, processor: &mut Processor, bytes: &[u8]) {
        processor.advance(term, bytes);
    }

    /// The engine itself handles the alternate screen correctly when
    /// fed VT directly. Through ConPTY the mode is not observable
    /// (conhost handles it internally and sends diff rendering), so
    /// the GUI must not depend on detecting it; the M2 selftest
    /// verifies the ConPTY path end to end.
    #[test]
    fn alternate_screen_enter_exit_restores_grid() {
        let size = TerminalSize {
            columns: 40,
            rows: 10,
        };
        let mut term = Term::new(Config::default(), &size, VoidListener);
        let mut processor = Processor::new();
        feed(&mut term, &mut processor, b"main-screen-marker\r\n");
        feed(
            &mut term,
            &mut processor,
            b"\x1b[?1049h\x1b[Halt-screen-marker",
        );
        assert!(term.mode().contains(TermMode::ALT_SCREEN));
        let alt = session::grid_lines(&term, size).join("\n");
        assert!(alt.contains("alt-screen-marker"), "{alt}");
        assert!(!alt.contains("main-screen-marker"), "{alt}");
        feed(&mut term, &mut processor, b"\x1b[?1049l");
        assert!(!term.mode().contains(TermMode::ALT_SCREEN));
        let restored = session::grid_lines(&term, size).join("\n");
        assert!(restored.contains("main-screen-marker"), "{restored}");
    }

    #[test]
    fn japanese_wide_characters_land_in_grid() {
        let size = TerminalSize {
            columns: 40,
            rows: 10,
        };
        let mut term = Term::new(Config::default(), &size, VoidListener);
        let mut processor = Processor::new();
        feed(&mut term, &mut processor, "日本語テスト\r\n".as_bytes());
        let text = session::grid_lines(&term, size).join("\n");
        assert!(text.contains("日本語テスト"), "{text}");
    }

    #[test]
    fn resize_keeps_content() {
        let size = TerminalSize {
            columns: 40,
            rows: 10,
        };
        let mut term = Term::new(Config::default(), &size, VoidListener);
        let mut processor = Processor::new();
        feed(&mut term, &mut processor, b"resize-marker\r\n");
        term.resize(TerminalSize {
            columns: 100,
            rows: 30,
        });
        let text = session::grid_lines(
            &term,
            TerminalSize {
                columns: 100,
                rows: 30,
            },
        )
        .join("\n");
        assert!(text.contains("resize-marker"), "{text}");
    }
}

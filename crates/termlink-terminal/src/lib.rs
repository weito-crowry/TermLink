//! TermLink terminal widget.
//!
//! The GUI is Rust + egui (glow renderer) with `alacritty_terminal`
//! as the terminal engine and `portable-pty` (ConPTY) for sessions.
//! That combination was measured in the T-01 prototype: fast startup,
//! low memory, and Japanese IME input confirmed on real hardware.
//!
//! M0 only establishes the crate boundary. The widget itself arrives
//! in M2, including the early TUI display check from the design
//! review (alternate screen, restore, resize and key input).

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
}

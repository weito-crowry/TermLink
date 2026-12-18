//! Keyboard encoding: egui key events to terminal byte sequences.
//!
//! Plain text and IME commits arrive as text events and are sent
//! as-is; this module covers the keys that need escape sequences.
//! The kitty keyboard protocol is out of MVP scope.

use eframe::egui::{Key, Modifiers};

/// xterm modifier parameter: 1 + shift(1) + alt(2) + ctrl(4).
fn modifier_param(m: Modifiers) -> u8 {
    1 + u8::from(m.shift) + 2 * u8::from(m.alt) + 4 * u8::from(m.ctrl)
}

fn csi_letter(letter: char, m: Modifiers, app_cursor: bool) -> String {
    if m.shift || m.alt || m.ctrl {
        format!("\x1b[1;{}{letter}", modifier_param(m))
    } else if app_cursor {
        format!("\x1bO{letter}")
    } else {
        format!("\x1b[{letter}")
    }
}

fn csi_tilde(code: u8, m: Modifiers) -> String {
    if m.shift || m.alt || m.ctrl {
        format!("\x1b[{code};{}~", modifier_param(m))
    } else {
        format!("\x1b[{code}~")
    }
}

/// Encode a key press. Returns `None` for keys the text/IME event
/// path already covers, or that have no terminal meaning.
pub fn encode_key(key: Key, modifiers: Modifiers, app_cursor: bool) -> Option<String> {
    // Alt+letter sends ESC prefix (meta). egui does not emit a text
    // event for these, so they are encoded here.
    if modifiers.alt && !modifiers.ctrl {
        if let Some(letter) = key_letter(key) {
            let ch = if modifiers.shift {
                letter.to_ascii_uppercase()
            } else {
                letter
            };
            return Some(format!("\x1b{ch}"));
        }
    }
    if modifiers.ctrl && !modifiers.alt {
        if let Some(letter) = key_letter(key) {
            return Some(((letter as u8 - b'a' + 1) as char).to_string());
        }
        match key {
            Key::Space => return Some("\x00".into()),
            Key::OpenBracket => return Some("\x1b".into()),
            Key::Backslash => return Some("\x1c".into()),
            Key::CloseBracket => return Some("\x1d".into()),
            // Other keys (arrows, Delete, ...) fall through to the
            // modifier-aware encoding below.
            _ => {}
        }
    }
    Some(match key {
        Key::Enter => "\r".into(),
        Key::Backspace => "\x7f".into(),
        Key::Tab if modifiers.shift => "\x1b[Z".into(),
        Key::Tab => "\t".into(),
        Key::Escape => "\x1b".into(),
        Key::ArrowUp => csi_letter('A', modifiers, app_cursor),
        Key::ArrowDown => csi_letter('B', modifiers, app_cursor),
        Key::ArrowRight => csi_letter('C', modifiers, app_cursor),
        Key::ArrowLeft => csi_letter('D', modifiers, app_cursor),
        Key::Home => csi_letter('H', modifiers, app_cursor),
        Key::End => csi_letter('F', modifiers, app_cursor),
        Key::PageUp => csi_tilde(5, modifiers),
        Key::PageDown => csi_tilde(6, modifiers),
        Key::Delete => csi_tilde(3, modifiers),
        Key::Insert => csi_tilde(2, modifiers),
        Key::F1 => "\x1bOP".into(),
        Key::F2 => "\x1bOQ".into(),
        Key::F3 => "\x1bOR".into(),
        Key::F4 => "\x1bOS".into(),
        Key::F5 => csi_tilde(15, modifiers),
        Key::F6 => csi_tilde(17, modifiers),
        Key::F7 => csi_tilde(18, modifiers),
        Key::F8 => csi_tilde(19, modifiers),
        Key::F9 => csi_tilde(20, modifiers),
        Key::F10 => csi_tilde(21, modifiers),
        Key::F11 => csi_tilde(23, modifiers),
        Key::F12 => csi_tilde(24, modifiers),
        _ => return None,
    })
}

fn key_letter(key: Key) -> Option<char> {
    Some(match key {
        Key::A => 'a',
        Key::B => 'b',
        Key::C => 'c',
        Key::D => 'd',
        Key::E => 'e',
        Key::F => 'f',
        Key::G => 'g',
        Key::H => 'h',
        Key::I => 'i',
        Key::J => 'j',
        Key::K => 'k',
        Key::L => 'l',
        Key::M => 'm',
        Key::N => 'n',
        Key::O => 'o',
        Key::P => 'p',
        Key::Q => 'q',
        Key::R => 'r',
        Key::S => 's',
        Key::T => 't',
        Key::U => 'u',
        Key::V => 'v',
        Key::W => 'w',
        Key::X => 'x',
        Key::Y => 'y',
        Key::Z => 'z',
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mods(ctrl: bool, shift: bool, alt: bool) -> Modifiers {
        Modifiers {
            ctrl,
            shift,
            alt,
            ..Default::default()
        }
    }

    #[test]
    fn basic_keys() {
        let none = Modifiers::default();
        assert_eq!(encode_key(Key::Enter, none, false).unwrap(), "\r");
        assert_eq!(encode_key(Key::Backspace, none, false).unwrap(), "\x7f");
        assert_eq!(encode_key(Key::Tab, none, false).unwrap(), "\t");
        assert_eq!(
            encode_key(Key::Tab, mods(false, true, false), false).unwrap(),
            "\x1b[Z"
        );
        assert_eq!(encode_key(Key::Escape, none, false).unwrap(), "\x1b");
    }

    #[test]
    fn arrows_follow_app_cursor_and_modifiers() {
        let none = Modifiers::default();
        assert_eq!(encode_key(Key::ArrowUp, none, false).unwrap(), "\x1b[A");
        assert_eq!(encode_key(Key::ArrowUp, none, true).unwrap(), "\x1bOA");
        assert_eq!(
            encode_key(Key::ArrowRight, mods(true, false, false), false).unwrap(),
            "\x1b[1;5C"
        );
        assert_eq!(
            encode_key(Key::ArrowLeft, mods(false, true, false), true).unwrap(),
            "\x1b[1;2D"
        );
    }

    #[test]
    fn ctrl_and_alt_letters() {
        assert_eq!(
            encode_key(Key::C, mods(true, false, false), false).unwrap(),
            "\x03"
        );
        assert_eq!(
            encode_key(Key::A, mods(true, false, false), false).unwrap(),
            "\x01"
        );
        assert_eq!(
            encode_key(Key::B, mods(false, false, true), false).unwrap(),
            "\x1bb"
        );
        assert_eq!(
            encode_key(Key::B, mods(false, true, true), false).unwrap(),
            "\x1bB"
        );
    }

    #[test]
    fn function_and_editing_keys() {
        let none = Modifiers::default();
        assert_eq!(encode_key(Key::F1, none, false).unwrap(), "\x1bOP");
        assert_eq!(encode_key(Key::F5, none, false).unwrap(), "\x1b[15~");
        assert_eq!(encode_key(Key::Delete, none, false).unwrap(), "\x1b[3~");
        assert_eq!(
            encode_key(Key::Delete, mods(true, false, false), false).unwrap(),
            "\x1b[3;5~"
        );
        assert_eq!(encode_key(Key::Home, none, false).unwrap(), "\x1b[H");
        assert_eq!(encode_key(Key::End, none, true).unwrap(), "\x1bOF");
    }

    #[test]
    fn plain_letters_are_left_to_text_events() {
        assert_eq!(encode_key(Key::A, Modifiers::default(), false), None);
        assert_eq!(encode_key(Key::Num1, Modifiers::default(), false), None);
    }
}

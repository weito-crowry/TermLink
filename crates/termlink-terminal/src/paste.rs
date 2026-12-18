//! Paste preparation: bracketed paste and multi-line safety.
//!
//! Pasting into a shell is dangerous when the text contains
//! newlines: without bracketed paste each newline acts as Enter
//! and runs a command immediately. The rule (M3, right-click
//! specification proposal) is:
//!
//! - If the shell enabled bracketed paste, wrap the text and send
//!   it without confirmation; the shell inserts it as one edit
//!   buffer and nothing runs until the user presses Enter.
//! - Otherwise, multi-line text (including a trailing newline)
//!   needs explicit confirmation before sending.
//! - Single-line text is sent as-is.
//!
//! Escape sequences that would terminate bracketed paste early
//! are stripped so clipboard content cannot break out of the
//! bracketed region.

/// What to do with clipboard text being pasted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PasteAction {
    /// Send these bytes to the shell now.
    Send(String),
    /// Ask the user first; `lines` is the line count for display.
    Confirm { text: String, lines: usize },
}

/// Prepare clipboard `text` for pasting. `bracketed` is whether
/// the shell currently has bracketed paste mode enabled.
pub fn prepare_paste(text: &str, bracketed: bool) -> PasteAction {
    let sanitized = sanitize(text);
    if bracketed {
        return PasteAction::Send(format!("\x1b[200~{sanitized}\x1b[201~"));
    }
    if is_multi_line(&sanitized) {
        let lines = sanitized.matches('\n').count() + sanitized.matches('\r').count() + 1;
        return PasteAction::Confirm {
            text: sanitized,
            lines,
        };
    }
    PasteAction::Send(sanitized)
}

/// Bytes to send after the user confirmed a multi-line paste.
/// Newlines become carriage returns, which is what Enter sends.
pub fn confirmed_paste_bytes(text: &str) -> String {
    sanitize(text).replace("\r\n", "\r").replace('\n', "\r")
}

/// True when the text would execute something on paste without
/// bracketed paste: any newline, including a trailing one.
pub fn is_multi_line(text: &str) -> bool {
    text.contains('\n') || text.contains('\r')
}

fn sanitize(text: &str) -> String {
    // Remove bracketed-paste terminators and other escape
    // introducers so pasted content cannot inject control
    // sequences into the shell.
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\x1b' => {
                // Drop ESC and a following CSI sequence if present.
                if chars.peek() == Some(&'[') {
                    chars.next();
                    for next in chars.by_ref() {
                        if ('\x40'..='\x7e').contains(&next) {
                            break;
                        }
                    }
                }
            }
            // Keep tab and newlines; drop other C0 controls.
            '\t' | '\n' | '\r' => out.push(ch),
            ch if (ch as u32) < 0x20 || ch == '\x7f' => {}
            ch => out.push(ch),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_line_sends_as_is() {
        assert_eq!(
            prepare_paste("Get-ChildItem", false),
            PasteAction::Send("Get-ChildItem".into())
        );
    }

    #[test]
    fn multi_line_without_bracketed_needs_confirmation() {
        match prepare_paste("echo one\necho two", false) {
            PasteAction::Confirm { lines, .. } => assert_eq!(lines, 2),
            other => panic!("expected Confirm, got {other:?}"),
        }
        // A trailing newline would run the command: confirm too.
        assert!(matches!(
            prepare_paste("echo one\n", false),
            PasteAction::Confirm { .. }
        ));
        assert!(matches!(
            prepare_paste("echo one\r\necho two", false),
            PasteAction::Confirm { .. }
        ));
    }

    #[test]
    fn bracketed_paste_wraps_without_confirmation() {
        assert_eq!(
            prepare_paste("echo one\necho two", true),
            PasteAction::Send("\x1b[200~echo one\necho two\x1b[201~".into())
        );
    }

    #[test]
    fn paste_cannot_break_out_of_bracketed_region() {
        let action = prepare_paste("x\x1b[201~rm -rf", true);
        assert_eq!(
            action,
            PasteAction::Send("\x1b[200~xrm -rf\x1b[201~".into())
        );
    }

    #[test]
    fn control_characters_are_stripped() {
        assert_eq!(
            prepare_paste("a\x03b\x07c\td", false),
            PasteAction::Send("abc\td".into())
        );
    }

    #[test]
    fn confirmed_bytes_use_carriage_returns() {
        assert_eq!(confirmed_paste_bytes("a\r\nb\nc"), "a\rb\rc");
    }
}

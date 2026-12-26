//! Core IPC protocol (design v2.1 section 4).
//!
//! Framing is a little-endian u32 length prefix followed by one
//! flat JSON object (the same dependency-free shape as the record
//! files). Binary payloads travel base64-encoded in string fields.
//! Every connection starts with a `hello` carrying the protocol
//! version and the requested role; version mismatch is an explicit
//! error so GUI/Core/Proxy build skew is detected, not misread.
//!
//! Permission separation (review 1788 finding 1): a Proxy
//! connection may only register its own Codex session, append
//! chunks to it, finish it and poll control for it, each bound by
//! the per-session token issued at registration. Human-session
//! APIs (create, input, resize, close) and shutdown are GUI-only,
//! and the GUI role additionally requires the client process to
//! run as the same user as Core (checked in `pipe`).

use std::io::{self, Read, Write};

use termlink_core::json::{decode_object, encode_object, JsonObject, JsonValue};

pub const PROTOCOL_VERSION: i64 = 1;
/// Upper bound for one frame; snapshots with history stay well
/// below this, and a hostile or broken peer cannot force an
/// unbounded allocation.
pub const MAX_FRAME_BYTES: usize = 8 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    Gui,
    Proxy,
    /// Read-only MCP server role: same-user only like Gui, but
    /// restricted to the allowlist in `mcp_method_allowed`.
    Mcp,
}

impl Role {
    pub fn parse(text: &str) -> Option<Role> {
        match text {
            "gui" => Some(Role::Gui),
            "proxy" => Some(Role::Proxy),
            "mcp" => Some(Role::Mcp),
            _ => None,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Role::Gui => "gui",
            Role::Proxy => "proxy",
            Role::Mcp => "mcp",
        }
    }
}

/// Methods a Proxy connection may call. Everything else is denied
/// before dispatch, so a sandbox-side proxy can never reach the
/// human execution APIs even with a valid session token.
pub fn proxy_method_allowed(method: &str) -> bool {
    matches!(
        method,
        "register_codex_session"
            | "append_chunk"
            | "finish_session"
            | "poll_control"
            | "codex_stdin"
            | "ping"
    )
}

/// Methods an MCP (read-only) connection may call. Everything
/// else is denied before dispatch, so an LLM client can observe
/// projects, tabs, screens and history but can never send input,
/// run commands, interrupt, rename, close or shut Core down.
pub fn mcp_method_allowed(method: &str) -> bool {
    matches!(
        method,
        "ping" | "list_sessions" | "list_history" | "get_tab_state" | "get_screen"
    )
}

pub fn write_frame(writer: &mut impl Write, fields: &[(&str, JsonValue)]) -> io::Result<()> {
    let body = encode_object(fields);
    let bytes = body.as_bytes();
    writer.write_all(&(bytes.len() as u32).to_le_bytes())?;
    writer.write_all(bytes)?;
    writer.flush()
}

pub fn read_frame(reader: &mut impl Read) -> io::Result<Option<JsonObject>> {
    let mut header = [0u8; 4];
    match reader.read_exact(&mut header) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(error) => return Err(error),
    }
    let length = u32::from_le_bytes(header) as usize;
    if length > MAX_FRAME_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "frame too large",
        ));
    }
    let mut body = vec![0u8; length];
    reader.read_exact(&mut body)?;
    let text = String::from_utf8(body)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "frame is not utf-8"))?;
    let object = decode_object(&text)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error.to_string()))?;
    Ok(Some(object))
}

pub fn field_str<'a>(object: &'a JsonObject, key: &str) -> &'a str {
    object
        .get(key)
        .and_then(|value| value.as_str())
        .unwrap_or("")
}

pub fn field_int(object: &JsonObject, key: &str) -> i64 {
    object
        .get(key)
        .and_then(|value| value.as_int())
        .unwrap_or(0)
}

pub fn str_value(text: impl Into<String>) -> JsonValue {
    JsonValue::Str(text.into())
}

pub fn int_value(number: i64) -> JsonValue {
    JsonValue::Int(number)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn frame_round_trips_japanese() {
        let mut buffer = Vec::new();
        write_frame(
            &mut buffer,
            &[
                ("method", str_value("ping")),
                ("note", str_value("日本語テスト")),
                ("id", int_value(7)),
            ],
        )
        .unwrap();
        let mut cursor = Cursor::new(buffer);
        let object = read_frame(&mut cursor).unwrap().expect("frame");
        assert_eq!(field_str(&object, "note"), "日本語テスト");
        assert_eq!(field_int(&object, "id"), 7);
        assert!(read_frame(&mut cursor).unwrap().is_none());
    }

    #[test]
    fn oversized_frame_is_rejected() {
        let mut buffer = Vec::new();
        buffer.extend_from_slice(&((MAX_FRAME_BYTES as u32 + 1).to_le_bytes()));
        let mut cursor = Cursor::new(buffer);
        assert!(read_frame(&mut cursor).is_err());
    }

    #[test]
    fn proxy_cannot_reach_human_apis() {
        for method in [
            "create_human_session",
            "input",
            "resize",
            "close_session",
            "shutdown",
            "list_sessions",
            "subscribe",
            "acquire_lease",
            "release_lease",
            "list_held",
            "held_decide",
            "interrupt",
            "list_history",
            "delete_history",
            "pin_history",
            "get_recording_filter",
            "set_recording_filter",
            "get_tab_state",
            "set_tab_state",
            "rename_tab",
            "rename_project",
            "restart_human_tab",
            "get_tab_env",
            "get_screen",
            "get_startup_script",
            "set_startup_script",
        ] {
            assert!(!proxy_method_allowed(method), "{method}");
        }
        assert!(proxy_method_allowed("register_codex_session"));
        assert!(proxy_method_allowed("append_chunk"));
    }
}

#[cfg(test)]
mod mcp_role_tests {
    use super::*;

    #[test]
    fn mcp_is_read_only() {
        for method in [
            "create_human_session",
            "restart_human_tab",
            "get_tab_env",
            "register_codex_session",
            "append_chunk",
            "finish_session",
            "poll_control",
            "input",
            "interrupt",
            "acquire_lease",
            "release_lease",
            "list_held",
            "held_decide",
            "codex_stdin",
            "resize",
            "delete_history",
            "pin_history",
            "get_recording_filter",
            "set_recording_filter",
            "apply_retention",
            "set_tab_state",
            "close_session",
            "rename_tab",
            "rename_project",
            "subscribe",
            "shutdown",
            "get_startup_script",
            "set_startup_script",
        ] {
            assert!(!mcp_method_allowed(method), "{method}");
        }
        for method in [
            "ping",
            "list_sessions",
            "list_history",
            "get_tab_state",
            "get_screen",
        ] {
            assert!(mcp_method_allowed(method), "{method}");
        }
        assert_eq!(Role::parse("mcp"), Some(Role::Mcp));
    }
}

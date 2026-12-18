//! Minimal JSON object encoding/decoding for TermLink record files.
//!
//! Record files are JSONL with flat objects (string / integer / bool /
//! null values). A full JSON dependency is not needed for that shape,
//! and keeping the core dependency-free keeps the single executable
//! small. Encoding escapes exactly what JSON requires; decoding
//! accepts the same flat shape and rejects anything else, so a torn
//! or corrupted line is reported instead of silently misread.

use std::collections::BTreeMap;
use std::fmt;

#[derive(Debug, Clone, PartialEq)]
pub enum JsonValue {
    Null,
    Bool(bool),
    Int(i64),
    Str(String),
}

impl JsonValue {
    pub fn as_str(&self) -> Option<&str> {
        match self {
            JsonValue::Str(value) => Some(value),
            _ => None,
        }
    }

    pub fn as_int(&self) -> Option<i64> {
        match self {
            JsonValue::Int(value) => Some(*value),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JsonError(pub String);

impl fmt::Display for JsonError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "invalid JSON record: {}", self.0)
    }
}

impl std::error::Error for JsonError {}

pub type JsonObject = BTreeMap<String, JsonValue>;

fn escape_into(out: &mut String, value: &str) {
    out.push('"');
    for ch in value.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            ch if (ch as u32) < 0x20 => {
                out.push_str(&format!("\\u{:04x}", ch as u32));
            }
            ch => out.push(ch),
        }
    }
    out.push('"');
}

/// Encode a flat object as one JSON line (without the newline).
/// Field order is the caller's insertion order via `fields`.
pub fn encode_object(fields: &[(&str, JsonValue)]) -> String {
    let mut out = String::from("{");
    for (index, (key, value)) in fields.iter().enumerate() {
        if index > 0 {
            out.push(',');
        }
        escape_into(&mut out, key);
        out.push(':');
        match value {
            JsonValue::Null => out.push_str("null"),
            JsonValue::Bool(true) => out.push_str("true"),
            JsonValue::Bool(false) => out.push_str("false"),
            JsonValue::Int(number) => out.push_str(&number.to_string()),
            JsonValue::Str(text) => escape_into(&mut out, text),
        }
    }
    out.push('}');
    out
}

struct Parser<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Parser<'a> {
    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn skip_ws(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\r' | b'\n')) {
            self.pos += 1;
        }
    }

    fn expect(&mut self, byte: u8) -> Result<(), JsonError> {
        self.skip_ws();
        if self.peek() == Some(byte) {
            self.pos += 1;
            Ok(())
        } else {
            Err(JsonError(format!(
                "expected {:?} at {}",
                byte as char, self.pos
            )))
        }
    }

    fn parse_string(&mut self) -> Result<String, JsonError> {
        self.expect(b'"')?;
        let mut out = String::new();
        loop {
            let byte = self
                .peek()
                .ok_or_else(|| JsonError("unterminated string".into()))?;
            self.pos += 1;
            match byte {
                b'"' => return Ok(out),
                b'\\' => {
                    let esc = self
                        .peek()
                        .ok_or_else(|| JsonError("unterminated escape".into()))?;
                    self.pos += 1;
                    match esc {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'b' => out.push('\u{0008}'),
                        b'f' => out.push('\u{000c}'),
                        b'u' => {
                            let hex = self
                                .bytes
                                .get(self.pos..self.pos + 4)
                                .ok_or_else(|| JsonError("short unicode escape".into()))?;
                            let hex = std::str::from_utf8(hex)
                                .map_err(|_| JsonError("bad unicode escape".into()))?;
                            let mut code = u32::from_str_radix(hex, 16)
                                .map_err(|_| JsonError("bad unicode escape".into()))?;
                            self.pos += 4;
                            // Surrogate pair.
                            if (0xD800..0xDC00).contains(&code)
                                && self.bytes.get(self.pos..self.pos + 2) == Some(b"\\u")
                            {
                                let hex2 = self
                                    .bytes
                                    .get(self.pos + 2..self.pos + 6)
                                    .ok_or_else(|| JsonError("short surrogate".into()))?;
                                let hex2 = std::str::from_utf8(hex2)
                                    .map_err(|_| JsonError("bad surrogate".into()))?;
                                let low = u32::from_str_radix(hex2, 16)
                                    .map_err(|_| JsonError("bad surrogate".into()))?;
                                if (0xDC00..0xE000).contains(&low) {
                                    code = 0x10000 + ((code - 0xD800) << 10) + (low - 0xDC00);
                                    self.pos += 6;
                                }
                            }
                            out.push(
                                char::from_u32(code)
                                    .ok_or_else(|| JsonError("bad unicode scalar".into()))?,
                            );
                        }
                        _ => return Err(JsonError("unknown escape".into())),
                    }
                }
                _ => {
                    // Reassemble one UTF-8 character.
                    let start = self.pos - 1;
                    let width = utf8_width(byte)
                        .ok_or_else(|| JsonError("invalid utf-8 lead byte".into()))?;
                    let end = start + width;
                    let slice = self
                        .bytes
                        .get(start..end)
                        .ok_or_else(|| JsonError("truncated utf-8".into()))?;
                    let text = std::str::from_utf8(slice)
                        .map_err(|_| JsonError("invalid utf-8".into()))?;
                    out.push_str(text);
                    self.pos = end;
                }
            }
        }
    }

    fn parse_value(&mut self) -> Result<JsonValue, JsonError> {
        self.skip_ws();
        match self.peek() {
            Some(b'"') => Ok(JsonValue::Str(self.parse_string()?)),
            Some(b't') => self.parse_literal("true", JsonValue::Bool(true)),
            Some(b'f') => self.parse_literal("false", JsonValue::Bool(false)),
            Some(b'n') => self.parse_literal("null", JsonValue::Null),
            Some(b'-' | b'0'..=b'9') => {
                let start = self.pos;
                if self.peek() == Some(b'-') {
                    self.pos += 1;
                }
                while matches!(self.peek(), Some(b'0'..=b'9')) {
                    self.pos += 1;
                }
                if matches!(self.peek(), Some(b'.' | b'e' | b'E')) {
                    return Err(JsonError("non-integer numbers are not supported".into()));
                }
                let text = std::str::from_utf8(&self.bytes[start..self.pos])
                    .map_err(|_| JsonError("bad number".into()))?;
                text.parse::<i64>()
                    .map(JsonValue::Int)
                    .map_err(|_| JsonError("bad number".into()))
            }
            _ => Err(JsonError(format!("unexpected value at {}", self.pos))),
        }
    }

    fn parse_literal(&mut self, literal: &str, value: JsonValue) -> Result<JsonValue, JsonError> {
        if self.bytes.get(self.pos..self.pos + literal.len()) == Some(literal.as_bytes()) {
            self.pos += literal.len();
            Ok(value)
        } else {
            Err(JsonError(format!("bad literal at {}", self.pos)))
        }
    }
}

fn utf8_width(lead: u8) -> Option<usize> {
    match lead {
        0x00..=0x7F => Some(1),
        0xC2..=0xDF => Some(2),
        0xE0..=0xEF => Some(3),
        0xF0..=0xF4 => Some(4),
        _ => None,
    }
}

/// Decode one flat JSON object line.
pub fn decode_object(line: &str) -> Result<JsonObject, JsonError> {
    let mut parser = Parser {
        bytes: line.as_bytes(),
        pos: 0,
    };
    parser.expect(b'{')?;
    let mut object = JsonObject::new();
    parser.skip_ws();
    if parser.peek() == Some(b'}') {
        return Ok(object);
    }
    loop {
        let key = parser.parse_string()?;
        parser.expect(b':')?;
        let value = parser.parse_value()?;
        object.insert(key, value);
        parser.skip_ws();
        match parser.peek() {
            Some(b',') => parser.pos += 1,
            Some(b'}') => {
                parser.pos += 1;
                break;
            }
            _ => return Err(JsonError(format!("expected , or }} at {}", parser.pos))),
        }
    }
    parser.skip_ws();
    if parser.pos != parser.bytes.len() {
        return Err(JsonError("trailing data after object".into()));
    }
    Ok(object)
}

const BASE64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Standard base64 encoding, used for binary output chunks.
pub fn base64_encode(data: &[u8]) -> String {
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(BASE64[(triple >> 18) as usize & 63] as char);
        out.push(BASE64[(triple >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            BASE64[(triple >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            BASE64[triple as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

/// Standard base64 decoding. Returns `None` on invalid input.
pub fn base64_decode(text: &str) -> Option<Vec<u8>> {
    let bytes = text.as_bytes();
    if bytes.len() % 4 != 0 {
        return None;
    }
    let value = |byte: u8| -> Option<u32> {
        match byte {
            b'A'..=b'Z' => Some((byte - b'A') as u32),
            b'a'..=b'z' => Some((byte - b'a' + 26) as u32),
            b'0'..=b'9' => Some((byte - b'0' + 52) as u32),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    };
    let mut out = Vec::with_capacity(bytes.len() / 4 * 3);
    for chunk in bytes.chunks(4) {
        let padding = chunk.iter().filter(|&&byte| byte == b'=').count();
        if padding > 2 {
            return None;
        }
        let mut triple = 0u32;
        for (index, &byte) in chunk.iter().enumerate() {
            let digit = if byte == b'=' { 0 } else { value(byte)? };
            triple |= digit << (18 - index * 6);
        }
        out.push((triple >> 16) as u8);
        if padding < 2 {
            out.push((triple >> 8) as u8);
        }
        if padding < 1 {
            out.push(triple as u8);
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_japanese_and_escapes() {
        let line = encode_object(&[
            (
                "command",
                JsonValue::Str("Write-Output '日本語\n\"x\"'".into()),
            ),
            ("exit_code", JsonValue::Int(3)),
            ("pinned", JsonValue::Bool(true)),
            ("note", JsonValue::Null),
        ]);
        let object = decode_object(&line).unwrap();
        assert_eq!(
            object["command"].as_str(),
            Some("Write-Output '日本語\n\"x\"'")
        );
        assert_eq!(object["exit_code"].as_int(), Some(3));
    }

    #[test]
    fn rejects_torn_line() {
        assert!(decode_object("{\"command\":\"Write-Output").is_err());
        assert!(decode_object("not json").is_err());
    }

    #[test]
    fn base64_round_trips_binary() {
        let data: Vec<u8> = (0u8..=255).collect();
        assert_eq!(base64_decode(&base64_encode(&data)), Some(data));
        assert_eq!(base64_decode("!!"), None);
    }
}

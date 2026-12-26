//! Read-only MCP server (stdio) over TermLink state.
//!
//! `termlink mcp` is a multi-call role an LLM client (Codex and
//! friends) launches as a child process. It speaks JSON-RPC 2.0
//! over stdio, one message per line, and exposes only read tools:
//! projects, tabs, tab screen text, command history and a status
//! summary. There is deliberately no input, execution or
//! interrupt tool; adding one is a separate design decision.
//!
//! Data path: when Core is running, state comes from the Named
//! Pipe IPC under a dedicated read-only `mcp` role (same-user
//! only, allowlisted methods, see `protocol`). When Core is not
//! reachable, the same tools answer from the saved data (session
//! ledger, tab state, history store) and say so in `source`, so
//! freshness is never ambiguous. Screen text comes from Core's
//! in-memory VT state; MCP never persists output bodies, keeping
//! the default-off body-recording policy intact. The only saved
//! output ever returned is chunk data that was already recorded
//! under that policy.
//!
//! Stdout carries MCP messages only. Diagnostics go to stderr
//! and never include screen or history content.

use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::PathBuf;

use termlink_core::json::JsonValue as FlatValue;
use termlink_core::settings::settings_path;
use termlink_core::{load_settings, search_history, ChunkRecord, DataStore, HistoryRecord};

use crate::client::CoreClient;
use crate::ledger::{now_ms, Ledger, SessionKind, SessionRecord, SessionState};
use crate::pipe::DEFAULT_PIPE_NAME;
use crate::protocol::{field_int, field_str, int_value, str_value, Role};
use crate::tabs::{aggregate_tabs, tab_id_for, TabConfig, TabGroup};

/// MCP protocol revisions this server can speak. The client's
/// requested revision is echoed when supported; otherwise the
/// newest supported revision is returned, per MCP negotiation.
const SUPPORTED_PROTOCOLS: [&str; 3] = ["2025-06-18", "2025-03-26", "2024-11-05"];
/// One JSON-RPC line may not exceed this; tool arguments are
/// small, so anything larger is a broken or hostile peer.
const MAX_LINE_BYTES: usize = 1024 * 1024;
/// Screen text cap per response, in bytes (tail is kept).
const MAX_SCREEN_BYTES: usize = 128 * 1024;
/// History records fetched from Core before local filtering.
const HISTORY_FETCH_LIMIT: i64 = 2000;

#[derive(Debug, Clone)]
pub struct McpOptions {
    pub pipe_name: String,
    pub data_dir: Option<PathBuf>,
}

impl Default for McpOptions {
    fn default() -> Self {
        McpOptions {
            pipe_name: DEFAULT_PIPE_NAME.to_string(),
            data_dir: None,
        }
    }
}

/// Run the MCP server on stdio until stdin closes.
pub fn run_mcp(options: &McpOptions) -> io::Result<()> {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut server = McpServer::new(options.clone());
    run_mcp_io(BufReader::new(stdin.lock()), stdout.lock(), &mut server)
}

/// Line-delimited JSON-RPC loop, split out for tests.
pub fn run_mcp_io(
    mut reader: impl BufRead,
    mut writer: impl Write,
    server: &mut McpServer,
) -> io::Result<()> {
    loop {
        let mut line = String::new();
        let read = reader
            .by_ref()
            .take(MAX_LINE_BYTES as u64 + 1)
            .read_line(&mut line)?;
        if read == 0 {
            return Ok(());
        }
        if line.len() > MAX_LINE_BYTES {
            // Drain the rest of the oversized line before
            // answering, so the next message stays aligned.
            let mut rest = String::new();
            while !line.ends_with('\n') {
                rest.clear();
                if reader.read_line(&mut rest)? == 0 {
                    break;
                }
                line.push_str(&rest);
                if line.len() > MAX_LINE_BYTES * 16 {
                    break;
                }
            }
            let response = rpc_error(Value::Null, -32700, "message too large");
            writeln!(writer, "{}", response.to_json())?;
            writer.flush()?;
            continue;
        }
        if line.trim().is_empty() {
            continue;
        }
        if let Some(response) = server.handle_line(&line) {
            writeln!(writer, "{response}")?;
            writer.flush()?;
        }
    }
}

// ----------------------------------------------------------------
// Minimal nested JSON value (MCP messages are nested, unlike the
// flat record files termlink-core handles). Dependency-free on
// purpose, matching the rest of the workspace.
// ----------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(String),
    Array(Vec<Value>),
    Object(Vec<(String, Value)>),
}

impl Value {
    pub fn get(&self, key: &str) -> Option<&Value> {
        match self {
            Value::Object(fields) => fields
                .iter()
                .rev()
                .find(|(name, _)| name == key)
                .map(|(_, value)| value),
            _ => None,
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            Value::Str(text) => Some(text),
            _ => None,
        }
    }

    pub fn as_int(&self) -> Option<i64> {
        match self {
            Value::Int(number) => Some(*number),
            Value::Float(number) if number.fract() == 0.0 => Some(*number as i64),
            _ => None,
        }
    }

    pub fn to_json(&self) -> String {
        let mut out = String::new();
        self.write_json(&mut out);
        out
    }

    /// Human/LLM-readable pretty form used in tool text content.
    pub fn to_json_pretty(&self) -> String {
        let mut out = String::new();
        self.write_pretty(&mut out, 0);
        out
    }

    fn write_json(&self, out: &mut String) {
        match self {
            Value::Null => out.push_str("null"),
            Value::Bool(true) => out.push_str("true"),
            Value::Bool(false) => out.push_str("false"),
            Value::Int(number) => out.push_str(&number.to_string()),
            Value::Float(number) => {
                if number.is_finite() {
                    out.push_str(&number.to_string());
                } else {
                    out.push_str("null");
                }
            }
            Value::Str(text) => escape_json_string(out, text),
            Value::Array(items) => {
                out.push('[');
                for (index, item) in items.iter().enumerate() {
                    if index > 0 {
                        out.push(',');
                    }
                    item.write_json(out);
                }
                out.push(']');
            }
            Value::Object(fields) => {
                out.push('{');
                for (index, (key, value)) in fields.iter().enumerate() {
                    if index > 0 {
                        out.push(',');
                    }
                    escape_json_string(out, key);
                    out.push(':');
                    value.write_json(out);
                }
                out.push('}');
            }
        }
    }

    fn write_pretty(&self, out: &mut String, depth: usize) {
        match self {
            Value::Array(items) if !items.is_empty() => {
                out.push_str("[\n");
                for (index, item) in items.iter().enumerate() {
                    out.push_str(&"  ".repeat(depth + 1));
                    item.write_pretty(out, depth + 1);
                    if index + 1 < items.len() {
                        out.push(',');
                    }
                    out.push('\n');
                }
                out.push_str(&"  ".repeat(depth));
                out.push(']');
            }
            Value::Object(fields) if !fields.is_empty() => {
                out.push_str("{\n");
                for (index, (key, value)) in fields.iter().enumerate() {
                    out.push_str(&"  ".repeat(depth + 1));
                    escape_json_string(out, key);
                    out.push_str(": ");
                    value.write_pretty(out, depth + 1);
                    if index + 1 < fields.len() {
                        out.push(',');
                    }
                    out.push('\n');
                }
                out.push_str(&"  ".repeat(depth));
                out.push('}');
            }
            _ => self.write_json(out),
        }
    }
}

fn escape_json_string(out: &mut String, text: &str) {
    out.push('"');
    for ch in text.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            ch if (ch as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", ch as u32)),
            ch => out.push(ch),
        }
    }
    out.push('"');
}

pub fn parse_json(text: &str) -> Result<Value, String> {
    let mut parser = JsonParser {
        bytes: text.as_bytes(),
        pos: 0,
    };
    let value = parser.parse_value(0)?;
    parser.skip_ws();
    if parser.pos != parser.bytes.len() {
        return Err("trailing data after JSON value".into());
    }
    Ok(value)
}

struct JsonParser<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> JsonParser<'a> {
    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn skip_ws(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\r' | b'\n')) {
            self.pos += 1;
        }
    }

    fn expect(&mut self, byte: u8) -> Result<(), String> {
        self.skip_ws();
        if self.peek() == Some(byte) {
            self.pos += 1;
            Ok(())
        } else {
            Err(format!("expected {:?} at {}", byte as char, self.pos))
        }
    }

    fn parse_value(&mut self, depth: usize) -> Result<Value, String> {
        if depth > 64 {
            return Err("JSON nesting too deep".into());
        }
        self.skip_ws();
        match self.peek() {
            Some(b'{') => {
                self.pos += 1;
                let mut fields = Vec::new();
                self.skip_ws();
                if self.peek() == Some(b'}') {
                    self.pos += 1;
                    return Ok(Value::Object(fields));
                }
                loop {
                    let key = self.parse_string()?;
                    self.expect(b':')?;
                    let value = self.parse_value(depth + 1)?;
                    fields.push((key, value));
                    self.skip_ws();
                    match self.peek() {
                        Some(b',') => self.pos += 1,
                        Some(b'}') => {
                            self.pos += 1;
                            return Ok(Value::Object(fields));
                        }
                        _ => return Err(format!("expected , or }} at {}", self.pos)),
                    }
                }
            }
            Some(b'[') => {
                self.pos += 1;
                let mut items = Vec::new();
                self.skip_ws();
                if self.peek() == Some(b']') {
                    self.pos += 1;
                    return Ok(Value::Array(items));
                }
                loop {
                    items.push(self.parse_value(depth + 1)?);
                    self.skip_ws();
                    match self.peek() {
                        Some(b',') => self.pos += 1,
                        Some(b']') => {
                            self.pos += 1;
                            return Ok(Value::Array(items));
                        }
                        _ => return Err(format!("expected , or ] at {}", self.pos)),
                    }
                }
            }
            Some(b'"') => Ok(Value::Str(self.parse_string()?)),
            Some(b't') => self.parse_literal("true", Value::Bool(true)),
            Some(b'f') => self.parse_literal("false", Value::Bool(false)),
            Some(b'n') => self.parse_literal("null", Value::Null),
            Some(b'-' | b'0'..=b'9') => self.parse_number(),
            _ => Err(format!("unexpected value at {}", self.pos)),
        }
    }

    fn parse_literal(&mut self, literal: &str, value: Value) -> Result<Value, String> {
        if self.bytes.get(self.pos..self.pos + literal.len()) == Some(literal.as_bytes()) {
            self.pos += literal.len();
            Ok(value)
        } else {
            Err(format!("bad literal at {}", self.pos))
        }
    }

    fn parse_number(&mut self) -> Result<Value, String> {
        let start = self.pos;
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        while matches!(
            self.peek(),
            Some(b'0'..=b'9' | b'.' | b'e' | b'E' | b'+' | b'-')
        ) {
            self.pos += 1;
        }
        let text = std::str::from_utf8(&self.bytes[start..self.pos])
            .map_err(|_| "bad number".to_string())?;
        if let Ok(number) = text.parse::<i64>() {
            return Ok(Value::Int(number));
        }
        text.parse::<f64>()
            .map(Value::Float)
            .map_err(|_| "bad number".to_string())
    }

    fn parse_string(&mut self) -> Result<String, String> {
        self.expect(b'"')?;
        let mut out = String::new();
        loop {
            let byte = self.peek().ok_or("unterminated string")?;
            self.pos += 1;
            match byte {
                b'"' => return Ok(out),
                b'\\' => {
                    let esc = self.peek().ok_or("unterminated escape")?;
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
                            let mut code = self.parse_hex4()?;
                            if (0xD800..0xDC00).contains(&code)
                                && self.bytes.get(self.pos..self.pos + 2) == Some(b"\\u")
                            {
                                let save = self.pos;
                                self.pos += 2;
                                if let Ok(low) = self.parse_hex4() {
                                    if (0xDC00..0xE000).contains(&low) {
                                        code = 0x10000 + ((code - 0xD800) << 10) + (low - 0xDC00);
                                    } else {
                                        self.pos = save;
                                    }
                                } else {
                                    self.pos = save;
                                }
                            }
                            out.push(char::from_u32(code).ok_or("bad unicode scalar")?);
                        }
                        _ => return Err("unknown escape".into()),
                    }
                }
                _ => {
                    let start = self.pos - 1;
                    let width = utf8_width(byte).ok_or("invalid utf-8 lead byte")?;
                    let end = start + width;
                    let slice = self.bytes.get(start..end).ok_or("truncated utf-8")?;
                    out.push_str(std::str::from_utf8(slice).map_err(|_| "invalid utf-8")?);
                    self.pos = end;
                }
            }
        }
    }

    fn parse_hex4(&mut self) -> Result<u32, String> {
        let hex = self
            .bytes
            .get(self.pos..self.pos + 4)
            .ok_or("short unicode escape")?;
        let hex = std::str::from_utf8(hex).map_err(|_| "bad unicode escape")?;
        let code = u32::from_str_radix(hex, 16).map_err(|_| "bad unicode escape")?;
        self.pos += 4;
        Ok(code)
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

fn obj(fields: Vec<(&str, Value)>) -> Value {
    Value::Object(
        fields
            .into_iter()
            .map(|(key, value)| (key.to_string(), value))
            .collect(),
    )
}

fn s(text: impl Into<String>) -> Value {
    Value::Str(text.into())
}

fn i(number: i64) -> Value {
    Value::Int(number)
}

fn opt_i(number: Option<i64>) -> Value {
    number.map(Value::Int).unwrap_or(Value::Null)
}

fn opt_s(text: &str) -> Value {
    if text.is_empty() {
        Value::Null
    } else {
        s(text)
    }
}

fn rpc_result(id: Value, result: Value) -> Value {
    obj(vec![("jsonrpc", s("2.0")), ("id", id), ("result", result)])
}

fn rpc_error(id: Value, code: i64, message: &str) -> Value {
    obj(vec![
        ("jsonrpc", s("2.0")),
        ("id", id),
        (
            "error",
            obj(vec![("code", i(code)), ("message", s(message))]),
        ),
    ])
}

// ----------------------------------------------------------------
// State snapshot: one consistent view from Core or from files.
// ----------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
struct ProjectDef {
    project_id: String,
    name: String,
    cwd: String,
    /// Ids and display names of duplicate definitions merged
    /// into this one, so sessions and history recorded under an
    /// absorbed id still resolve to the survivor.
    aliases: Vec<String>,
}

impl ProjectDef {
    fn display_name(&self) -> &str {
        if self.name.is_empty() {
            &self.project_id
        } else {
            &self.name
        }
    }

    fn matches_key(&self, key: &str) -> bool {
        let folded = fold_project_key(key);
        !folded.is_empty()
            && (fold_project_key(&self.project_id) == folded
                || fold_project_key(self.display_name()) == folded
                || self
                    .aliases
                    .iter()
                    .any(|alias| fold_project_key(alias) == folded))
    }
}

/// Case-folded project identity key, the same rule the GUI
/// merges duplicates with: ids arrive from several sources with
/// inconsistent capitalisation ("TermLink" vs "termlink"), and a
/// display-name rename can collide with another project's id.
fn fold_project_key(key: &str) -> String {
    key.trim().to_lowercase()
}

fn project_defs_are_duplicates(a: &ProjectDef, b: &ProjectDef) -> bool {
    a.matches_key(&b.project_id) || a.matches_key(b.display_name())
}

/// Merge duplicate project definitions into the earliest one,
/// mirroring the GUI's display merge: a custom display name
/// wins over the default (id) form, an empty root is filled
/// from the absorbed definition, and absorbed ids/names stay
/// as aliases. Stored definitions are never rewritten; the
/// merge is recomputed on every snapshot.
fn merge_duplicate_project_defs(projects: &mut Vec<ProjectDef>) {
    loop {
        let mut pair = None;
        'outer: for i in 0..projects.len() {
            for j in (i + 1)..projects.len() {
                if project_defs_are_duplicates(&projects[i], &projects[j]) {
                    pair = Some((i, j));
                    break 'outer;
                }
            }
        }
        let Some((survivor_index, absorbed_index)) = pair else {
            return;
        };
        let absorbed = projects.remove(absorbed_index);
        let survivor = &mut projects[survivor_index];
        if survivor.name.is_empty() && !absorbed.name.is_empty() {
            survivor.name = absorbed.name.clone();
        }
        if survivor.cwd.is_empty() && !absorbed.cwd.is_empty() {
            survivor.cwd = absorbed.cwd.clone();
        }
        for alias in [
            absorbed.project_id.clone(),
            absorbed.display_name().to_string(),
        ]
        .into_iter()
        .chain(absorbed.aliases.iter().cloned())
        {
            if !survivor.matches_key(&alias) {
                survivor.aliases.push(alias);
            }
        }
    }
}

fn parse_project_defs(tab_state_jsonl: &str) -> Vec<ProjectDef> {
    let mut projects: Vec<ProjectDef> = Vec::new();
    for line in tab_state_jsonl.lines() {
        if line.trim().is_empty() {
            continue;
        }
        let Ok(object) = termlink_core::json::decode_object(line) else {
            continue;
        };
        if field_str(&object, "kind") != "project" {
            continue;
        }
        let project_id = field_str(&object, "project_id").to_string();
        if project_id.is_empty() || projects.iter().any(|p| p.project_id == project_id) {
            continue;
        }
        projects.push(ProjectDef {
            project_id,
            name: field_str(&object, "name").to_string(),
            cwd: field_str(&object, "cwd").to_string(),
            aliases: Vec::new(),
        });
    }
    merge_duplicate_project_defs(&mut projects);
    projects
}

struct Snapshot {
    from_core: bool,
    warnings: Vec<String>,
    records: Vec<SessionRecord>,
    tabs: Vec<TabGroup>,
    projects: Vec<ProjectDef>,
}

impl Snapshot {
    fn source(&self) -> &'static str {
        if self.from_core {
            "core"
        } else {
            "files"
        }
    }

    fn record(&self, session_id: &str) -> Option<&SessionRecord> {
        self.records.iter().find(|r| r.session_id == session_id)
    }

    fn tab(&self, tab_id: &str) -> Option<&TabGroup> {
        self.tabs.iter().find(|t| t.tab_id == tab_id)
    }

    /// Project display name, resolving the same identity the GUI
    /// uses: merged definitions match on folded id, display name
    /// and absorbed aliases alike.
    fn project_name(&self, project_id: &str) -> String {
        if let Some(project) = self.projects.iter().find(|p| p.matches_key(project_id)) {
            return project.display_name().to_string();
        }
        project_id.to_string()
    }

    /// Resolve a caller-supplied project reference (id or display
    /// name, case-insensitive) to the merged project's canonical
    /// id. A reference naming an absorbed duplicate resolves to
    /// the survivor, so tab and history filtering covers every
    /// duplicate's records. Unknown references resolve to
    /// themselves so filtering simply finds nothing.
    fn resolve_project(&self, reference: &str) -> String {
        if let Some(project) = self.projects.iter().find(|p| p.matches_key(reference)) {
            return project.project_id.clone();
        }
        let needle = fold_project_key(reference);
        if let Some(record) = self
            .records
            .iter()
            .find(|r| fold_project_key(&r.project_id) == needle)
        {
            return record.project_id.clone();
        }
        reference.to_string()
    }

    fn same_project(&self, record_project: &str, canonical: &str) -> bool {
        fold_project_key(&self.resolve_project(record_project))
            == fold_project_key(&self.resolve_project(canonical))
    }
}

struct Screen {
    available: bool,
    reason: String,
    alt_screen: Option<bool>,
    columns: i64,
    rows: i64,
    cursor_line: i64,
    cursor_column: i64,
    total_lines: usize,
    truncated: bool,
    text: String,
}

impl Screen {
    fn unavailable(reason: &str) -> Screen {
        Screen {
            available: false,
            reason: reason.to_string(),
            alt_screen: None,
            columns: 0,
            rows: 0,
            cursor_line: 0,
            cursor_column: 0,
            total_lines: 0,
            truncated: false,
            text: String::new(),
        }
    }

    fn to_value(&self) -> Value {
        let returned = if self.text.is_empty() {
            0
        } else {
            self.text.lines().count()
        };
        obj(vec![
            ("available", Value::Bool(self.available)),
            ("reason", opt_s(&self.reason)),
            (
                "alt_screen",
                self.alt_screen.map(Value::Bool).unwrap_or(Value::Null),
            ),
            ("columns", i(self.columns)),
            ("rows", i(self.rows)),
            (
                "cursor",
                obj(vec![
                    ("line", i(self.cursor_line)),
                    ("column", i(self.cursor_column)),
                ]),
            ),
            ("total_lines", i(self.total_lines as i64)),
            ("returned_lines", i(returned as i64)),
            ("truncated", Value::Bool(self.truncated)),
            ("text", s(self.text.clone())),
        ])
    }
}

/// Keep the tail of `text` within the byte cap, on a line
/// boundary where possible. Returns (text, truncated).
fn cap_screen_text(text: &str) -> (String, bool) {
    if text.len() <= MAX_SCREEN_BYTES {
        return (text.to_string(), false);
    }
    let mut start = text.len() - MAX_SCREEN_BYTES;
    while start < text.len() && !text.is_char_boundary(start) {
        start += 1;
    }
    let tail = &text[start..];
    let tail = match tail.find('\n') {
        Some(index) => &tail[index + 1..],
        None => tail,
    };
    (tail.to_string(), true)
}

/// Strip ANSI escape sequences from saved raw output so it can be
/// read as plain text. Only used for already-recorded chunk data.
fn strip_ansi(data: &[u8]) -> String {
    let text = String::from_utf8_lossy(data);
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\u{1b}' => match chars.peek() {
                Some('[') => {
                    chars.next();
                    for next in chars.by_ref() {
                        if ('\u{40}'..='\u{7e}').contains(&next) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    chars.next();
                    let mut previous = '\0';
                    for next in chars.by_ref() {
                        if next == '\u{7}' || (previous == '\u{1b}' && next == '\\') {
                            break;
                        }
                        previous = next;
                    }
                }
                Some(_) => {
                    chars.next();
                }
                None => {}
            },
            '\r' => {
                // Carriage return without newline rewrites the
                // line; keep only the final segment per line.
                if chars.peek() != Some(&'\n') {
                    let keep = out.rfind('\n').map(|index| index + 1).unwrap_or(0);
                    out.truncate(keep);
                }
            }
            ch if ch.is_control() && ch != '\n' && ch != '\t' => {}
            ch => out.push(ch),
        }
    }
    out
}

pub struct McpServer {
    options: McpOptions,
    core_client: Option<CoreClient>,
}

impl McpServer {
    pub fn new(options: McpOptions) -> McpServer {
        McpServer {
            options,
            core_client: None,
        }
    }

    fn core_client(&mut self) -> Result<&mut CoreClient, String> {
        if self.core_client.is_none() {
            let client = CoreClient::connect(&self.options.pipe_name, Role::Mcp)
                .map_err(|error| error.to_string())?;
            self.core_client = Some(client);
        }
        Ok(self.core_client.as_mut().unwrap())
    }

    /// Latest state: Core when reachable, saved files otherwise.
    /// Retried on every call so a Core that starts later (or an
    /// MCP role an older Core rejects) is picked up naturally.
    fn snapshot(&mut self) -> Snapshot {
        match self.core_snapshot() {
            Ok(snapshot) => snapshot,
            Err(error) => {
                self.core_client = None;
                let mut snapshot = self.file_snapshot();
                snapshot.warnings.insert(
                    0,
                    format!(
                        "Core is not reachable ({error}); answering from saved data, \
                         which may be stale and has no live screen text"
                    ),
                );
                snapshot
            }
        }
    }

    fn core_snapshot(&mut self) -> Result<Snapshot, String> {
        let sessions = self
            .core_client()?
            .request("list_sessions", &[])
            .map_err(|error| error.to_string())?;
        let tab_state = self
            .core_client()?
            .request("get_tab_state", &[])
            .map_err(|error| error.to_string())?;
        let records = field_str(&sessions, "sessions_jsonl")
            .lines()
            .filter_map(SessionRecord::from_line)
            .collect();
        let tabs = field_str(&sessions, "tabs_jsonl")
            .lines()
            .filter_map(TabGroup::from_line)
            .collect();
        Ok(Snapshot {
            from_core: true,
            warnings: Vec::new(),
            records,
            tabs,
            projects: parse_project_defs(field_str(&tab_state, "tab_state_jsonl")),
        })
    }

    fn file_snapshot(&self) -> Snapshot {
        let mut warnings = Vec::new();
        let Some(data_dir) = self.options.data_dir.clone() else {
            warnings
                .push("no data directory is configured; saved state is unavailable".to_string());
            return Snapshot {
                from_core: false,
                warnings,
                records: Vec::new(),
                tabs: Vec::new(),
                projects: Vec::new(),
            };
        };
        // Ledger::load restores still-running records as
        // exited_unrecorded: without Core nothing is live.
        let ledger = Ledger::load(Some(&data_dir));
        let config = if settings_path(&data_dir).exists() {
            let settings = load_settings(&data_dir).0;
            TabConfig {
                short_lived_ms: settings.short_lived_ms,
                max_finished_tabs: settings.effective_max_finished_tabs(),
                max_sessions_per_tab: settings.max_sessions_per_tab.max(1) as usize,
            }
        } else {
            TabConfig::default()
        };
        let tabs = aggregate_tabs(&ledger.records, &config);
        let tab_state = std::fs::read_to_string(data_dir.join("core").join("tab-state.jsonl"))
            .unwrap_or_default();
        Snapshot {
            from_core: false,
            warnings,
            records: ledger.records,
            tabs,
            projects: parse_project_defs(&tab_state),
        }
    }

    fn history_records(&mut self, from_core: bool) -> Result<Vec<HistoryRecord>, String> {
        if from_core {
            let response = self
                .core_client()?
                .request(
                    "list_history",
                    &[
                        ("limit", int_value(HISTORY_FETCH_LIMIT)),
                        ("query", str_value("")),
                        ("source", str_value("")),
                    ],
                )
                .map_err(|error| error.to_string())?;
            return Ok(field_str(&response, "history_jsonl")
                .lines()
                .filter_map(HistoryRecord::from_line)
                .collect());
        }
        let Some(data_dir) = self.options.data_dir.clone() else {
            return Ok(Vec::new());
        };
        let store = DataStore::new(data_dir, "mcp-readonly");
        let read = store.read_history().map_err(|error| error.to_string())?;
        Ok(read.records)
    }

    /// Screen text for one session. Live VT state via Core when
    /// the snapshot came from Core; otherwise already-recorded
    /// chunk output for Codex executions, when it exists.
    fn screen(&mut self, snapshot: &Snapshot, record: &SessionRecord, lines: usize) -> Screen {
        if snapshot.from_core {
            match self.core_screen(&record.session_id, lines) {
                Ok(screen) => return screen,
                Err(_) => {
                    self.core_client = None;
                    // Fall through to saved output below.
                }
            }
        }
        self.saved_screen(record, lines, snapshot.from_core)
    }

    fn core_screen(&mut self, session_id: &str, lines: usize) -> Result<Screen, String> {
        let response = self
            .core_client()?
            .request(
                "get_screen",
                &[
                    ("session_id", str_value(session_id.to_string())),
                    ("lines", int_value(lines as i64)),
                ],
            )
            .map_err(|error| error.to_string())?;
        if !matches!(response.get("available"), Some(FlatValue::Bool(true))) {
            return Ok(Screen::unavailable(
                "session is not live in Core (finished and forgotten, or Core restarted)",
            ));
        }
        let (text, capped) = cap_screen_text(field_str(&response, "text"));
        Ok(Screen {
            available: true,
            reason: String::new(),
            alt_screen: Some(matches!(
                response.get("alt_screen"),
                Some(FlatValue::Bool(true))
            )),
            columns: field_int(&response, "columns"),
            rows: field_int(&response, "rows"),
            cursor_line: field_int(&response, "cursor_line"),
            cursor_column: field_int(&response, "cursor_column"),
            total_lines: field_int(&response, "total_lines").max(0) as usize,
            truncated: capped || matches!(response.get("truncated"), Some(FlatValue::Bool(true))),
            text,
        })
    }

    fn saved_screen(&self, record: &SessionRecord, lines: usize, core_was_up: bool) -> Screen {
        let unavailable = |detail: &str| {
            Screen::unavailable(&format!(
                "{}; {}",
                if core_was_up {
                    "live screen unavailable"
                } else {
                    "Core is not running, so live screen text is unavailable"
                },
                detail
            ))
        };
        if record.execution_id.is_empty() {
            return unavailable("no saved output exists for this session");
        }
        let Some(data_dir) = self.options.data_dir.clone() else {
            return unavailable("no data directory is configured");
        };
        let store = DataStore::new(data_dir, "mcp-readonly");
        let chunks = match store.read_chunks(&record.execution_id) {
            Ok(chunks) => chunks,
            Err(_) => return unavailable("saved output could not be read"),
        };
        let mut bytes: Vec<u8> = Vec::new();
        for chunk in &chunks {
            if let ChunkRecord::Data { data, .. } = chunk {
                bytes.extend_from_slice(data);
            }
        }
        if bytes.is_empty() {
            return unavailable("no saved output body (output-body recording is off by default)");
        }
        let text = strip_ansi(&bytes);
        let all_lines: Vec<&str> = text.lines().collect();
        let total = all_lines.len();
        let tail = &all_lines[total.saturating_sub(lines)..];
        let (text, capped) = cap_screen_text(&tail.join("\n"));
        Screen {
            available: true,
            reason: "saved output body recorded earlier; not the live screen".to_string(),
            alt_screen: None,
            columns: 0,
            rows: 0,
            cursor_line: 0,
            cursor_column: 0,
            total_lines: total,
            truncated: capped || total > lines,
            text,
        }
    }
}

// ----------------------------------------------------------------
// Tool result shaping.
// ----------------------------------------------------------------

fn tab_state(tab: &TabGroup, latest: Option<&SessionRecord>) -> &'static str {
    if tab.running_count > 0 {
        return SessionState::Running.as_str();
    }
    latest
        .map(|record| record.state.as_str())
        .unwrap_or(SessionState::ExitedUnrecorded.as_str())
}

fn tab_title(tab: &TabGroup) -> String {
    if !tab.title.is_empty() {
        tab.title.clone()
    } else {
        match tab.kind {
            SessionKind::Human => "pwsh".to_string(),
            SessionKind::Codex => "Codex".to_string(),
        }
    }
}

/// The session a tab's screen should come from: a running one
/// when there is one (most recent), else the latest session.
fn screen_session<'a>(snapshot: &'a Snapshot, tab: &TabGroup) -> Option<&'a SessionRecord> {
    let mut sessions: Vec<&SessionRecord> = snapshot
        .records
        .iter()
        .filter(|record| tab_id_for(record) == tab.tab_id)
        .collect();
    sessions.sort_by_key(|record| record.created_ms);
    sessions
        .iter()
        .rev()
        .find(|record| record.state == SessionState::Running)
        .copied()
        .or_else(|| snapshot.record(&tab.latest_session_id))
        .or_else(|| sessions.last().copied())
}

fn tab_value(snapshot: &Snapshot, tab: &TabGroup) -> Value {
    let latest = snapshot.record(&tab.latest_session_id);
    let session_count = snapshot
        .records
        .iter()
        .filter(|record| tab_id_for(record) == tab.tab_id)
        .count();
    obj(vec![
        ("tab_id", s(tab.tab_id.clone())),
        ("project_id", s(tab.project_id.clone())),
        ("project_name", s(snapshot.project_name(&tab.project_id))),
        ("kind", s(tab.kind.as_str())),
        ("title", s(tab_title(tab))),
        ("visible", Value::Bool(tab.visible)),
        ("state", s(tab_state(tab, latest))),
        ("running_count", i(tab.running_count as i64)),
        ("session_count", i(session_count as i64)),
        ("folded_count", i(tab.folded_count as i64)),
        ("latest_session_id", s(tab.latest_session_id.clone())),
        (
            "session_ids",
            Value::Array(tab.session_ids.iter().map(|id| s(id.clone())).collect()),
        ),
        ("codex_thread_id", opt_s(&tab.codex_thread_id)),
        ("cwd", latest.map(|r| opt_s(&r.cwd)).unwrap_or(Value::Null)),
        (
            "command",
            latest.map(|r| opt_s(&r.command)).unwrap_or(Value::Null),
        ),
        (
            "rewritten_command",
            latest
                .map(|r| opt_s(&r.rewritten_command))
                .unwrap_or(Value::Null),
        ),
        (
            "tty",
            latest.map(|r| Value::Bool(r.tty)).unwrap_or(Value::Null),
        ),
        (
            "lease_owner",
            latest.map(|r| opt_s(&r.lease_owner)).unwrap_or(Value::Null),
        ),
        (
            "created_at_ms",
            latest.map(|r| i(r.created_ms)).unwrap_or(Value::Null),
        ),
        (
            "finished_at_ms",
            latest
                .and_then(|r| {
                    if r.finished_ms > 0 {
                        Some(i(r.finished_ms))
                    } else {
                        None
                    }
                })
                .unwrap_or(Value::Null),
        ),
        (
            "exit_code",
            latest.map(|r| opt_i(r.exit_code)).unwrap_or(Value::Null),
        ),
        ("latest_activity_ms", i(tab.latest_activity_ms)),
    ])
}

fn history_value(record: &HistoryRecord) -> Value {
    obj(vec![
        ("id", s(record.id.clone())),
        ("ts_ms", i(record.ts_ms)),
        ("project_id", s(record.project_id.clone())),
        ("tab_id", s(record.tab_id.clone())),
        (
            "source",
            s(if record.source == "manual" {
                "human"
            } else {
                &record.source
            }),
        ),
        ("shell", s(record.shell.clone())),
        ("cwd", s(record.cwd_before.clone())),
        ("command", s(record.command.clone())),
        ("rewritten_command", opt_s(&record.rewritten_command)),
        ("exit_code", opt_i(record.exit_code.map(|code| code as i64))),
        ("pinned", Value::Bool(record.pinned)),
    ])
}

fn envelope(snapshot: &Snapshot, fields: Vec<(&str, Value)>) -> Value {
    let mut all = vec![
        ("source", s(snapshot.source())),
        ("core_running", Value::Bool(snapshot.from_core)),
        ("generated_at_ms", i(now_ms())),
        (
            "warnings",
            Value::Array(snapshot.warnings.iter().map(|w| s(w.clone())).collect()),
        ),
    ];
    all.extend(fields);
    obj(all)
}

fn arg_str<'a>(args: &'a Value, key: &str) -> Result<Option<&'a str>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Str(text)) => Ok(Some(text)),
        Some(_) => Err(format!("argument {key} must be a string")),
    }
}

fn arg_lines(args: &Value, key: &str, default: usize, max: usize) -> Result<usize, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(value) => {
            let number = value
                .as_int()
                .ok_or_else(|| format!("argument {key} must be an integer"))?;
            if number < 0 {
                return Err(format!("argument {key} must not be negative"));
            }
            Ok((number as usize).min(max))
        }
    }
}

impl McpServer {
    fn tool_list_projects(&mut self, _args: &Value) -> Result<Value, String> {
        let snapshot = self.snapshot();
        // Definitions first, then projects only sessions know
        // about (Codex executions can register a project the GUI
        // never defined). Identity matching folds case and
        // display names, like the GUI's duplicate merge.
        let mut projects: Vec<ProjectDef> = snapshot.projects.clone();
        for record in &snapshot.records {
            let known = projects.iter().any(|p| p.matches_key(&record.project_id));
            if !known && !record.project_id.is_empty() {
                projects.push(ProjectDef {
                    project_id: record.project_id.clone(),
                    name: String::new(),
                    cwd: record.cwd.clone(),
                    aliases: Vec::new(),
                });
            }
        }
        // Session-only projects can still duplicate each other
        // (or a definition) under folded identity.
        merge_duplicate_project_defs(&mut projects);

        let values: Vec<Value> = projects
            .iter()
            .map(|project| {
                let tabs: Vec<&TabGroup> = snapshot
                    .tabs
                    .iter()
                    .filter(|tab| snapshot.same_project(&tab.project_id, &project.project_id))
                    .collect();
                let running_tabs = tabs.iter().filter(|tab| tab.running_count > 0).count();
                let running_sessions: usize = tabs.iter().map(|tab| tab.running_count).sum();
                obj(vec![
                    ("project_id", s(project.project_id.clone())),
                    ("name", s(project.display_name())),
                    ("root", opt_s(&project.cwd)),
                    ("tab_count", i(tabs.len() as i64)),
                    ("running_tab_count", i(running_tabs as i64)),
                    ("running_session_count", i(running_sessions as i64)),
                ])
            })
            .collect();
        Ok(envelope(
            &snapshot,
            vec![("projects", Value::Array(values))],
        ))
    }

    fn tool_list_tabs(&mut self, args: &Value) -> Result<Value, String> {
        let project = arg_str(args, "project_id")?.map(|text| text.to_string());
        let snapshot = self.snapshot();
        let canonical = project
            .as_deref()
            .map(|reference| snapshot.resolve_project(reference));
        let values: Vec<Value> = snapshot
            .tabs
            .iter()
            .filter(|tab| match &canonical {
                Some(project_id) => snapshot.same_project(&tab.project_id, project_id),
                None => true,
            })
            .map(|tab| tab_value(&snapshot, tab))
            .collect();
        Ok(envelope(&snapshot, vec![("tabs", Value::Array(values))]))
    }

    fn tool_get_tab_screen(&mut self, args: &Value) -> Result<Value, String> {
        let tab_id = arg_str(args, "tab_id")?
            .ok_or("argument tab_id is required")?
            .to_string();
        let session_id = arg_str(args, "session_id")?.map(|text| text.to_string());
        let lines = arg_lines(args, "lines", 100, 500)?;
        let snapshot = self.snapshot();
        let tab = snapshot
            .tab(&tab_id)
            .ok_or_else(|| format!("unknown tab_id {tab_id}; call list_tabs first"))?
            .clone();
        let record = match &session_id {
            Some(id) => snapshot
                .record(id)
                .filter(|record| tab_id_for(record) == tab.tab_id)
                .ok_or_else(|| format!("session {id} does not belong to tab {tab_id}"))?
                .clone(),
            None => screen_session(&snapshot, &tab)
                .ok_or_else(|| format!("tab {tab_id} has no sessions"))?
                .clone(),
        };
        let screen = self.screen(&snapshot, &record, lines);
        Ok(envelope(
            &snapshot,
            vec![
                ("tab", tab_value(&snapshot, &tab)),
                ("session_id", s(record.session_id.clone())),
                ("session_state", s(record.state.as_str())),
                ("screen", screen.to_value()),
            ],
        ))
    }

    fn tool_list_history(&mut self, args: &Value) -> Result<Value, String> {
        let project = arg_str(args, "project_id")?.map(|text| text.to_string());
        let tab_id = arg_str(args, "tab_id")?.map(|text| text.to_string());
        let query = arg_str(args, "query")?.unwrap_or("").to_string();
        let source = arg_str(args, "source")?.unwrap_or("").to_string();
        let limit = arg_lines(args, "limit", 50, 200)?;
        let source_filter = match source.as_str() {
            "" => "",
            "human" | "manual" => "manual",
            "codex" => "codex",
            other => {
                return Err(format!(
                    "argument source must be human or codex, not {other}"
                ))
            }
        };
        let snapshot = self.snapshot();
        let canonical = project
            .as_deref()
            .map(|reference| snapshot.resolve_project(reference));
        let accepted_tab_ids: Vec<String> = match &tab_id {
            Some(id) => {
                let tab = snapshot
                    .tab(id)
                    .ok_or_else(|| format!("unknown tab_id {id}; call list_tabs first"))?;
                let mut ids = vec![tab.tab_id.clone()];
                ids.extend(tab.session_ids.iter().cloned());
                ids
            }
            None => Vec::new(),
        };
        let records = self
            .history_records(snapshot.from_core)
            .or_else(|_| self.history_records(false))?;
        let fetched = records.len();
        let mut hits: Vec<&HistoryRecord> = search_history(&records, &query, source_filter)
            .into_iter()
            .filter(|record| match &canonical {
                Some(project_id) => snapshot.same_project(&record.project_id, project_id),
                None => true,
            })
            .filter(|record| {
                accepted_tab_ids.is_empty()
                    || accepted_tab_ids.iter().any(|id| id == &record.tab_id)
            })
            .collect();
        // Newest first for LLM consumption; the GUI's
        // pinned-first order is a display concern.
        hits.sort_by(|a, b| b.ts_ms.cmp(&a.ts_ms).then_with(|| b.id.cmp(&a.id)));
        let total = hits.len();
        let values: Vec<Value> = hits.into_iter().take(limit).map(history_value).collect();
        Ok(envelope(
            &snapshot,
            vec![
                ("history", Value::Array(values)),
                ("returned", i(total.min(limit) as i64)),
                ("matched", i(total as i64)),
                (
                    "truncated",
                    Value::Bool(total > limit || fetched >= HISTORY_FETCH_LIMIT as usize),
                ),
            ],
        ))
    }

    fn tool_get_status(&mut self, args: &Value) -> Result<Value, String> {
        let screen_lines = arg_lines(args, "screen_lines", 20, 100)?;
        let snapshot = self.snapshot();
        // Latest history command per tab, so a running human
        // shell (whose ledger command is empty) still shows what
        // it last ran. History failure degrades to no annotation.
        let history = self
            .history_records(snapshot.from_core)
            .or_else(|_| self.history_records(false))
            .unwrap_or_default();
        let last_command = |tab: &TabGroup| -> Option<&HistoryRecord> {
            history
                .iter()
                .filter(|record| {
                    record.tab_id == tab.tab_id
                        || tab.session_ids.iter().any(|id| id == &record.tab_id)
                })
                .max_by_key(|record| record.ts_ms)
        };
        let mut running: Vec<Value> = Vec::new();
        for tab in snapshot.tabs.iter().filter(|tab| tab.running_count > 0) {
            let mut fields = match tab_value(&snapshot, tab) {
                Value::Object(fields) => fields,
                _ => Vec::new(),
            };
            if let Some(record) = last_command(tab) {
                fields.push((
                    "last_history_command".to_string(),
                    s(record.command.clone()),
                ));
                fields.push(("last_history_ts_ms".to_string(), i(record.ts_ms)));
            }
            if screen_lines > 0 {
                if let Some(record) = screen_session(&snapshot, tab).cloned() {
                    let screen = self.screen(&snapshot, &record, screen_lines);
                    fields.push(("screen".to_string(), screen.to_value()));
                }
            }
            running.push(Value::Object(fields));
        }
        let mut finished: Vec<&TabGroup> = snapshot
            .tabs
            .iter()
            .filter(|tab| tab.running_count == 0)
            .collect();
        finished.sort_by_key(|tab| std::cmp::Reverse(tab.latest_activity_ms));
        let recent: Vec<Value> = finished
            .into_iter()
            .take(10)
            .map(|tab| tab_value(&snapshot, tab))
            .collect();
        let project_count = {
            let mut ids: Vec<String> = snapshot
                .projects
                .iter()
                .map(|p| p.project_id.clone())
                .collect();
            for tab in &snapshot.tabs {
                if !ids
                    .iter()
                    .any(|id| snapshot.same_project(&tab.project_id, id))
                {
                    ids.push(tab.project_id.clone());
                }
            }
            ids.len()
        };
        Ok(envelope(
            &snapshot,
            vec![
                ("project_count", i(project_count as i64)),
                ("tab_count", i(snapshot.tabs.len() as i64)),
                ("running", Value::Array(running)),
                ("recently_finished", Value::Array(recent)),
            ],
        ))
    }

    fn call_tool(&mut self, name: &str, args: &Value) -> Result<Value, String> {
        match name {
            "list_projects" => self.tool_list_projects(args),
            "list_tabs" => self.tool_list_tabs(args),
            "get_tab_screen" => self.tool_get_tab_screen(args),
            "list_history" => self.tool_list_history(args),
            "get_status" => self.tool_get_status(args),
            other => Err(format!("unknown tool {other}")),
        }
    }
}

fn tool_definitions() -> Value {
    let read_only = obj(vec![
        ("readOnlyHint", Value::Bool(true)),
        ("destructiveHint", Value::Bool(false)),
        ("idempotentHint", Value::Bool(true)),
        ("openWorldHint", Value::Bool(false)),
    ]);
    let schema = |properties: Vec<(&str, Value)>, required: Vec<&str>| {
        obj(vec![
            ("type", s("object")),
            ("properties", obj(properties)),
            (
                "required",
                Value::Array(required.iter().map(|name| s(*name)).collect()),
            ),
            ("additionalProperties", Value::Bool(false)),
        ])
    };
    let string_prop =
        |description: &str| obj(vec![("type", s("string")), ("description", s(description))]);
    let int_prop = |description: &str, minimum: i64, maximum: i64| {
        obj(vec![
            ("type", s("integer")),
            ("description", s(description)),
            ("minimum", i(minimum)),
            ("maximum", i(maximum)),
        ])
    };
    let tool = |name: &str, description: &str, input_schema: Value| {
        obj(vec![
            ("name", s(name)),
            ("description", s(description)),
            ("inputSchema", input_schema),
            ("annotations", read_only.clone()),
        ])
    };
    Value::Array(vec![
        tool(
            "get_status",
            "Read-only. What is running right now across all TermLink projects and tabs, \
             with the last screen lines of each running tab, plus recently finished tabs. \
             Start here to see the current situation.",
            schema(
                vec![(
                    "screen_lines",
                    int_prop(
                        "Screen lines to include per running tab (default 20, 0 disables)",
                        0,
                        100,
                    ),
                )],
                vec![],
            ),
        ),
        tool(
            "list_projects",
            "Read-only. List TermLink projects with display name, root directory, \
             tab count and running counts.",
            schema(vec![], vec![]),
        ),
        tool(
            "list_tabs",
            "Read-only. List tabs (human shells and Codex execution groups), optionally \
             for one project. Includes state, cwd, command (original and rewritten for \
             Codex), lease owner, timestamps and exit code. Use tab_id with \
             get_tab_screen and list_history.",
            schema(
                vec![(
                    "project_id",
                    string_prop("Project id or display name to filter by"),
                )],
                vec![],
            ),
        ),
        tool(
            "get_tab_screen",
            "Read-only. Current screen text of one tab (visible screen plus recent \
             scrollback), from Core's live terminal state. When Core is not running \
             the screen is unavailable unless an output body was recorded earlier. \
             Screen content may contain sensitive text; it is returned only over \
             this local stdio connection and never persisted by this server.",
            schema(
                vec![
                    ("tab_id", string_prop("Tab id from list_tabs")),
                    (
                        "session_id",
                        string_prop(
                            "Optional session within the tab; defaults to the running or latest session",
                        ),
                    ),
                    (
                        "lines",
                        int_prop("Maximum lines to return from the tail (default 100)", 1, 500),
                    ),
                ],
                vec!["tab_id"],
            ),
        ),
        tool(
            "list_history",
            "Read-only. Command history, newest first, filterable by project, tab, \
             search text and source (human or codex). Includes command, cwd, \
             timestamp and exit code. Commands excluded by the recording filter \
             were never stored and cannot appear here.",
            schema(
                vec![
                    (
                        "project_id",
                        string_prop("Project id or display name to filter by"),
                    ),
                    ("tab_id", string_prop("Tab id from list_tabs to filter by")),
                    (
                        "query",
                        string_prop("Case-insensitive substring match on command, project and cwd"),
                    ),
                    (
                        "source",
                        obj(vec![
                            ("type", s("string")),
                            ("enum", Value::Array(vec![s("human"), s("codex")])),
                            ("description", s("Only human or only Codex commands")),
                        ]),
                    ),
                    (
                        "limit",
                        int_prop("Maximum records to return (default 50)", 1, 200),
                    ),
                ],
                vec![],
            ),
        ),
    ])
}

impl McpServer {
    /// Handle one JSON-RPC line. Returns the response line, or
    /// `None` for notifications.
    pub fn handle_line(&mut self, line: &str) -> Option<String> {
        let message = match parse_json(line) {
            Ok(message) => message,
            Err(_) => {
                return Some(rpc_error(Value::Null, -32700, "parse error").to_json());
            }
        };
        let id = message.get("id").cloned();
        let method = message.get("method").and_then(|m| m.as_str()).unwrap_or("");
        if method.is_empty() {
            // A response from the client, or garbage: only answer
            // when it carries an id we can echo.
            return id.map(|id| rpc_error(id, -32600, "invalid request").to_json());
        }
        if id.is_none() {
            // Notification (initialized, cancelled, ...): no reply.
            return None;
        }
        let id = id.unwrap();
        let params = message.get("params").cloned().unwrap_or(Value::Null);
        let response = match method {
            "initialize" => {
                let requested = params
                    .get("protocolVersion")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let version = if SUPPORTED_PROTOCOLS.contains(&requested) {
                    requested
                } else {
                    SUPPORTED_PROTOCOLS[0]
                };
                rpc_result(
                    id,
                    obj(vec![
                        ("protocolVersion", s(version)),
                        (
                            "capabilities",
                            obj(vec![(
                                "tools",
                                obj(vec![("listChanged", Value::Bool(false))]),
                            )]),
                        ),
                        (
                            "serverInfo",
                            obj(vec![
                                ("name", s("termlink")),
                                ("version", s(env!("CARGO_PKG_VERSION"))),
                            ]),
                        ),
                        (
                            "instructions",
                            s(
                                "Read-only view of TermLink projects, tabs, tab screens and \
                               command history. Start with get_status. Results carry \
                               source=core for live state or source=files for saved data \
                               when Core is not running. No tool can send input, run \
                               commands or interrupt sessions.",
                            ),
                        ),
                    ]),
                )
            }
            "ping" => rpc_result(id, obj(vec![])),
            "tools/list" => rpc_result(id, obj(vec![("tools", tool_definitions())])),
            "tools/call" => {
                let name = params.get("name").and_then(|v| v.as_str()).unwrap_or("");
                let args = params
                    .get("arguments")
                    .cloned()
                    .unwrap_or_else(|| obj(vec![]));
                if !matches!(args, Value::Object(_)) {
                    rpc_error(id, -32602, "arguments must be an object")
                } else {
                    match self.call_tool(name, &args) {
                        Ok(result) => rpc_result(
                            id,
                            obj(vec![
                                (
                                    "content",
                                    Value::Array(vec![obj(vec![
                                        ("type", s("text")),
                                        ("text", s(result.to_json_pretty())),
                                    ])]),
                                ),
                                ("structuredContent", result),
                                ("isError", Value::Bool(false)),
                            ]),
                        ),
                        Err(message) => {
                            // Unknown tool is a protocol-level
                            // error; everything else is a tool
                            // error the model can react to.
                            if message.starts_with("unknown tool") {
                                rpc_error(id, -32602, &message)
                            } else {
                                rpc_result(
                                    id,
                                    obj(vec![
                                        (
                                            "content",
                                            Value::Array(vec![obj(vec![
                                                ("type", s("text")),
                                                ("text", s(message)),
                                            ])]),
                                        ),
                                        ("isError", Value::Bool(true)),
                                    ]),
                                )
                            }
                        }
                    }
                }
            }
            _ => rpc_error(id, -32601, &format!("method not found: {method}")),
        };
        Some(response.to_json())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_data_dir(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("termlink-mcp-test-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("core")).unwrap();
        dir
    }

    fn record(
        session_id: &str,
        kind: SessionKind,
        state: SessionState,
        created_ms: i64,
    ) -> SessionRecord {
        SessionRecord {
            session_id: session_id.into(),
            kind,
            project_id: "proj-a".into(),
            state,
            cwd: "C:\\work\\a".into(),
            command: if kind == SessionKind::Codex {
                "cargo test".into()
            } else {
                String::new()
            },
            rewritten_command: String::new(),
            execution_id: format!("exec-{session_id}"),
            codex_thread_id: if kind == SessionKind::Codex {
                "thread-1".into()
            } else {
                String::new()
            },
            created_ms,
            finished_ms: if state == SessionState::Running {
                0
            } else {
                created_ms + 1000
            },
            exit_code: if state == SessionState::Running {
                None
            } else {
                Some(0)
            },
            lease_owner: match kind {
                SessionKind::Human => "human".into(),
                SessionKind::Codex => "codex".into(),
            },
            tty: false,
            title: String::new(),
            tab_id: if kind == SessionKind::Human {
                format!("human:{session_id}")
            } else {
                String::new()
            },
            awaiting_input: false,
        }
    }

    /// Server with an unreachable Core pipe and seeded saved data,
    /// exercising the file fallback end to end.
    fn seeded_server(name: &str) -> (McpServer, PathBuf) {
        let dir = temp_data_dir(name);
        let mut ledger = Ledger::load(Some(&dir));
        ledger.upsert(record("h1", SessionKind::Human, SessionState::Running, 100));
        ledger.upsert(record("c1", SessionKind::Codex, SessionState::Exited, 200));
        std::fs::write(
            dir.join("core").join("tab-state.jsonl"),
            "{\"kind\":\"project\",\"project_id\":\"proj-a\",\"name\":\"Alpha\",\"cwd\":\"C:\\\\work\\\\a\"}\n",
        )
        .unwrap();
        let store = DataStore::new(dir.clone(), "core");
        store
            .append_history(&HistoryRecord {
                id: "hist-1".into(),
                ts_ms: 150,
                project_id: "proj-a".into(),
                tab_id: "human:h1".into(),
                shell: "pwsh".into(),
                cwd_before: "C:\\work\\a".into(),
                command: "git status".into(),
                rewritten_command: String::new(),
                exit_code: Some(0),
                source: "manual".into(),
                pinned: false,
            })
            .unwrap();
        store
            .append_chunk(&ChunkRecord::Data {
                execution_id: "exec-c1".into(),
                seq: 1,
                stream: "stdout".into(),
                data: b"\x1b[32msaved-marker\x1b[0m\r\nsecond line\r\n".to_vec(),
            })
            .unwrap();
        let server = McpServer::new(McpOptions {
            pipe_name: format!(r"\\.\pipe\termlink-mcp-test-absent-{}", std::process::id()),
            data_dir: Some(dir.clone()),
        });
        (server, dir)
    }

    fn call(server: &mut McpServer, line: &str) -> Value {
        let response = server.handle_line(line).expect("response");
        parse_json(&response).expect("response parses")
    }

    fn tool_result(server: &mut McpServer, name: &str, arguments: &str) -> Value {
        let response = call(
            server,
            &format!(
                "{{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/call\",\"params\":{{\"name\":\"{name}\",\"arguments\":{arguments}}}}}"
            ),
        );
        assert_eq!(
            response.get("result").and_then(|r| r.get("isError")),
            Some(&Value::Bool(false)),
            "{response:?}"
        );
        response
            .get("result")
            .and_then(|r| r.get("structuredContent"))
            .cloned()
            .expect("structuredContent")
    }

    #[test]
    fn initialize_negotiates_and_lists_tools() {
        let (mut server, dir) = seeded_server("init");
        let response = call(
            &mut server,
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"test","version":"0"}}}"#,
        );
        let result = response.get("result").unwrap();
        assert_eq!(
            result.get("protocolVersion").and_then(|v| v.as_str()),
            Some("2025-03-26")
        );
        assert_eq!(
            result
                .get("serverInfo")
                .and_then(|info| info.get("name"))
                .and_then(|v| v.as_str()),
            Some("termlink")
        );
        // Notification: no response.
        assert!(server
            .handle_line(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#)
            .is_none());
        let response = call(
            &mut server,
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#,
        );
        let tools = response
            .get("result")
            .and_then(|r| r.get("tools"))
            .cloned()
            .unwrap();
        let Value::Array(tools) = tools else {
            panic!("tools not array")
        };
        let names: Vec<&str> = tools
            .iter()
            .filter_map(|tool| tool.get("name").and_then(|v| v.as_str()))
            .collect();
        assert_eq!(
            names,
            vec![
                "get_status",
                "list_projects",
                "list_tabs",
                "get_tab_screen",
                "list_history"
            ]
        );
        for tool in &tools {
            assert_eq!(
                tool.get("annotations").and_then(|a| a.get("readOnlyHint")),
                Some(&Value::Bool(true))
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unknown_method_and_bad_input_are_errors() {
        let (mut server, dir) = seeded_server("errors");
        let response = call(
            &mut server,
            r#"{"jsonrpc":"2.0","id":"x","method":"resources/list"}"#,
        );
        assert_eq!(
            response
                .get("error")
                .and_then(|e| e.get("code"))
                .and_then(|v| v.as_int()),
            Some(-32601)
        );
        assert_eq!(response.get("id").and_then(|v| v.as_str()), Some("x"));
        let response = call(&mut server, "not json");
        assert_eq!(
            response
                .get("error")
                .and_then(|e| e.get("code"))
                .and_then(|v| v.as_int()),
            Some(-32700)
        );
        let response = call(
            &mut server,
            r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"send_input","arguments":{}}}"#,
        );
        assert_eq!(
            response
                .get("error")
                .and_then(|e| e.get("code"))
                .and_then(|v| v.as_int()),
            Some(-32602)
        );
        // Bad arguments are a tool error, not a protocol error.
        let response = call(
            &mut server,
            r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"get_tab_screen","arguments":{}}}"#,
        );
        assert_eq!(
            response.get("result").and_then(|r| r.get("isError")),
            Some(&Value::Bool(true))
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn file_fallback_answers_projects_tabs_history_and_saved_screen() {
        let (mut server, dir) = seeded_server("fallback");
        let projects = tool_result(&mut server, "list_projects", "{}");
        assert_eq!(
            projects.get("source").and_then(|v| v.as_str()),
            Some("files")
        );
        assert_eq!(projects.get("core_running"), Some(&Value::Bool(false)));
        let Value::Array(list) = projects.get("projects").cloned().unwrap() else {
            panic!("projects not array")
        };
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].get("name").and_then(|v| v.as_str()), Some("Alpha"));
        assert_eq!(list[0].get("tab_count").and_then(|v| v.as_int()), Some(2));

        let tabs = tool_result(&mut server, "list_tabs", r#"{"project_id":"alpha"}"#);
        let Value::Array(list) = tabs.get("tabs").cloned().unwrap() else {
            panic!("tabs not array")
        };
        assert_eq!(list.len(), 2);
        // Without Core, the formerly running human tab is
        // reported as exited_unrecorded, never as live.
        let human = list
            .iter()
            .find(|tab| tab.get("kind").and_then(|v| v.as_str()) == Some("human"))
            .unwrap();
        assert_eq!(
            human.get("state").and_then(|v| v.as_str()),
            Some("exited_unrecorded")
        );

        let history = tool_result(
            &mut server,
            "list_history",
            r#"{"tab_id":"human:h1","source":"human"}"#,
        );
        let Value::Array(list) = history.get("history").cloned().unwrap() else {
            panic!("history not array")
        };
        assert_eq!(list.len(), 1);
        assert_eq!(
            list[0].get("command").and_then(|v| v.as_str()),
            Some("git status")
        );
        assert_eq!(
            list[0].get("source").and_then(|v| v.as_str()),
            Some("human")
        );

        // Codex tab screen falls back to the recorded chunk body,
        // ANSI stripped, and says it is not live.
        let screen = tool_result(
            &mut server,
            "get_tab_screen",
            r#"{"tab_id":"codex:proj-a:thread-1","lines":10}"#,
        );
        let screen = screen.get("screen").cloned().unwrap();
        assert_eq!(screen.get("available"), Some(&Value::Bool(true)));
        let text = screen.get("text").and_then(|v| v.as_str()).unwrap();
        assert!(text.contains("saved-marker"), "{text}");
        assert!(!text.contains('\u{1b}'), "{text}");

        // Human tab has no saved body: explicit unavailability.
        let screen = tool_result(&mut server, "get_tab_screen", r#"{"tab_id":"human:h1"}"#);
        let screen = screen.get("screen").cloned().unwrap();
        assert_eq!(screen.get("available"), Some(&Value::Bool(false)));
        assert!(screen
            .get("reason")
            .and_then(|v| v.as_str())
            .unwrap()
            .contains("Core is not running"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn status_summary_uses_saved_state_without_core() {
        let (mut server, dir) = seeded_server("status");
        let status = tool_result(&mut server, "get_status", "{}");
        assert_eq!(status.get("source").and_then(|v| v.as_str()), Some("files"));
        let Value::Array(running) = status.get("running").cloned().unwrap() else {
            panic!("running not array")
        };
        assert!(running.is_empty());
        let Value::Array(recent) = status.get("recently_finished").cloned().unwrap() else {
            panic!("recent not array")
        };
        assert_eq!(recent.len(), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn duplicate_project_defs_merge_like_the_gui() {
        // The 2026-12-25 report: stored definitions "TermLink"
        // and "termlink" listed as two projects through MCP
        // while the GUI merged them. A renamed project whose
        // display name collides with another id merges too.
        let defs = parse_project_defs(
            "{\"kind\":\"project\",\"project_id\":\"TermLink\",\"name\":\"\",\"cwd\":\"\"}\n\
             {\"kind\":\"project\",\"project_id\":\"termlink\",\"name\":\"\",\"cwd\":\"C:\\\\work\\\\t\"}\n\
             {\"kind\":\"project\",\"project_id\":\"Project 1\",\"name\":\"CodexBridge\",\"cwd\":\"C:\\\\work\\\\c\"}\n\
             {\"kind\":\"project\",\"project_id\":\"codexbridge\",\"name\":\"\",\"cwd\":\"\"}\n\
             {\"kind\":\"project\",\"project_id\":\"Other\",\"name\":\"\",\"cwd\":\"\"}\n",
        );
        assert_eq!(defs.len(), 3, "{defs:?}");
        assert_eq!(defs[0].project_id, "TermLink");
        // Empty survivor root is filled from the absorbed def.
        assert_eq!(defs[0].cwd, "C:\\work\\t");
        assert!(defs[0].matches_key("termlink"));
        assert_eq!(defs[1].project_id, "Project 1");
        assert_eq!(defs[1].display_name(), "CodexBridge");
        assert!(defs[1].matches_key("CODEXBRIDGE"));

        // Tabs/history recorded under an absorbed id resolve to
        // the survivor, from either side of the comparison.
        let snapshot = Snapshot {
            from_core: false,
            warnings: Vec::new(),
            records: Vec::new(),
            tabs: Vec::new(),
            projects: defs,
        };
        assert_eq!(snapshot.resolve_project("termlink"), "TermLink");
        assert_eq!(snapshot.resolve_project("CodexBridge"), "Project 1");
        assert!(snapshot.same_project("termlink", "TermLink"));
        assert!(snapshot.same_project("codexbridge", "Project 1"));
        assert!(!snapshot.same_project("Other", "TermLink"));
        assert_eq!(snapshot.project_name("termlink"), "TermLink");
    }

    #[test]
    fn json_value_round_trips_nested_japanese() {
        let value = obj(vec![
            ("text", s("日本語\n\"引用\"")),
            (
                "list",
                Value::Array(vec![i(1), Value::Bool(true), Value::Null]),
            ),
            ("nested", obj(vec![("x", Value::Float(1.5))])),
        ]);
        let parsed = parse_json(&value.to_json()).unwrap();
        assert_eq!(parsed, value);
        assert!(parse_json("{\"a\":}").is_err());
        assert!(parse_json("[1,2").is_err());
    }

    #[test]
    fn strip_ansi_and_cap() {
        assert_eq!(strip_ansi(b"a\x1b[31mred\x1b[0m\r\nb"), "ared\nb");
        assert_eq!(
            strip_ansi(b"progress 10%\rprogress 20%\r\n"),
            "progress 20%\n"
        );
        let long = "x\n".repeat(MAX_SCREEN_BYTES);
        let (capped, truncated) = cap_screen_text(&long);
        assert!(truncated);
        assert!(capped.len() <= MAX_SCREEN_BYTES);
    }
}

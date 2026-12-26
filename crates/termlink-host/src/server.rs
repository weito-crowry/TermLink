//! Core server: session ownership, registry and IPC dispatch
//! (design v2.1 sections 3-5).
//!
//! Core owns human ConPTY sessions so they survive GUI restarts,
//! accepts Codex session registrations from Proxy connections
//! (full Proxy-Core integration is N2; the receiving protocol is
//! defined here), keeps authoritative VT state per session, and
//! exits when no session is running and no GUI is connected.
//! Core never launches Codex commands itself: execution stays
//! under Codex approval/sandbox in the Proxy.

use std::collections::{HashMap, VecDeque};
use std::io;
use std::path::PathBuf;
use std::sync::mpsc::{channel, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use termlink_core::json::{base64_decode, base64_encode, encode_object, JsonObject, JsonValue};
use termlink_core::settings::settings_path;
use termlink_core::{
    delete_startup_script, delete_tab_restore, filter_history_by_tab_ids, load_settings,
    load_tab_restore, resolve_restore_cwd, safe_tab_file_stem, save_tab_restore, search_history,
    startup_script_for, tab_restore_path, AppSettings, DataStore, HistoryRecord, TabRestoreState,
    SECRET_ENV_PATTERNS,
};
use termlink_terminal::{Session, SessionConfig, TerminalSize};

use crate::job::JobGuard;
use crate::ledger::{now_ms, Ledger, SessionKind, SessionRecord, SessionState};
use crate::pipe::{self, PipeConnection, PipeListener};
use crate::protocol::{
    field_int, field_str, int_value, mcp_method_allowed, proxy_method_allowed, read_frame,
    str_value, write_frame, Role, PROTOCOL_VERSION,
};
use crate::tabs::{aggregate_tabs, apply_tab_title, restart_source, tab_id_for, TabConfig};
use crate::vt::VtState;

#[derive(Debug, Clone)]
pub struct CoreOptions {
    pub pipe_name: String,
    pub data_dir: Option<PathBuf>,
    /// Human input lease TTL (N4). Provisional value; renewed by
    /// human input while the lease is held.
    pub lease_ttl: Duration,
    /// Exit after this long with no running session and no GUI
    /// connection. Zero disables idle exit.
    pub idle_exit: Duration,
}

impl Default for CoreOptions {
    fn default() -> Self {
        CoreOptions {
            pipe_name: pipe::DEFAULT_PIPE_NAME.to_string(),
            data_dir: None,
            lease_ttl: Duration::from_secs(120),
            idle_exit: Duration::from_secs(30),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CoreOutcome {
    /// Ran and shut down cleanly (idle exit or GUI shutdown).
    Stopped,
    /// Another Core already holds the instance; nothing to do.
    AlreadyRunning,
}

struct HumanSession {
    session: Session,
    _job: Option<JobGuard>,
}

/// One Codex stdin delivery held while a human holds the lease
/// (experiment X2). Held input is never auto-sent, not even on
/// lease release or epoch match (review 1799): a human decides
/// per item, because the prompt may have moved without any
/// input delivery (timeout, async transition).
#[derive(Debug, Clone)]
struct HeldInput {
    id: u64,
    epoch: u64,
    data: Vec<u8>,
    eof: bool,
    created_ms: i64,
}

struct LiveSession {
    kind: SessionKind,
    vt: VtState,
    human: Option<HumanSession>,
    /// Per-session token issued to the registering Proxy.
    token: Option<String>,
    /// Control messages waiting for the Proxy to poll.
    control_queue: VecDeque<String>,
    /// Input lease owner: "codex" or "human" (design 5.3, N4).
    lease_owner: String,
    lease_expires: Option<Instant>,
    /// Input epoch: advances on every delivered input, so held
    /// items carry the generation they were aimed at.
    epoch: u64,
    held: Vec<HeldInput>,
    next_held_id: u64,
    /// Bare shell/REPL command: injected lines become new
    /// commands, so lease acquisition needs explicit confirmation.
    interactive: bool,
    /// Shell-integration history inbox ingestion cursor (M4):
    /// bytes already consumed and a trailing partial line.
    history_offset: u64,
    history_partial: String,
    /// Codex TTY-inherited execution (M6): registered for the
    /// automatic tab and interrupt, but stdio is inherited by
    /// the child, so lease input cannot be injected.
    tty: bool,
}

impl LiveSession {
    fn new(kind: SessionKind, vt: VtState, lease_owner: &str, interactive: bool) -> LiveSession {
        LiveSession {
            kind,
            vt,
            human: None,
            token: None,
            control_queue: VecDeque::new(),
            lease_owner: lease_owner.to_string(),
            lease_expires: None,
            epoch: 0,
            held: Vec::new(),
            next_held_id: 1,
            interactive,
            history_offset: 0,
            history_partial: String::new(),
            tty: false,
        }
    }

    fn lease_expired(&self) -> bool {
        self.lease_owner == "human"
            && self
                .lease_expires
                .map(|expiry| Instant::now() >= expiry)
                .unwrap_or(false)
    }
}

/// Heuristic for commands whose stdin lines execute as new
/// commands (bare shell/REPL). Conservative on purpose: a false
/// positive only adds a confirmation dialog. It cannot prove a
/// command is not input-driven (review 1799), so the GUI lease
/// acquisition itself is always an explicit human action.
pub fn looks_interactive(command: &str) -> bool {
    let mut tokens = command.split_whitespace();
    let Some(first) = tokens.next() else {
        return false;
    };
    let base = first
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or(first)
        .trim_matches(|c| c == '"' || c == '\'')
        .to_ascii_lowercase();
    let base = base.strip_suffix(".exe").unwrap_or(&base);
    if !matches!(
        base,
        "pwsh"
            | "powershell"
            | "cmd"
            | "python"
            | "python3"
            | "py"
            | "node"
            | "deno"
            | "bun"
            | "irb"
            | "ruby"
            | "psql"
            | "sqlite3"
            | "bash"
            | "sh"
            | "zsh"
            | "fish"
    ) {
        return false;
    }
    // Any real argument (script, -Command, -c, file) means the
    // process runs a fixed program; only bare/interactive flags
    // count as a REPL.
    tokens.all(|token| {
        matches!(
            token.to_ascii_lowercase().as_str(),
            "-i" | "--interactive" | "-nologo" | "-noprofile" | "-repl" | "-q" | "--quiet"
        )
    })
}

type EventFrame = Vec<(String, JsonValue)>;

struct Subscriber {
    session_id: String,
    connection_id: u64,
    tx: Sender<EventFrame>,
}

struct CoreState {
    ledger: Ledger,
    sessions: HashMap<String, Arc<Mutex<LiveSession>>>,
    subscribers: Vec<Subscriber>,
    gui_connections: usize,
    next_connection_id: u64,
    shutdown: bool,
    last_activity: Instant,
    next_id: u64,
    sandbox_detected: bool,
    sandbox_account: String,
    data_dir: Option<PathBuf>,
    lease_ttl: Duration,
}

impl CoreState {
    fn touch(&mut self) {
        self.last_activity = Instant::now();
    }

    fn running_sessions(&self) -> usize {
        self.ledger
            .records
            .iter()
            .filter(|record| record.state == SessionState::Running)
            .count()
    }

    fn broadcast(&mut self, session_id: &str, frame: EventFrame) {
        // Global ("*") subscribers receive every event, chunks
        // included: the GUI (N3) holds one event connection for
        // the whole tab space and deduplicates chunks by
        // sequence number against snapshots. Per-session
        // subscribers receive only their session.
        self.subscribers.retain(|subscriber| {
            if subscriber.session_id != session_id && subscriber.session_id != "*" {
                return true;
            }
            subscriber.tx.send(frame.clone()).is_ok()
        });
    }
}

type SharedState = Arc<Mutex<CoreState>>;

fn chunk_event(session_id: &str, seq: u64, stream: &str, data: &[u8]) -> EventFrame {
    vec![
        ("type".into(), str_value("event")),
        ("event".into(), str_value("chunk")),
        ("session_id".into(), str_value(session_id.to_string())),
        ("seq".into(), int_value(seq as i64)),
        ("stream".into(), str_value(stream.to_string())),
        ("data_b64".into(), str_value(base64_encode(data))),
    ]
}

fn session_event(session_id: &str, state: SessionState, exit_code: Option<i64>) -> EventFrame {
    vec![
        ("type".into(), str_value("event")),
        ("event".into(), str_value("session_state")),
        ("session_id".into(), str_value(session_id.to_string())),
        ("state".into(), str_value(state.as_str())),
        (
            "exit_code".into(),
            exit_code.map(int_value).unwrap_or(JsonValue::Null),
        ),
    ]
}

/// Shell-integration prompt state for a human session: true
/// while the shell sits at its prompt waiting for the next
/// command, false while a command runs. Drives the GUI tab
/// status dot (green = waiting for user input).
fn shell_state_event(session_id: &str, awaiting_input: bool) -> EventFrame {
    vec![
        ("type".into(), str_value("event")),
        ("event".into(), str_value("shell_state")),
        ("session_id".into(), str_value(session_id.to_string())),
        ("awaiting_input".into(), JsonValue::Bool(awaiting_input)),
    ]
}

/// Parse one shell-integration inbox line as a shell-state
/// report. Returns Some(awaiting_input) for
/// `{"kind":"shell_state","state":"idle"|"busy"}` lines and
/// None for history records and anything else, so the two
/// record kinds sharing the inbox never mix.
fn shell_state_from_line(line: &str) -> Option<bool> {
    let object = termlink_core::json::decode_object(line).ok()?;
    if object.get("kind").and_then(|v| v.as_str()) != Some("shell_state") {
        return None;
    }
    match object.get("state").and_then(|v| v.as_str()) {
        Some("idle") => Some(true),
        Some("busy") => Some(false),
        _ => None,
    }
}

fn registered_event(record: &SessionRecord) -> EventFrame {
    vec![
        ("type".into(), str_value("event")),
        ("event".into(), str_value("session_registered")),
        ("session_id".into(), str_value(record.session_id.clone())),
        ("kind".into(), str_value(record.kind.as_str())),
        ("project_id".into(), str_value(record.project_id.clone())),
        (
            "codex_thread_id".into(),
            str_value(record.codex_thread_id.clone()),
        ),
        ("command".into(), str_value(record.command.clone())),
        (
            "rewritten_command".into(),
            str_value(record.rewritten_command.clone()),
        ),
        ("cwd".into(), str_value(record.cwd.clone())),
        ("tty".into(), JsonValue::Bool(record.tty)),
        // Automatic tabs must not steal focus (review 1788
        // finding 5); the flag makes that contract explicit for
        // GUI implementations.
        ("focus".into(), JsonValue::Bool(false)),
    ]
}

fn make_token(seed: u64) -> String {
    // Per-session capability token. Not a credential store: it
    // only binds a Proxy connection to the session it registered,
    // on top of the pipe ACL and role separation.
    let mut value = seed ^ (std::process::id() as u64).rotate_left(32) ^ (now_ms() as u64);
    let mut out = String::with_capacity(32);
    for _ in 0..4 {
        value ^= value << 13;
        value ^= value >> 7;
        value ^= value << 17;
        out.push_str(&format!("{value:08x}"));
    }
    out.truncate(32);
    out
}

/// Load settings when a settings file actually exists; tests and
/// first runs without a file keep the caller-provided options.
fn file_settings(data_dir: &Option<PathBuf>) -> Option<AppSettings> {
    let dir = data_dir.as_ref()?;
    if settings_path(dir).exists() {
        Some(load_settings(dir).0)
    } else {
        None
    }
}

fn tab_config_from(settings: &AppSettings) -> TabConfig {
    TabConfig {
        short_lived_ms: settings.short_lived_ms,
        max_finished_tabs: settings.effective_max_finished_tabs(),
        max_sessions_per_tab: settings.max_sessions_per_tab.max(1) as usize,
    }
}

/// Periodic log retention (M7): run once at Core start, then
/// hourly, reloading settings each pass so GUI changes apply
/// without a Core restart. Failures are ignored; recording and
/// relay never depend on cleanup succeeding.
fn spawn_retention_thread(state: SharedState, data_dir: Option<PathBuf>) {
    let Some(dir) = data_dir else { return };
    std::thread::spawn(move || loop {
        let settings = load_settings(&dir).0;
        let store = DataStore::new(dir.clone(), "core");
        let _ = store.apply_log_retention(&settings, std::time::SystemTime::now());
        for _ in 0..3600 {
            if state.lock().unwrap().shutdown {
                return;
            }
            std::thread::sleep(Duration::from_secs(1));
        }
    });
}

/// Run Core until idle exit or GUI shutdown.
pub fn run_core(options: &CoreOptions) -> io::Result<CoreOutcome> {
    let Some(_instance) = pipe::acquire_instance(&options.pipe_name)? else {
        return Ok(CoreOutcome::AlreadyRunning);
    };
    let mut listener = PipeListener::bind(&options.pipe_name)?;
    let state: SharedState = Arc::new(Mutex::new(CoreState {
        ledger: Ledger::load(options.data_dir.as_deref()),
        sessions: HashMap::new(),
        subscribers: Vec::new(),
        gui_connections: 0,
        next_connection_id: 1,
        shutdown: false,
        last_activity: Instant::now(),
        next_id: 1,
        sandbox_detected: listener.sandbox_detected,
        sandbox_account: listener.sandbox_account.clone(),
        data_dir: options.data_dir.clone(),
        lease_ttl: file_settings(&options.data_dir)
            .map(|settings| settings.lease_ttl())
            .unwrap_or(options.lease_ttl),
    }));
    spawn_retention_thread(Arc::clone(&state), options.data_dir.clone());

    let core_resident = file_settings(&options.data_dir)
        .map(|settings| settings.core_resident)
        .unwrap_or(false);
    if !options.idle_exit.is_zero() && !core_resident {
        let idle_state = Arc::clone(&state);
        let pipe_name = options.pipe_name.clone();
        let idle_exit = options.idle_exit;
        std::thread::spawn(move || loop {
            std::thread::sleep(Duration::from_millis(250));
            let should_exit = {
                let state = idle_state.lock().unwrap();
                if state.shutdown {
                    return;
                }
                state.running_sessions() == 0
                    && state.gui_connections == 0
                    && state.last_activity.elapsed() >= idle_exit
            };
            if should_exit {
                // Wake the accept loop through the normal GUI
                // shutdown path; this process is the same user,
                // so role authentication passes.
                if let Ok(mut file) = pipe::connect_client(&pipe_name) {
                    let _ = write_frame(
                        &mut file,
                        &[
                            ("type", str_value("hello")),
                            ("role", str_value("gui")),
                            ("protocol_version", int_value(PROTOCOL_VERSION)),
                        ],
                    );
                    let _ = read_frame(&mut file);
                    let _ = write_frame(
                        &mut file,
                        &[
                            ("type", str_value("request")),
                            ("id", int_value(0)),
                            ("method", str_value("shutdown")),
                        ],
                    );
                    let _ = read_frame(&mut file);
                }
                return;
            }
        });
    }

    loop {
        if state.lock().unwrap().shutdown {
            break;
        }
        let connection = match listener.accept() {
            Ok(connection) => connection,
            Err(_) => {
                if state.lock().unwrap().shutdown {
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
                continue;
            }
        };
        if state.lock().unwrap().shutdown {
            break;
        }
        let state = Arc::clone(&state);
        let pipe_name = options.pipe_name.clone();
        std::thread::spawn(move || {
            handle_connection(state, connection, pipe_name);
        });
    }
    Ok(CoreOutcome::Stopped)
}

fn wake_accept(pipe_name: &str) {
    // Dummy connection so a blocked accept observes shutdown.
    let _ = pipe::connect_client(pipe_name);
}

fn handle_connection(state: SharedState, connection: PipeConnection, pipe_name: String) {
    let connection_id = {
        let mut state = state.lock().unwrap();
        let id = state.next_connection_id;
        state.next_connection_id += 1;
        id
    };
    let Ok(mut writer) = connection.try_clone() else {
        return;
    };
    let mut reader = connection;

    let hello = match read_frame(&mut reader) {
        Ok(Some(frame)) => frame,
        _ => return,
    };
    let role = Role::parse(field_str(&hello, "role"));
    let version = field_int(&hello, "protocol_version");
    let Some(role) = role else {
        let _ = write_frame(
            &mut writer,
            &[
                ("type", str_value("error")),
                ("error", str_value("unknown role")),
            ],
        );
        return;
    };
    if version != PROTOCOL_VERSION {
        let _ = write_frame(
            &mut writer,
            &[
                ("type", str_value("error")),
                (
                    "error",
                    str_value(format!(
                        "protocol version mismatch: core {PROTOCOL_VERSION}, client {version}"
                    )),
                ),
                ("protocol_version", int_value(PROTOCOL_VERSION)),
            ],
        );
        return;
    }
    if role == Role::Gui || role == Role::Mcp {
        // GUI and MCP roles are same-user only. A sandbox-side
        // process claiming either role is rejected even though
        // the pipe ACL let it connect as Proxy. MCP connections
        // do not count as GUI connections: they must not keep
        // Core alive past idle exit.
        let own = pipe::current_user_sid();
        // Identify the client by pipe impersonation, not by
        // opening its process token: the latter fails across
        // integrity levels (SSH client, 2026-12-25).
        let client = reader.client_user_sid();
        if !pipe::same_user(own.as_deref(), client.as_deref()) {
            let _ = write_frame(
                &mut writer,
                &[
                    ("type", str_value("error")),
                    (
                        "error",
                        str_value(format!("{} role requires same user as core", role.as_str())),
                    ),
                ],
            );
            return;
        }
        if role == Role::Gui {
            state.lock().unwrap().gui_connections += 1;
        }
    }

    let (event_tx, event_rx) = channel::<EventFrame>();
    {
        let (sandbox_detected, sandbox_account) = {
            let state = state.lock().unwrap();
            (state.sandbox_detected, state.sandbox_account.clone())
        };
        let _ = write_frame(
            &mut writer,
            &[
                ("type", str_value("hello_ok")),
                ("protocol_version", int_value(PROTOCOL_VERSION)),
                ("role", str_value(role.as_str())),
                ("sandbox_detected", JsonValue::Bool(sandbox_detected)),
                ("sandbox_account", str_value(sandbox_account)),
            ],
        );
    }
    // One writer thread merges responses and subscription events
    // through a single channel; it exits when every sender
    // (handler plus subscriber registrations) is dropped.
    let response_tx = event_tx.clone();
    let writer_thread = std::thread::spawn(move || {
        while let Ok(frame) = event_rx.recv() {
            let fields: Vec<(&str, JsonValue)> = frame
                .iter()
                .map(|(key, value)| (key.as_str(), value.clone()))
                .collect();
            if write_frame(&mut writer, &fields).is_err() {
                return;
            }
        }
    });

    loop {
        let frame = match read_frame(&mut reader) {
            Ok(Some(frame)) => frame,
            _ => break,
        };
        let id = field_int(&frame, "id");
        let method = field_str(&frame, "method").to_string();
        let response = dispatch(&state, role, &method, &frame, &event_tx, connection_id);
        let mut fields: EventFrame = vec![
            ("type".into(), str_value("response")),
            ("id".into(), int_value(id)),
        ];
        match response {
            Ok(extra) => {
                fields.push(("ok".into(), JsonValue::Bool(true)));
                fields.extend(extra);
            }
            Err(message) => {
                fields.push(("ok".into(), JsonValue::Bool(false)));
                fields.push(("error".into(), str_value(message)));
            }
        }
        if response_tx.send(fields).is_err() {
            break;
        }
        if method == "shutdown" && state.lock().unwrap().shutdown {
            // Let the response flush, then wake the accept loop.
            std::thread::sleep(Duration::from_millis(50));
            wake_accept(&pipe_name);
            break;
        }
    }

    {
        let mut state = state.lock().unwrap();
        state
            .subscribers
            .retain(|subscriber| subscriber.connection_id != connection_id);
        if role == Role::Gui {
            state.gui_connections = state.gui_connections.saturating_sub(1);
        }
        state.touch();
    }
    drop(response_tx);
    drop(event_tx);
    let _ = writer_thread.join();
}

fn dispatch(
    state: &SharedState,
    role: Role,
    method: &str,
    frame: &JsonObject,
    event_tx: &Sender<EventFrame>,
    connection_id: u64,
) -> Result<EventFrame, String> {
    if role == Role::Proxy && !proxy_method_allowed(method) {
        return Err(format!(
            "method {method} is not available to proxy connections"
        ));
    }
    if role == Role::Mcp && !mcp_method_allowed(method) {
        return Err(format!(
            "method {method} is not available to mcp connections"
        ));
    }
    match method {
        "ping" => {
            let (sandbox_detected, sandbox_account) = {
                let state = state.lock().unwrap();
                (state.sandbox_detected, state.sandbox_account.clone())
            };
            Ok(vec![
                ("protocol_version".into(), int_value(PROTOCOL_VERSION)),
                ("sandbox_detected".into(), JsonValue::Bool(sandbox_detected)),
                ("sandbox_account".into(), str_value(sandbox_account)),
            ])
        }
        "list_sessions" => {
            // Lease expiry is housekeeping with side effects
            // (broadcast, operation record); the read-only MCP
            // role must not trigger it. The GUI expires leases
            // on its own list refresh.
            if role != Role::Mcp {
                expire_all_leases(state);
            }
            let tab_config = {
                let data_dir = state.lock().unwrap().data_dir.clone();
                file_settings(&data_dir)
                    .map(|settings| tab_config_from(&settings))
                    .unwrap_or_default()
            };
            let state = state.lock().unwrap();
            let jsonl = state
                .ledger
                .records
                .iter()
                .map(|record| record.to_line())
                .collect::<Vec<_>>()
                .join("\n");
            let tabs_jsonl = aggregate_tabs(&state.ledger.records, &tab_config)
                .iter()
                .map(|tab| tab.to_line())
                .collect::<Vec<_>>()
                .join("\n");
            Ok(vec![
                ("sessions_jsonl".into(), str_value(jsonl)),
                ("tabs_jsonl".into(), str_value(tabs_jsonl)),
            ])
        }
        "create_human_session" => create_human_session(state, frame),
        "restart_human_tab" => restart_human_tab(state, frame),
        "get_tab_env" => get_tab_env(state, frame),
        "register_codex_session" => register_codex_session(state, frame),
        "append_chunk" => append_chunk(state, frame),
        "finish_session" => finish_session(state, frame),
        "poll_control" => poll_control(state, frame),
        "input" => input(state, frame),
        "interrupt" => interrupt(state, frame),
        "acquire_lease" => acquire_lease(state, frame),
        "release_lease" => release_lease(state, frame),
        "list_held" => list_held(state, frame),
        "held_decide" => held_decide(state, frame),
        "codex_stdin" => codex_stdin(state, frame),
        "resize" => resize(state, frame),
        "list_history" => list_history(state, frame, role != Role::Mcp),
        "delete_history" => delete_history(state, frame),
        "pin_history" => pin_history(state, frame),
        "get_recording_filter" => get_recording_filter(state),
        "set_recording_filter" => set_recording_filter(state, frame),
        "get_tab_state" => get_tab_state(state),
        "get_screen" => get_screen(state, frame),
        "apply_retention" => apply_retention(state),
        "set_tab_state" => set_tab_state(state, frame),
        "close_session" => close_session(state, frame),
        "rename_tab" => rename_tab(state, frame),
        "rename_project" => rename_project(state, frame),
        "subscribe" => subscribe(state, frame, event_tx, connection_id),
        "shutdown" => {
            state.lock().unwrap().shutdown = true;
            Ok(Vec::new())
        }
        other => Err(format!("unknown method {other}")),
    }
}

/// Manual retention pass from the settings screen (M7). GUI
/// role only: proxy connections cannot reach this method.
fn apply_retention(state: &SharedState) -> Result<EventFrame, String> {
    let data_dir = state.lock().unwrap().data_dir.clone();
    let Some(dir) = data_dir else {
        return Err("data directory is not configured".into());
    };
    let settings = load_settings(&dir).0;
    let store = DataStore::new(dir, "core");
    let report = store
        .apply_log_retention(&settings, std::time::SystemTime::now())
        .map_err(|error| error.to_string())?;
    Ok(vec![
        (
            "chunks_removed".into(),
            int_value(report.chunks_removed as i64),
        ),
        (
            "observations_removed".into(),
            int_value(report.observations_removed as i64),
        ),
        (
            "history_pruned".into(),
            int_value(report.history_pruned as i64),
        ),
    ])
}

fn next_session_id(state: &mut CoreState, kind: SessionKind) -> String {
    let id = state.next_id;
    state.next_id += 1;
    format!("{}-{}-{}", kind.as_str(), std::process::id(), id)
}

fn size_from(frame: &JsonObject) -> TerminalSize {
    let columns = field_int(frame, "cols");
    let rows = field_int(frame, "rows");
    TerminalSize {
        columns: if columns > 0 { columns as u16 } else { 80 },
        rows: if rows > 0 { rows as u16 } else { 24 },
    }
}

/// Shell integration script, embedded so the single exe is
/// self-contained; written under the data directory at spawn.
const PWSH_INIT: &str = include_str!("../../../shell/pwsh-init.ps1");

fn history_store(data_dir: &Option<PathBuf>) -> Option<DataStore> {
    data_dir
        .as_ref()
        .map(|dir| DataStore::new(dir.clone(), "core"))
}

fn history_inbox_path(data_dir: &PathBuf, session_id: &str) -> PathBuf {
    let safe: String = session_id
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
                ch
            } else {
                '_'
            }
        })
        .collect();
    data_dir.join("history-inbox").join(format!("{safe}.jsonl"))
}

fn psreadline_history_path(data_dir: &PathBuf, tab_id: &str) -> PathBuf {
    data_dir
        .join("psreadline-history")
        .join(format!("{}.txt", safe_tab_file_stem(tab_id)))
}

fn write_init_script(data_dir: &PathBuf) -> Option<PathBuf> {
    let path = data_dir.join("shell").join("pwsh-init.ps1");
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).ok()?;
    }
    // Rewrite every spawn so an updated exe never runs a stale
    // script; content is identical between spawns of one build.
    std::fs::write(&path, PWSH_INIT).ok()?;
    Some(path)
}

fn create_human_session(state: &SharedState, frame: &JsonObject) -> Result<EventFrame, String> {
    let size = size_from(frame);
    let cwd = field_str(frame, "cwd").to_string();
    let project_id = field_str(frame, "project_id").to_string();
    let spawned = spawn_human_session(state, &project_id, &cwd, &cwd, size, "", "", &[], None)?;
    Ok(vec![("session_id".into(), str_value(spawned.session_id))])
}

/// Restart an ended human tab: a new shell session under the
/// same stable tab id, inheriting project, cwd and title, so
/// the tab (and its history linkage) continues across Core
/// restarts. GUI-only; running tabs are refused. Other
/// windows learn via the broadcast event.
///
/// While this Core still holds the ended session's VT state,
/// its screen (scrollback included) is seeded into the new
/// session above a separator line. That is memory-only: the
/// output body is never persisted for human sessions, so
/// after a Core restart there is no past screen to restore
/// and the tab simply starts fresh.
fn restart_human_tab(state: &SharedState, frame: &JsonObject) -> Result<EventFrame, String> {
    let size = size_from(frame);
    let tab_id = field_str(frame, "tab_id").to_string();
    let (source, restore_lines) = {
        let mut state = state.lock().unwrap();
        state.touch();
        let source = restart_source(&state.ledger.records, &tab_id)?;
        // The ended session's live VT state stays in Core
        // until the tab is closed; inherit its screen.
        let restore_lines = state
            .sessions
            .get(&source.session_id)
            .map(|live| live.lock().unwrap().vt.restore_lines())
            .unwrap_or_default();
        (source, restore_lines)
    };
    // Pick up the ended shell's last prompt report before
    // reading the restore record, so a cd/env change made
    // just before exit is not lost to ingest timing. The
    // record itself is persisted per tab, so this also works
    // when the previous Core is gone: then the record on disk
    // is simply read as-is.
    ingest_history_inbox(state, &source.session_id);
    let data_dir = state.lock().unwrap().data_dir.clone();
    let restore_state = data_dir
        .as_ref()
        .and_then(|dir| load_tab_restore(dir, &tab_id));
    let recorded_cwd = restore_state
        .as_ref()
        .map(|restore| restore.cwd.clone())
        .unwrap_or_default();
    // Fallback is the project root when Core knows it, else
    // the directory the tab was created in. A recorded
    // directory that no longer exists (or no record at all)
    // falls back explicitly and the GUI says so; a restart
    // never silently starts somewhere else.
    let project_root = project_root_cwd(state, &source.project_id);
    let fallback = if project_root.is_empty() {
        source.cwd.clone()
    } else {
        project_root
    };
    let resolution = resolve_restore_cwd(&recorded_cwd, &fallback);
    let start_cwd = resolution
        .cwd
        .as_ref()
        .map(|path| path.to_string_lossy().to_string())
        .unwrap_or_default();
    let spawned = spawn_human_session(
        state,
        &source.project_id,
        &start_cwd,
        // The ledger keeps the tab's creation directory: it
        // is the fallback for the next restart, so it must
        // not drift to wherever this restart started.
        &source.cwd,
        size,
        &tab_id,
        &source.title,
        &restore_lines,
        restore_state.as_ref(),
    )?;
    {
        let mut state = state.lock().unwrap();
        state.broadcast(
            &spawned.session_id,
            vec![
                ("type".into(), str_value("event")),
                ("event".into(), str_value("tab_restarted")),
                ("session_id".into(), str_value(spawned.session_id.clone())),
                ("tab_id".into(), str_value(tab_id.clone())),
                ("title".into(), str_value(source.title.clone())),
                ("cwd".into(), str_value(start_cwd.clone())),
                ("cwd_fallback".into(), JsonValue::Bool(resolution.fell_back)),
                ("recorded_cwd".into(), str_value(recorded_cwd.clone())),
            ],
        );
    }
    Ok(vec![
        ("session_id".into(), str_value(spawned.session_id)),
        ("tab_id".into(), str_value(tab_id)),
        ("cwd".into(), str_value(start_cwd)),
        ("cwd_fallback".into(), JsonValue::Bool(resolution.fell_back)),
        ("recorded_cwd".into(), str_value(recorded_cwd)),
    ])
}

/// Project root recorded in the Core tab state, or empty
/// when Core has no definition for the project yet.
fn project_root_cwd(state: &SharedState, project_id: &str) -> String {
    let state = state.lock().unwrap();
    for line in read_tab_state(&state.data_dir).lines() {
        if let Some(project) = parse_project_state(line) {
            if project.project_id == project_id {
                return project.cwd;
            }
        }
    }
    String::new()
}

/// Current restore state of one human tab, for the GUI
/// environment-diff view. Ingests the session inbox first
/// so the answer includes the shell's latest prompt report.
/// GUI-only: the method is in neither the Proxy nor the MCP
/// allowlist, so environment values cannot leave through a
/// sandbox proxy or a read-only MCP client.
fn get_tab_env(state: &SharedState, frame: &JsonObject) -> Result<EventFrame, String> {
    let tab_id = field_str(frame, "tab_id").to_string();
    let session_id = field_str(frame, "session_id").to_string();
    if !session_id.is_empty() {
        ingest_history_inbox(state, &session_id);
    }
    let data_dir = state.lock().unwrap().data_dir.clone();
    let restore = data_dir
        .as_ref()
        .and_then(|dir| load_tab_restore(dir, &tab_id));
    Ok(vec![
        ("tab_id".into(), str_value(tab_id)),
        ("found".into(), JsonValue::Bool(restore.is_some())),
        (
            "restore_jsonl".into(),
            str_value(restore.map(|restore| restore.to_text()).unwrap_or_default()),
        ),
    ])
}

struct SpawnedHuman {
    session_id: String,
}

/// Spawn a Core-owned human shell session. `tab_id` empty means
/// a brand-new tab (its id derives from the new session);
/// a restart passes the existing tab id and title through,
/// plus the tab's recorded restore state whose environment
/// diff is applied over the parent environment. A new tab
/// passes no restore state, so one tab's diff can never
/// leak into another tab or project.
#[allow(clippy::too_many_arguments)]
fn spawn_human_session(
    state: &SharedState,
    project_id: &str,
    cwd: &str,
    ledger_cwd: &str,
    size: TerminalSize,
    tab_id: &str,
    title: &str,
    restore_lines: &[String],
    restore_state: Option<&TabRestoreState>,
) -> Result<SpawnedHuman, String> {
    let project_id = project_id.to_string();
    let cwd = cwd.to_string();
    let ledger_cwd = ledger_cwd.to_string();
    let (session_id, data_dir) = {
        let mut state = state.lock().unwrap();
        state.touch();
        (
            next_session_id(&mut state, SessionKind::Human),
            state.data_dir.clone(),
        )
    };
    let tab_id = if tab_id.is_empty() {
        format!("human:{session_id}")
    } else {
        tab_id.to_string()
    };
    // Shell integration (M4): attribution and the per-session
    // history inbox travel via environment; the init script is
    // dot-sourced inside this session only. History records
    // carry the stable tab id so a restarted tab keeps one
    // history stream across sessions.
    let mut env = vec![
        ("TERMLINK_SESSION_ID".to_string(), session_id.clone()),
        ("TERMLINK_TAB_ID".to_string(), tab_id.clone()),
        ("TERMLINK_PROJECT_ID".to_string(), project_id.clone()),
    ];
    // The shell integration reports the environment diff
    // against its session-start baseline; it needs the
    // secret-name patterns (single source: termlink-core)
    // and, on restart, the record file whose diff was just
    // applied, so it can fold that diff back out of the
    // baseline. Both variables are TERMLINK_* and therefore
    // never part of the diff itself.
    env.push((
        "TERMLINK_ENV_SECRET_PATTERNS".to_string(),
        SECRET_ENV_PATTERNS.join(","),
    ));
    let mut init_script = None;
    if let Some(dir) = &data_dir {
        env.push((
            "TERMLINK_RESTORE_STATE".to_string(),
            tab_restore_path(dir, &tab_id).to_string_lossy().to_string(),
        ));
        env.push((
            "TERMLINK_HISTORY_INBOX".to_string(),
            history_inbox_path(dir, &session_id)
                .to_string_lossy()
                .to_string(),
        ));
        // Per-tab PSReadLine (up-arrow) history, keyed by the
        // stable tab id so a restarted tab keeps its own
        // recall list instead of the machine-wide shared file.
        env.push((
            "TERMLINK_PSREADLINE_HISTORY".to_string(),
            psreadline_history_path(dir, &tab_id)
                .to_string_lossy()
                .to_string(),
        ));
        init_script = write_init_script(dir);
        // Per-tab startup script (2026-12-26): registration
        // is read fresh from the data directory file at
        // spawn, so GUI edits and hand edits alike take
        // effect on the next session start. The shell
        // integration runs it after the restore diff above
        // has been applied. A path registration travels as
        // TERMLINK_STARTUP_SCRIPT, an inline body as the
        // INLINE_KIND / BODY pair (`spawn_env` owns the
        // names). There is no IPC method for this;
        // Proxy/MCP cannot read or change it.
        if let Some(script) = startup_script_for(dir, &tab_id) {
            env.extend(script.spawn_env());
        }
    }
    let (restore_env, remove_env) = restore_state
        .map(|restore| restore.restore_lists())
        .unwrap_or_default();
    let config = SessionConfig {
        cwd: if cwd.is_empty() {
            None
        } else {
            Some(PathBuf::from(&cwd))
        },
        env,
        restore_env,
        remove_env,
        init_script,
    };
    let session = Session::spawn(size, &config, || {}).map_err(|error| error.to_string())?;
    let job = session.child_pid().and_then(JobGuard::contain);
    {
        let mut state = state.lock().unwrap();
        state.ledger.upsert(SessionRecord {
            session_id: session_id.clone(),
            kind: SessionKind::Human,
            project_id,
            state: SessionState::Running,
            cwd: ledger_cwd,
            command: String::new(),
            rewritten_command: String::new(),
            execution_id: String::new(),
            codex_thread_id: String::new(),
            created_ms: now_ms(),
            finished_ms: 0,
            exit_code: None,
            lease_owner: "human".into(),
            tty: false,
            title: title.to_string(),
            tab_id,
            awaiting_input: false,
        });
        state.sessions.insert(
            session_id.clone(),
            Arc::new(Mutex::new({
                let mut vt = VtState::new(size);
                // Seed before the pump starts so the restored
                // screen precedes the new shell's first output
                // in both the VT state and snapshot sequence.
                vt.seed_restored(restore_lines);
                let mut live = LiveSession::new(SessionKind::Human, vt, "human", false);
                live.human = Some(HumanSession { session, _job: job });
                live
            })),
        );
    }
    spawn_human_pump(Arc::clone(state), session_id.clone());
    Ok(SpawnedHuman { session_id })
}

/// Ingest new shell-integration records from one session's
/// inbox file into the history store. Core is the single
/// writer of its history segment; the shell only appends to
/// its own inbox. Recording exclusion is applied here, so an
/// excluded command never reaches the shared history.
fn ingest_history_inbox(state: &SharedState, session_id: &str) {
    let (data_dir, live) = {
        let state = state.lock().unwrap();
        (
            state.data_dir.clone(),
            state.sessions.get(session_id).cloned(),
        )
    };
    let (Some(data_dir), Some(live)) = (data_dir, live) else {
        return;
    };
    let path = history_inbox_path(&data_dir, session_id);
    let Ok(bytes) = std::fs::read(&path) else {
        return;
    };
    let mut live = live.lock().unwrap();
    if (bytes.len() as u64) < live.history_offset {
        // Inbox was rotated or removed; start over. Record ids
        // deduplicate on read, so re-ingestion is harmless.
        live.history_offset = 0;
        live.history_partial.clear();
    }
    if (bytes.len() as u64) == live.history_offset {
        return;
    }
    let new_text = String::from_utf8_lossy(&bytes[live.history_offset as usize..]).to_string();
    live.history_offset = bytes.len() as u64;
    let mut text = std::mem::take(&mut live.history_partial);
    text.push_str(&new_text);
    let mut lines: Vec<&str> = text.split('\n').collect();
    // Last fragment may be a partial line; keep it for next time
    // unless the file ended with a newline.
    let partial = if text.ends_with('\n') {
        lines.pop();
        String::new()
    } else {
        lines.pop().unwrap_or("").to_string()
    };
    live.history_partial = partial;
    drop(live);
    let Some(store) = history_store(&Some(data_dir.clone())) else {
        return;
    };
    let filter = store.load_recording_filter();
    // Attribution is Core's, not the inbox line's: the shell
    // copies tab/project from its environment, which child
    // processes inherit unchanged, so a nested shell or a
    // stale environment could label a command with another
    // tab. The ledger record for this session is authoritative.
    let attribution = {
        let state = state.lock().unwrap();
        state
            .ledger
            .records
            .iter()
            .find(|record| record.session_id == session_id)
            .map(|record| (tab_id_for(record), record.project_id.clone()))
    };
    let mut shell_state: Option<bool> = None;
    let mut restore_state: Option<TabRestoreState> = None;
    for line in lines {
        let line = line.trim_end_matches('\r');
        if line.trim().is_empty() {
            continue;
        }
        if let Some(awaiting) = shell_state_from_line(line) {
            // Last report in the batch wins.
            shell_state = Some(awaiting);
            continue;
        }
        if let Some(restore) = TabRestoreState::from_inbox_line(line) {
            // Last prompt report in the batch wins. Parsing
            // sanitises: secret-looking values are dropped
            // here even if something other than the shell
            // integration wrote the line.
            restore_state = Some(restore);
            continue;
        }
        if let Some(mut record) = HistoryRecord::from_line(line) {
            if let Some((tab_id, project_id)) = &attribution {
                record.tab_id = tab_id.clone();
                record.project_id = project_id.clone();
            }
            if filter.should_record(&record.project_id, &record.command) {
                let _ = store.append_history(&record);
            }
        }
    }
    if let Some(awaiting) = shell_state {
        let mut state = state.lock().unwrap();
        let changed = match state.ledger.get_mut(session_id) {
            Some(record)
                if record.state == SessionState::Running && record.awaiting_input != awaiting =>
            {
                record.awaiting_input = awaiting;
                true
            }
            _ => false,
        };
        if changed {
            // Live state only: not saved to the ledger file on
            // purpose (prompt/busy flips would rewrite it on
            // every command). list_sessions serves the
            // in-memory value; windows learn via broadcast.
            state.broadcast(session_id, shell_state_event(session_id, awaiting));
        }
    }
    if let (Some(restore), Some((tab_id, _))) = (restore_state, attribution) {
        // Persist per stable tab id so a restart recovers the
        // working directory and environment diff even across
        // a Core restart. Attribution is Core's (above), so a
        // nested shell cannot write another tab's record.
        let _ = save_tab_restore(&data_dir, &tab_id, &restore);
    }
}

fn list_history(
    state: &SharedState,
    frame: &JsonObject,
    ingest: bool,
) -> Result<EventFrame, String> {
    if ingest {
        // Pick up anything the shells just wrote before
        // answering. The read-only MCP role passes ingest=false:
        // ingestion appends to the history store, and the human
        // session pump already ingests continuously.
        let session_ids: Vec<String> = {
            let state = state.lock().unwrap();
            state.sessions.keys().cloned().collect()
        };
        for session_id in &session_ids {
            ingest_history_inbox(state, session_id);
        }
    }
    let data_dir = state.lock().unwrap().data_dir.clone();
    let Some(store) = history_store(&data_dir) else {
        return Ok(vec![
            ("history_jsonl".into(), str_value("")),
            ("corrupt_lines".into(), int_value(0)),
        ]);
    };
    let read = store.read_history().map_err(|e| e.to_string())?;
    let limit = field_int(frame, "limit");
    let limit = if limit > 0 { limit as usize } else { 500 };
    // Optional per-tab filter: accepted identifiers (stable
    // tab id plus legacy session ids), comma-joined.
    let accepted_ids: Vec<String> = field_str(frame, "tab_ids")
        .split(',')
        .map(|id| id.trim().to_string())
        .filter(|id| !id.is_empty())
        .collect();
    let hits = filter_history_by_tab_ids(
        search_history(
            &read.records,
            field_str(frame, "query"),
            field_str(frame, "source"),
        ),
        &accepted_ids,
    );
    let jsonl = hits
        .into_iter()
        .take(limit)
        .map(|record| record.to_line())
        .collect::<Vec<_>>()
        .join("\n");
    Ok(vec![
        ("history_jsonl".into(), str_value(jsonl)),
        ("corrupt_lines".into(), int_value(read.corrupt_lines as i64)),
    ])
}

fn delete_history(state: &SharedState, frame: &JsonObject) -> Result<EventFrame, String> {
    let data_dir = state.lock().unwrap().data_dir.clone();
    if let Some(store) = history_store(&data_dir) {
        store
            .delete_history(field_str(frame, "record_id"))
            .map_err(|e| e.to_string())?;
    }
    Ok(Vec::new())
}

fn pin_history(state: &SharedState, frame: &JsonObject) -> Result<EventFrame, String> {
    let data_dir = state.lock().unwrap().data_dir.clone();
    if let Some(store) = history_store(&data_dir) {
        let pinned = matches!(frame.get("pinned"), Some(JsonValue::Bool(true)));
        store
            .pin_history(field_str(frame, "record_id"), pinned, now_ms())
            .map_err(|e| e.to_string())?;
    }
    Ok(Vec::new())
}

fn get_recording_filter(state: &SharedState) -> Result<EventFrame, String> {
    let data_dir = state.lock().unwrap().data_dir.clone();
    let filter = history_store(&data_dir)
        .map(|store| store.load_recording_filter())
        .unwrap_or_default();
    Ok(vec![("filter".into(), str_value(filter.to_line()))])
}

fn set_recording_filter(state: &SharedState, frame: &JsonObject) -> Result<EventFrame, String> {
    let data_dir = state.lock().unwrap().data_dir.clone();
    if let Some(store) = history_store(&data_dir) {
        let filter = termlink_core::RecordingFilter::from_line(field_str(frame, "filter"))
            .ok_or_else(|| "invalid recording filter".to_string())?;
        store
            .save_recording_filter(&filter)
            .map_err(|e| e.to_string())?;
    }
    Ok(Vec::new())
}

/// Tab-state persistence (M4): project definitions and hidden
/// Codex tabs, stored by Core as the single writer. Active
/// project/tab selection stays GUI-local for now; persisting
/// selection and other preferences is M7 settings scope.
fn tab_state_path(data_dir: &PathBuf) -> PathBuf {
    data_dir.join("core").join("tab-state.jsonl")
}

/// One project definition line of the tab state. `name` is the
/// display name only: empty means the default display (the
/// project id itself). Identity (`project_id`) and root (`cwd`)
/// never change when a project is renamed.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ProjectState {
    project_id: String,
    name: String,
    cwd: String,
}

fn parse_project_state(line: &str) -> Option<ProjectState> {
    let object = termlink_core::json::decode_object(line).ok()?;
    if field_str(&object, "kind") != "project" {
        return None;
    }
    let project_id = field_str(&object, "project_id").to_string();
    if project_id.is_empty() {
        return None;
    }
    Some(ProjectState {
        project_id,
        name: field_str(&object, "name").to_string(),
        cwd: field_str(&object, "cwd").to_string(),
    })
}

fn project_state_line(project: &ProjectState) -> String {
    encode_object(&[
        ("kind", str_value("project")),
        ("project_id", str_value(project.project_id.clone())),
        ("name", str_value(project.name.clone())),
        ("cwd", str_value(project.cwd.clone())),
    ])
}

/// Sanitise a display name the same way tab titles are
/// sanitised: trimmed, control characters removed, at most 64
/// characters. Typing the default name back (or clearing the
/// field) stores empty, meaning "default display".
fn sanitized_display_name(raw: &str, default_name: &str) -> String {
    let name: String = raw
        .trim()
        .chars()
        .filter(|ch| !ch.is_control())
        .take(64)
        .collect();
    let name = name.trim().to_string();
    if name == default_name {
        String::new()
    } else {
        name
    }
}

/// Apply a project rename to tab-state text. Only the display
/// name of the matching project changes; its id, root and every
/// other line are preserved verbatim. A project Core has not
/// stored yet is appended with the root the GUI reported.
fn rename_project_in_tab_state(existing: &str, project_id: &str, name: &str, cwd: &str) -> String {
    let mut lines: Vec<String> = Vec::new();
    let mut found = false;
    for line in existing.lines() {
        if line.trim().is_empty() {
            continue;
        }
        match parse_project_state(line) {
            Some(project) if project.project_id == project_id => {
                if found {
                    // Drop duplicate definitions of the same
                    // project; the first one is authoritative.
                    continue;
                }
                found = true;
                lines.push(project_state_line(&ProjectState {
                    project_id: project.project_id,
                    name: name.to_string(),
                    cwd: if project.cwd.is_empty() {
                        cwd.to_string()
                    } else {
                        project.cwd
                    },
                }));
            }
            _ => lines.push(line.to_string()),
        }
    }
    if !found {
        lines.push(project_state_line(&ProjectState {
            project_id: project_id.to_string(),
            name: name.to_string(),
            cwd: cwd.to_string(),
        }));
    }
    lines.join("\n")
}

/// Merge a GUI's project definitions into the stored tab state
/// instead of replacing it. A window whose copy is stale (it
/// has not seen another window's rename or new project yet)
/// must not revert the stored display name or drop the other
/// project when it syncs its structure. Stored names are
/// authoritative here; renames go through `rename_project`.
/// Non-project lines from the GUI are ignored (hidden tabs are
/// window-local), and stored non-project lines are kept.
fn merge_tab_state(existing: &str, incoming: &str) -> String {
    let mut lines: Vec<String> = Vec::new();
    let mut stored: Vec<ProjectState> = Vec::new();
    for line in existing.lines() {
        if line.trim().is_empty() {
            continue;
        }
        if let Some(project) = parse_project_state(line) {
            if stored.iter().any(|p| p.project_id == project.project_id) {
                continue;
            }
            stored.push(project);
        }
        lines.push(line.to_string());
    }
    for line in incoming.lines() {
        if line.trim().is_empty() {
            continue;
        }
        let Some(project) = parse_project_state(line) else {
            continue;
        };
        match stored
            .iter()
            .position(|p| p.project_id == project.project_id)
        {
            Some(index) => {
                // Fill in a missing root only; never overwrite
                // the stored display name or root.
                if stored[index].cwd.is_empty() && !project.cwd.is_empty() {
                    stored[index].cwd = project.cwd;
                    let merged = project_state_line(&stored[index]);
                    if let Some(slot) = lines.iter_mut().find(|slot| {
                        parse_project_state(slot)
                            .is_some_and(|p| p.project_id == stored[index].project_id)
                    }) {
                        *slot = merged;
                    }
                }
            }
            None => {
                lines.push(project_state_line(&project));
                stored.push(project);
            }
        }
    }
    lines.join("\n")
}

fn read_tab_state(data_dir: &Option<PathBuf>) -> String {
    data_dir
        .as_ref()
        .and_then(|dir| std::fs::read_to_string(tab_state_path(dir)).ok())
        .unwrap_or_default()
}

fn get_tab_state(state: &SharedState) -> Result<EventFrame, String> {
    // Read under the state lock so a concurrent rename/merge
    // (which also holds it) cannot be observed half-applied.
    let state = state.lock().unwrap();
    let text = read_tab_state(&state.data_dir);
    Ok(vec![("tab_state_jsonl".into(), str_value(text))])
}

fn set_tab_state(state: &SharedState, frame: &JsonObject) -> Result<EventFrame, String> {
    let text = field_str(frame, "tab_state_jsonl");
    // Validate every line decodes before touching the file.
    for line in text.lines() {
        if !line.trim().is_empty() && termlink_core::json::decode_object(line).is_err() {
            return Err("invalid tab state line".into());
        }
    }
    // Hold the lock across the read-merge-write so a rename
    // from another window cannot be lost between read and write.
    let state = state.lock().unwrap();
    if let Some(dir) = &state.data_dir {
        let merged = merge_tab_state(&read_tab_state(&state.data_dir), text);
        termlink_core::store::atomic_write(&tab_state_path(dir), merged.as_bytes())
            .map_err(|e| e.to_string())?;
    }
    Ok(Vec::new())
}

/// Rename a project's display name. GUI-only: proxy connections
/// are denied by `proxy_method_allowed`, so a sandbox-side
/// proxy can never reach this. Only the display name stored in
/// the Core tab state changes; `project_id`, the project root
/// and every tab/history/hook linkage keep the same identity.
/// An empty name resets to the default display. Other windows
/// learn via the broadcast event.
fn rename_project(state: &SharedState, frame: &JsonObject) -> Result<EventFrame, String> {
    let project_id = field_str(frame, "project_id").to_string();
    if project_id.is_empty() {
        return Err("project_id is empty".into());
    }
    let name = sanitized_display_name(field_str(frame, "name"), &project_id);
    let cwd = field_str(frame, "cwd").to_string();
    let mut state = state.lock().unwrap();
    state.touch();
    if let Some(dir) = state.data_dir.clone() {
        let updated =
            rename_project_in_tab_state(&read_tab_state(&state.data_dir), &project_id, &name, &cwd);
        termlink_core::store::atomic_write(&tab_state_path(&dir), updated.as_bytes())
            .map_err(|e| e.to_string())?;
    }
    state.broadcast(
        "*",
        vec![
            ("type".into(), str_value("event")),
            ("event".into(), str_value("project_renamed")),
            ("project_id".into(), str_value(project_id.clone())),
            ("name".into(), str_value(name.clone())),
        ],
    );
    Ok(vec![
        ("project_id".into(), str_value(project_id)),
        ("name".into(), str_value(name)),
    ])
}

fn spawn_human_pump(state: SharedState, session_id: String) {
    std::thread::spawn(move || loop {
        let live = {
            let state = state.lock().unwrap();
            state.sessions.get(&session_id).cloned()
        };
        let Some(live) = live else {
            return;
        };
        let mut events: Vec<EventFrame> = Vec::new();
        let mut exited: Option<i64> = None;
        {
            let mut live = live.lock().unwrap();
            let mut chunks: Vec<Vec<u8>> = Vec::new();
            match &mut live.human {
                Some(human) => {
                    human
                        .session
                        .pump_observed(&mut |chunk| chunks.push(chunk.to_vec()));
                    if let Some(code) = human.session.exit_code() {
                        exited = Some(code as i64);
                    }
                }
                None => return,
            }
            for chunk in chunks {
                let seq = live.vt.feed("stdout", &chunk);
                events.push(chunk_event(&session_id, seq, "stdout", &chunk));
            }
            // The ConPTY session answers terminal queries itself;
            // the VT copy's replies would duplicate them.
            let _ = live.vt.drain_replies();
        }
        if !events.is_empty() || exited.is_some() {
            let mut state = state.lock().unwrap();
            state.touch();
            for event in events {
                state.broadcast(&session_id, event);
            }
            if let Some(code) = exited {
                if let Some(record) = state.ledger.get_mut(&session_id) {
                    if record.state == SessionState::Running {
                        record.state = SessionState::Exited;
                        record.exit_code = Some(code);
                        record.finished_ms = now_ms();
                        record.awaiting_input = false;
                    }
                }
                state.ledger.save();
                state.broadcast(
                    &session_id,
                    session_event(&session_id, SessionState::Exited, Some(code)),
                );
            }
        }
        ingest_history_inbox(&state, &session_id);
        if exited.is_some() {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    });
}

fn register_codex_session(state: &SharedState, frame: &JsonObject) -> Result<EventFrame, String> {
    let size = size_from(frame);
    let mut state = state.lock().unwrap();
    state.touch();
    let session_id = next_session_id(&mut state, SessionKind::Codex);
    let token = make_token(state.next_id);
    // Inherit the group's renamed title so the new record is
    // consistent with the tab it joins.
    let inherited_title = state
        .ledger
        .records
        .iter()
        .rev()
        .find(|record| {
            record.kind == SessionKind::Codex
                && record.project_id == field_str(frame, "project_id")
                && record.codex_thread_id == field_str(frame, "codex_thread_id")
                && !record.title.is_empty()
        })
        .map(|record| record.title.clone())
        .unwrap_or_default();
    state.ledger.upsert(SessionRecord {
        session_id: session_id.clone(),
        kind: SessionKind::Codex,
        project_id: field_str(frame, "project_id").to_string(),
        state: SessionState::Running,
        cwd: field_str(frame, "cwd").to_string(),
        command: field_str(frame, "command").to_string(),
        rewritten_command: field_str(frame, "rewritten_command").to_string(),
        execution_id: field_str(frame, "execution_id").to_string(),
        codex_thread_id: field_str(frame, "codex_thread_id").to_string(),
        created_ms: now_ms(),
        finished_ms: 0,
        exit_code: None,
        lease_owner: "codex".into(),
        tty: matches!(frame.get("tty"), Some(JsonValue::Bool(true))),
        title: inherited_title,
        tab_id: String::new(),
        awaiting_input: false,
    });
    let record = state
        .ledger
        .records
        .iter()
        .find(|record| record.session_id == session_id)
        .cloned();
    if let Some(record) = record {
        state.broadcast(&session_id, registered_event(&record));
    }
    state.sessions.insert(
        session_id.clone(),
        Arc::new(Mutex::new({
            let command = field_str(frame, "command");
            let mut live = LiveSession::new(
                SessionKind::Codex,
                VtState::new(size),
                "codex",
                looks_interactive(command),
            );
            live.token = Some(token.clone());
            live.tty = matches!(frame.get("tty"), Some(JsonValue::Bool(true)));
            live
        })),
    );
    Ok(vec![
        ("session_id".into(), str_value(session_id)),
        ("token".into(), str_value(token)),
    ])
}

fn live_session(state: &SharedState, session_id: &str) -> Result<Arc<Mutex<LiveSession>>, String> {
    state
        .lock()
        .unwrap()
        .sessions
        .get(session_id)
        .cloned()
        .ok_or_else(|| format!("unknown session {session_id}"))
}

fn check_token(live: &LiveSession, frame: &JsonObject) -> Result<(), String> {
    match &live.token {
        Some(expected) if expected == field_str(frame, "token") => Ok(()),
        _ => Err("session token mismatch".into()),
    }
}

fn append_chunk(state: &SharedState, frame: &JsonObject) -> Result<EventFrame, String> {
    let session_id = field_str(frame, "session_id").to_string();
    let stream = {
        let stream = field_str(frame, "stream");
        if stream.is_empty() {
            "stdout".to_string()
        } else {
            stream.to_string()
        }
    };
    let data = base64_decode(field_str(frame, "data_b64"))
        .ok_or_else(|| "data_b64 is not valid base64".to_string())?;
    let live = live_session(state, &session_id)?;
    let seq = {
        let mut live = live.lock().unwrap();
        check_token(&live, frame)?;
        let seq = live.vt.feed(&stream, &data);
        // Replies to terminal queries from a pipe session go back
        // through the control queue for the Proxy to write (N2).
        for reply in live.vt.drain_replies() {
            live.control_queue.push_back(encode_object(&[
                ("kind", str_value("terminal_reply")),
                ("data_b64", str_value(base64_encode(reply.as_bytes()))),
            ]));
        }
        seq
    };
    let mut state = state.lock().unwrap();
    state.touch();
    state.broadcast(&session_id, chunk_event(&session_id, seq, &stream, &data));
    Ok(vec![("seq".into(), int_value(seq as i64))])
}

fn finish_session(state: &SharedState, frame: &JsonObject) -> Result<EventFrame, String> {
    let session_id = field_str(frame, "session_id").to_string();
    let live = live_session(state, &session_id)?;
    {
        let live = live.lock().unwrap();
        check_token(&live, frame)?;
    }
    let exit_code = frame.get("exit_code").and_then(|value| value.as_int());
    let mut state = state.lock().unwrap();
    state.touch();
    let mut codex_history: Option<HistoryRecord> = None;
    if let Some(record) = state.ledger.get_mut(&session_id) {
        record.state = SessionState::Exited;
        record.exit_code = exit_code;
        record.finished_ms = now_ms();
        // Codex executions join the same history as manual
        // commands, distinguished by source (M4).
        if !record.command.is_empty() {
            codex_history = Some(HistoryRecord {
                id: if record.execution_id.is_empty() {
                    record.session_id.clone()
                } else {
                    record.execution_id.clone()
                },
                ts_ms: record.created_ms,
                project_id: record.project_id.clone(),
                tab_id: tab_id_for(record),
                shell: "pwsh".into(),
                cwd_before: record.cwd.clone(),
                command: record.command.clone(),
                rewritten_command: record.rewritten_command.clone(),
                exit_code: exit_code.map(|code| code as i32),
                source: "codex".into(),
                pinned: false,
            });
        }
    }
    if let (Some(record), Some(store)) = (codex_history, history_store(&state.data_dir)) {
        let filter = store.load_recording_filter();
        if filter.should_record(&record.project_id, &record.command) {
            let _ = store.append_history(&record);
        }
    }
    state.ledger.save();
    state.broadcast(
        &session_id,
        session_event(&session_id, SessionState::Exited, exit_code),
    );
    Ok(Vec::new())
}

fn poll_control(state: &SharedState, frame: &JsonObject) -> Result<EventFrame, String> {
    let session_id = field_str(frame, "session_id").to_string();
    let live = live_session(state, &session_id)?;
    let mut live = live.lock().unwrap();
    check_token(&live, frame)?;
    let controls: Vec<String> = live.control_queue.drain(..).collect();
    Ok(vec![(
        "controls_jsonl".into(),
        str_value(controls.join("\n")),
    )])
}

fn lease_event(session_id: &str, owner: &str, epoch: u64, held_count: usize) -> EventFrame {
    vec![
        ("type".into(), str_value("event")),
        ("event".into(), str_value("lease")),
        ("session_id".into(), str_value(session_id.to_string())),
        ("lease_owner".into(), str_value(owner.to_string())),
        ("epoch".into(), int_value(epoch as i64)),
        ("held_count".into(), int_value(held_count as i64)),
    ]
}

fn held_jsonl(live: &LiveSession) -> String {
    live.held
        .iter()
        .map(|held| {
            encode_object(&[
                ("id", int_value(held.id as i64)),
                ("epoch", int_value(held.epoch as i64)),
                ("eof", JsonValue::Bool(held.eof)),
                ("created_ms", int_value(held.created_ms)),
                ("data_b64", str_value(base64_encode(&held.data))),
            ])
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Record a human operation (lease, held decision, interrupt)
/// in the operation log and broadcast it. The log is append-only
/// JSONL under the data directory; failure never blocks the
/// operation itself.
fn record_operation(state: &mut CoreState, session_id: &str, action: &str, detail: &str) {
    let line = encode_object(&[
        ("ts_ms", int_value(now_ms())),
        ("session_id", str_value(session_id.to_string())),
        ("action", str_value(action.to_string())),
        ("detail", str_value(detail.to_string())),
    ]);
    if let Some(dir) = &state.data_dir {
        let path = dir.join("core").join("operations.jsonl");
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        use std::io::Write as _;
        if let Ok(mut file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
        {
            let _ = writeln!(file, "{line}");
        }
    }
    state.broadcast(
        session_id,
        vec![
            ("type".into(), str_value("event")),
            ("event".into(), str_value("operation")),
            ("session_id".into(), str_value(session_id.to_string())),
            ("action".into(), str_value(action.to_string())),
            ("detail".into(), str_value(detail.to_string())),
        ],
    );
}

fn sync_lease_owner(state: &mut CoreState, session_id: &str, owner: &str) {
    if let Some(record) = state.ledger.get_mut(session_id) {
        record.lease_owner = owner.to_string();
    }
    state.ledger.save();
}

/// Expire one human lease if its TTL passed. Held input stays
/// held (never auto-sent); ownership returns to Codex.
fn expire_lease(state: &SharedState, session_id: &str) {
    let live = {
        let state = state.lock().unwrap();
        state.sessions.get(session_id).cloned()
    };
    let Some(live) = live else { return };
    let mut state = state.lock().unwrap();
    let mut live = live.lock().unwrap();
    if live.lease_expired() {
        live.lease_owner = "codex".into();
        live.lease_expires = None;
        let (epoch, held_count) = (live.epoch, live.held.len());
        drop(live);
        sync_lease_owner(&mut state, session_id, "codex");
        record_operation(&mut state, session_id, "lease_expired", "");
        state.broadcast(
            session_id,
            lease_event(session_id, "codex", epoch, held_count),
        );
    }
}

fn expire_all_leases(state: &SharedState) {
    let ids: Vec<String> = {
        let state = state.lock().unwrap();
        state.sessions.keys().cloned().collect()
    };
    for id in ids {
        expire_lease(state, &id);
    }
}

fn acquire_lease(state: &SharedState, frame: &JsonObject) -> Result<EventFrame, String> {
    let session_id = field_str(frame, "session_id").to_string();
    expire_lease(state, &session_id);
    let live = live_session(state, &session_id)?;
    let confirmed = matches!(frame.get("confirmed"), Some(JsonValue::Bool(true)));
    let mut state = state.lock().unwrap();
    state.touch();
    let ttl = state.lease_ttl;
    let mut live = live.lock().unwrap();
    if live.kind != SessionKind::Codex {
        return Err("lease applies to codex sessions".into());
    }
    if live.tty {
        // TTY-inherited stdio cannot receive injected input;
        // refusing here keeps the GUI from offering a lease
        // that would silently do nothing (M6).
        return Err("tty session does not support lease input".into());
    }
    if live.interactive && !confirmed {
        return Ok(vec![
            ("acquired".into(), JsonValue::Bool(false)),
            ("requires_confirm".into(), JsonValue::Bool(true)),
            ("lease_owner".into(), str_value(live.lease_owner.clone())),
        ]);
    }
    live.lease_owner = "human".into();
    live.lease_expires = Some(Instant::now() + ttl);
    let (epoch, held_count) = (live.epoch, live.held.len());
    drop(live);
    sync_lease_owner(&mut state, &session_id, "human");
    record_operation(&mut state, &session_id, "lease_acquired", "");
    state.broadcast(
        &session_id,
        lease_event(&session_id, "human", epoch, held_count),
    );
    Ok(vec![
        ("acquired".into(), JsonValue::Bool(true)),
        ("requires_confirm".into(), JsonValue::Bool(false)),
        ("lease_owner".into(), str_value("human")),
        ("epoch".into(), int_value(epoch as i64)),
        ("held_count".into(), int_value(held_count as i64)),
    ])
}

fn release_lease(state: &SharedState, frame: &JsonObject) -> Result<EventFrame, String> {
    let session_id = field_str(frame, "session_id").to_string();
    let live = live_session(state, &session_id)?;
    let mut state = state.lock().unwrap();
    state.touch();
    let mut live = live.lock().unwrap();
    live.lease_owner = "codex".into();
    live.lease_expires = None;
    // Held input is NOT auto-sent on release (review 1799).
    let (epoch, held_count) = (live.epoch, live.held.len());
    drop(live);
    sync_lease_owner(&mut state, &session_id, "codex");
    record_operation(&mut state, &session_id, "lease_released", "");
    state.broadcast(
        &session_id,
        lease_event(&session_id, "codex", epoch, held_count),
    );
    Ok(vec![
        ("lease_owner".into(), str_value("codex")),
        ("held_count".into(), int_value(held_count as i64)),
    ])
}

fn list_held(state: &SharedState, frame: &JsonObject) -> Result<EventFrame, String> {
    let session_id = field_str(frame, "session_id").to_string();
    expire_lease(state, &session_id);
    let live = live_session(state, &session_id)?;
    let live = live.lock().unwrap();
    Ok(vec![
        ("lease_owner".into(), str_value(live.lease_owner.clone())),
        ("epoch".into(), int_value(live.epoch as i64)),
        ("interactive".into(), JsonValue::Bool(live.interactive)),
        ("held_jsonl".into(), str_value(held_jsonl(&live))),
    ])
}

fn held_decide(state: &SharedState, frame: &JsonObject) -> Result<EventFrame, String> {
    let session_id = field_str(frame, "session_id").to_string();
    let held_id = field_int(frame, "held_id") as u64;
    let send = field_str(frame, "decision") == "send";
    let live = live_session(state, &session_id)?;
    let mut state = state.lock().unwrap();
    state.touch();
    let mut live = live.lock().unwrap();
    let Some(index) = live.held.iter().position(|held| held.id == held_id) else {
        return Err(format!("unknown held input {held_id}"));
    };
    let held = live.held.remove(index);
    if send {
        if held.eof {
            live.control_queue
                .push_back(encode_object(&[("kind", str_value("stdin_eof"))]));
        } else {
            live.control_queue.push_back(encode_object(&[
                ("kind", str_value("stdin")),
                ("data_b64", str_value(base64_encode(&held.data))),
            ]));
        }
        live.epoch += 1;
    }
    let (epoch, held_count, owner) = (live.epoch, live.held.len(), live.lease_owner.clone());
    drop(live);
    record_operation(
        &mut state,
        &session_id,
        if send { "held_sent" } else { "held_discarded" },
        &format!("held_id={held_id} epoch={}", held.epoch),
    );
    state.broadcast(
        &session_id,
        lease_event(&session_id, &owner, epoch, held_count),
    );
    Ok(vec![
        ("held_count".into(), int_value(held_count as i64)),
        ("epoch".into(), int_value(epoch as i64)),
    ])
}

/// Codex stdin delivery from the Proxy. Under a human lease the
/// bytes (or EOF) are held for explicit human decision; under
/// Codex ownership they are queued for delivery. Either way the
/// Proxy's write already succeeded from Codex's viewpoint, so
/// discarding later must be an explicit recorded decision, never
/// silent (experiment X2).
fn codex_stdin(state: &SharedState, frame: &JsonObject) -> Result<EventFrame, String> {
    let session_id = field_str(frame, "session_id").to_string();
    let eof = matches!(frame.get("eof"), Some(JsonValue::Bool(true)));
    let data = base64_decode(field_str(frame, "data_b64"))
        .ok_or_else(|| "data_b64 is not valid base64".to_string())?;
    expire_lease(state, &session_id);
    let live = live_session(state, &session_id)?;
    let mut state = state.lock().unwrap();
    state.touch();
    let mut live = live.lock().unwrap();
    check_token(&live, frame)?;
    if live.lease_owner == "human" {
        let id = live.next_held_id;
        live.next_held_id += 1;
        let epoch = live.epoch;
        live.held.push(HeldInput {
            id,
            epoch,
            data,
            eof,
            created_ms: now_ms(),
        });
        let held_count = live.held.len();
        drop(live);
        record_operation(
            &mut state,
            &session_id,
            "codex_stdin_held",
            &format!("held_id={id} epoch={epoch} eof={eof}"),
        );
        state.broadcast(
            &session_id,
            lease_event(&session_id, "human", epoch, held_count),
        );
        return Ok(vec![
            ("held".into(), JsonValue::Bool(true)),
            ("held_id".into(), int_value(id as i64)),
        ]);
    }
    if eof {
        live.control_queue
            .push_back(encode_object(&[("kind", str_value("stdin_eof"))]));
    } else {
        live.control_queue.push_back(encode_object(&[
            ("kind", str_value("stdin")),
            ("data_b64", str_value(base64_encode(&data))),
        ]));
    }
    live.epoch += 1;
    Ok(vec![("held".into(), JsonValue::Bool(false))])
}

fn input(state: &SharedState, frame: &JsonObject) -> Result<EventFrame, String> {
    let session_id = field_str(frame, "session_id").to_string();
    let data = base64_decode(field_str(frame, "data_b64"))
        .ok_or_else(|| "data_b64 is not valid base64".to_string())?;
    let live = live_session(state, &session_id)?;
    expire_lease(state, &session_id);
    let ttl = state.lock().unwrap().lease_ttl;
    let mut live = live.lock().unwrap();
    match live.kind {
        SessionKind::Human => {
            let human = live
                .human
                .as_mut()
                .ok_or_else(|| "human session is not live".to_string())?;
            human.session.write_bytes(&data);
            Ok(Vec::new())
        }
        SessionKind::Codex => {
            if live.tty {
                return Err("tty session does not support lease input".into());
            }
            if live.lease_owner != "human" {
                return Err("input lease is not held by human".into());
            }
            live.control_queue.push_back(encode_object(&[
                ("kind", str_value("stdin")),
                ("data_b64", str_value(base64_encode(&data))),
            ]));
            live.epoch += 1;
            // Human activity renews the lease.
            live.lease_expires = Some(Instant::now() + ttl);
            Ok(Vec::new())
        }
    }
}

fn interrupt(state: &SharedState, frame: &JsonObject) -> Result<EventFrame, String> {
    // GUI-only (Proxy connections are denied by the method
    // allowlist). Lease rules for input are N4; interruption is
    // allowed regardless of lease owner (experiment X2), and the
    // Proxy records the cause. Confirmation UX is N4/M6.
    let session_id = field_str(frame, "session_id").to_string();
    let live = live_session(state, &session_id)?;
    {
        let mut state = state.lock().unwrap();
        state.touch();
        record_operation(&mut state, &session_id, "interrupt", "cause=gui");
    }
    let mut live = live.lock().unwrap();
    match live.kind {
        SessionKind::Human => {
            let human = live
                .human
                .as_mut()
                .ok_or_else(|| "human session is not live".to_string())?;
            human.session.write_bytes(&[0x03]);
            Ok(Vec::new())
        }
        SessionKind::Codex => {
            live.control_queue.push_back(encode_object(&[
                ("kind", str_value("interrupt")),
                ("cause", str_value("gui")),
            ]));
            Ok(Vec::new())
        }
    }
}

fn resize(state: &SharedState, frame: &JsonObject) -> Result<EventFrame, String> {
    let session_id = field_str(frame, "session_id").to_string();
    let size = size_from(frame);
    let live = live_session(state, &session_id)?;
    {
        let mut live = live.lock().unwrap();
        live.vt.resize(size);
        if let Some(human) = &mut live.human {
            human.session.resize(size);
        }
    }
    // Multi-GUI: the resizing (focused) window's grid is
    // authoritative for the session. Broadcast it so other
    // windows adopt the same grid instead of fighting over the
    // ConPTY size and rendering cursor/wrap positions from a
    // different grid than the program is using.
    let mut state = state.lock().unwrap();
    state.broadcast(
        &session_id,
        vec![
            ("type".into(), str_value("event")),
            ("event".into(), str_value("session_resize")),
            ("session_id".into(), str_value(session_id.clone())),
            ("cols".into(), int_value(size.columns as i64)),
            ("rows".into(), int_value(size.rows as i64)),
        ],
    );
    Ok(Vec::new())
}

fn close_session(state: &SharedState, frame: &JsonObject) -> Result<EventFrame, String> {
    let session_id = field_str(frame, "session_id").to_string();
    let mut state = state.lock().unwrap();
    state.touch();
    // Dropping the live session kills the human shell (Session
    // drop) and its job tree; Codex sessions are only unregistered
    // here, their execution belongs to the Proxy.
    state.sessions.remove(&session_id);
    // Forget the ledger records too: keeping them (even marked
    // interrupted/exited) made aggregate_tabs keep reporting
    // the human tab as visible, so a tab closed with the x
    // button revived on the next list refresh/reconnect. A
    // restarted tab has several sessions under one tab id;
    // closing forgets all of them. Command history lives in
    // the separate history store.
    let closing_tab = state
        .ledger
        .records
        .iter()
        .find(|record| record.session_id == session_id && record.kind == SessionKind::Human)
        .map(tab_id_for);
    match closing_tab {
        Some(tab_id) => {
            // Closing the tab forgets its restore record too:
            // the working directory / environment diff belong
            // to the tab, not to the project. Command history
            // and the PSReadLine file keep their existing
            // handling (separate stores, not deleted here).
            if let Some(dir) = &state.data_dir {
                delete_tab_restore(dir, &tab_id);
                // The startup-script registration belongs to
                // the tab too and is forgotten with it,
                // matching the restore record.
                delete_startup_script(dir, &tab_id);
            }
            let ids: Vec<String> = state
                .ledger
                .records
                .iter()
                .filter(|record| tab_id_for(record) == tab_id)
                .map(|record| record.session_id.clone())
                .collect();
            for id in ids {
                state.sessions.remove(&id);
                state.ledger.remove(&id);
            }
        }
        None => {
            state.ledger.remove(&session_id);
        }
    }
    state.broadcast(
        &session_id,
        session_event(&session_id, SessionState::Interrupted, None),
    );
    Ok(Vec::new())
}

/// Rename a tab (human session or Codex group). GUI-only:
/// proxy connections are denied by `proxy_method_allowed`.
/// The title lives in the ledger, so it survives GUI restarts
/// and is shared by every window; an empty title resets to
/// the default. Other windows learn via the broadcast event.
fn rename_tab(state: &SharedState, frame: &JsonObject) -> Result<EventFrame, String> {
    let tab_id = field_str(frame, "tab_id").to_string();
    let title: String = field_str(frame, "title")
        .trim()
        .chars()
        .filter(|ch| !ch.is_control())
        .take(64)
        .collect();
    let title = title.trim().to_string();
    let mut state = state.lock().unwrap();
    state.touch();
    let first_session = state
        .ledger
        .records
        .iter()
        .find(|record| tab_id_for(record) == tab_id)
        .map(|record| record.session_id.clone());
    let Some(first_session) = first_session else {
        return Err(format!("unknown tab {tab_id}"));
    };
    apply_tab_title(&mut state.ledger.records, &tab_id, &title);
    state.ledger.save();
    state.broadcast(
        &first_session,
        vec![
            ("type".into(), str_value("event")),
            ("event".into(), str_value("tab_renamed")),
            ("session_id".into(), str_value(first_session.clone())),
            ("tab_id".into(), str_value(tab_id)),
            ("title".into(), str_value(title)),
        ],
    );
    Ok(Vec::new())
}

/// Current screen text of one live session, for the read-only
/// MCP role (GUI connections may use it too). Reads Core's
/// in-memory VT state only: nothing is persisted, and the
/// session is not touched (no activity timestamp, no lease
/// change), so observing a tab cannot keep Core alive or alter
/// the session. A session Core no longer holds live reports
/// available=false instead of an error, so callers can fall
/// back to saved output.
fn get_screen(state: &SharedState, frame: &JsonObject) -> Result<EventFrame, String> {
    let session_id = field_str(frame, "session_id").to_string();
    let requested = field_int(frame, "lines");
    let lines = if requested > 0 {
        (requested as usize).min(500)
    } else {
        100
    };
    let live = {
        let state = state.lock().unwrap();
        state.sessions.get(&session_id).cloned()
    };
    let Some(live) = live else {
        return Ok(vec![
            ("session_id".into(), str_value(session_id)),
            ("available".into(), JsonValue::Bool(false)),
        ]);
    };
    let live = live.lock().unwrap();
    let bundle = live.vt.snapshot();
    let mut texts: Vec<&str> = bundle
        .current
        .lines
        .iter()
        .map(|line| line.text.as_str())
        .collect();
    while texts.last().is_some_and(|line| line.is_empty()) {
        texts.pop();
    }
    let total = texts.len();
    let tail = &texts[total.saturating_sub(lines)..];
    Ok(vec![
        ("session_id".into(), str_value(session_id)),
        ("available".into(), JsonValue::Bool(true)),
        ("alt_screen".into(), JsonValue::Bool(bundle.alt_screen)),
        ("columns".into(), int_value(bundle.current.columns as i64)),
        ("rows".into(), int_value(bundle.current.rows as i64)),
        (
            "cursor_line".into(),
            int_value(bundle.current.cursor_line as i64),
        ),
        (
            "cursor_column".into(),
            int_value(bundle.current.cursor_column as i64),
        ),
        ("total_lines".into(), int_value(total as i64)),
        ("truncated".into(), JsonValue::Bool(total > lines)),
        ("text".into(), str_value(tail.join("\n"))),
    ])
}

fn subscribe(
    state: &SharedState,
    frame: &JsonObject,
    event_tx: &Sender<EventFrame>,
    connection_id: u64,
) -> Result<EventFrame, String> {
    let session_id = field_str(frame, "session_id").to_string();
    let after_seq = field_int(frame, "after_seq");
    if session_id == "*" {
        // Global lifecycle subscription for automatic tabs.
        let mut state = state.lock().unwrap();
        state.touch();
        state.subscribers.push(Subscriber {
            session_id,
            connection_id,
            tx: event_tx.clone(),
        });
        return Ok(vec![
            ("session_id".into(), str_value("*")),
            ("seq".into(), int_value(0)),
            ("snapshot".into(), str_value("")),
        ]);
    }
    // Snapshot capture and subscriber registration are atomic
    // with respect to chunk feeding: feeding needs the live lock,
    // registration happens while holding it. A chunk broadcast
    // after registration may duplicate the snapshot tail; clients
    // deduplicate by sequence number.
    let mut state = state.lock().unwrap();
    state.touch();
    let live = state
        .sessions
        .get(&session_id)
        .cloned()
        .ok_or_else(|| format!("unknown session {session_id}"))?;
    let live = live.lock().unwrap();
    let bundle = live.vt.snapshot();
    let mut response: EventFrame = vec![
        ("session_id".into(), str_value(session_id.clone())),
        ("seq".into(), int_value(bundle.seq as i64)),
        ("snapshot".into(), str_value(bundle.to_text())),
        ("lease_owner".into(), str_value(live.lease_owner.clone())),
        ("epoch".into(), int_value(live.epoch as i64)),
        ("interactive".into(), JsonValue::Bool(live.interactive)),
        ("held_jsonl".into(), str_value(held_jsonl(&live))),
    ];
    if after_seq >= 0 {
        match live.vt.diff_since(after_seq as u64) {
            Ok(chunks) => {
                let jsonl = chunks
                    .iter()
                    .map(|chunk| {
                        encode_object(&[
                            ("seq", int_value(chunk.seq as i64)),
                            ("stream", str_value(chunk.stream.clone())),
                            ("data_b64", str_value(base64_encode(&chunk.data))),
                        ])
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                response.push(("diff_jsonl".into(), str_value(jsonl)));
            }
            Err(gap) => {
                // Explicit gap plus the resync snapshot above;
                // never pretend the diff is complete.
                response.push(("gap_requested".into(), int_value(gap.requested as i64)));
                response.push(("gap_oldest".into(), int_value(gap.oldest as i64)));
                response.push(("gap_current".into(), int_value(gap.current as i64)));
            }
        }
    }
    state.subscribers.push(Subscriber {
        session_id,
        connection_id,
        tx: event_tx.clone(),
    });
    Ok(response)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn project_line(project_id: &str, name: &str, cwd: &str) -> String {
        project_state_line(&ProjectState {
            project_id: project_id.into(),
            name: name.into(),
            cwd: cwd.into(),
        })
    }

    #[test]
    fn rename_project_changes_display_name_only() {
        let existing = [
            project_line("proj-a", "", "C:\\work\\a"),
            project_line("proj-b", "Bee", "C:\\work\\b"),
        ]
        .join("\n");
        let updated = rename_project_in_tab_state(&existing, "proj-a", "Alpha", "C:\\elsewhere");
        let projects: Vec<ProjectState> = updated.lines().filter_map(parse_project_state).collect();
        assert_eq!(
            projects,
            vec![
                // Identity and root are unchanged by the rename.
                ProjectState {
                    project_id: "proj-a".into(),
                    name: "Alpha".into(),
                    cwd: "C:\\work\\a".into(),
                },
                ProjectState {
                    project_id: "proj-b".into(),
                    name: "Bee".into(),
                    cwd: "C:\\work\\b".into(),
                },
            ]
        );
        // Clearing the name (stored empty) means default display.
        let reset = rename_project_in_tab_state(&updated, "proj-a", "", "");
        let first = parse_project_state(reset.lines().next().unwrap()).unwrap();
        assert_eq!(first.name, "");
        assert_eq!(first.project_id, "proj-a");
        assert_eq!(first.cwd, "C:\\work\\a");
    }

    #[test]
    fn rename_project_appends_unknown_project() {
        let updated = rename_project_in_tab_state("", "proj-new", "New", "C:\\work\\new");
        assert_eq!(
            parse_project_state(&updated).unwrap(),
            ProjectState {
                project_id: "proj-new".into(),
                name: "New".into(),
                cwd: "C:\\work\\new".into(),
            }
        );
    }

    #[test]
    fn stale_sync_neither_reverts_rename_nor_drops_projects() {
        // Stored state after a rename in one window plus a
        // project only that window knows about.
        let stored = [
            project_line("proj-a", "Alpha", "C:\\work\\a"),
            project_line("proj-b", "", "C:\\work\\b"),
        ]
        .join("\n");
        // A stale window syncs its older structure: proj-a under
        // its default name, no proj-b, plus a project of its own.
        let incoming = [
            project_line("proj-a", "", "C:\\work\\a"),
            project_line("proj-c", "", "C:\\work\\c"),
        ]
        .join("\n");
        let merged = merge_tab_state(&stored, &incoming);
        let projects: Vec<ProjectState> = merged.lines().filter_map(parse_project_state).collect();
        assert_eq!(projects.len(), 3);
        assert_eq!(projects[0].name, "Alpha");
        assert_eq!(projects[1].project_id, "proj-b");
        assert_eq!(projects[2].project_id, "proj-c");
    }

    #[test]
    fn display_name_sanitising_matches_tab_titles() {
        assert_eq!(sanitized_display_name("  Alpha  ", "proj-a"), "Alpha");
        assert_eq!(sanitized_display_name("", "proj-a"), "");
        assert_eq!(sanitized_display_name("proj-a", "proj-a"), "");
        assert_eq!(sanitized_display_name("a\tb\nc", "proj-a"), "abc");
        let long = "あ".repeat(100);
        assert_eq!(sanitized_display_name(&long, "proj-a").chars().count(), 64);
    }
    #[test]
    fn shell_state_lines_parse_and_history_lines_do_not() {
        assert_eq!(
            shell_state_from_line(r#"{"kind":"shell_state","state":"idle","ts":1}"#),
            Some(true)
        );
        assert_eq!(
            shell_state_from_line(r#"{"kind":"shell_state","state":"busy","ts":1}"#),
            Some(false)
        );
        assert_eq!(
            shell_state_from_line(r#"{"kind":"history","command":"ls"}"#),
            None
        );
        assert_eq!(shell_state_from_line("not json"), None);
        assert_eq!(
            shell_state_from_line(r#"{"kind":"shell_state","state":"?"}"#),
            None
        );
    }
}

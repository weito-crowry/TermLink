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
use termlink_terminal::{Session, SessionConfig, TerminalSize};

use crate::job::JobGuard;
use crate::ledger::{now_ms, Ledger, SessionKind, SessionRecord, SessionState};
use crate::pipe::{self, PipeConnection, PipeListener};
use crate::protocol::{
    field_int, field_str, int_value, proxy_method_allowed, read_frame, str_value, write_frame,
    Role, PROTOCOL_VERSION,
};
use crate::tabs::{aggregate_tabs, TabConfig};
use crate::vt::VtState;

#[derive(Debug, Clone)]
pub struct CoreOptions {
    pub pipe_name: String,
    pub data_dir: Option<PathBuf>,
    /// Exit after this long with no running session and no GUI
    /// connection. Zero disables idle exit.
    pub idle_exit: Duration,
}

impl Default for CoreOptions {
    fn default() -> Self {
        CoreOptions {
            pipe_name: pipe::DEFAULT_PIPE_NAME.to_string(),
            data_dir: None,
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

struct LiveSession {
    kind: SessionKind,
    vt: VtState,
    human: Option<HumanSession>,
    /// Per-session token issued to the registering Proxy.
    token: Option<String>,
    /// Control messages waiting for the Proxy to poll (stdin
    /// injection and interrupt land here in N2/N4).
    control_queue: VecDeque<String>,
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
        // Lifecycle events also go to global ("*") subscribers so
        // the GUI learns about automatic Codex tabs without
        // polling. Chunk events stay per-session only.
        let lifecycle = frame.iter().any(|(key, value)| {
            key == "event"
                && matches!(
                    value.as_str(),
                    Some("session_registered") | Some("session_state")
                )
        });
        self.subscribers.retain(|subscriber| {
            if subscriber.session_id != session_id && !(lifecycle && subscriber.session_id == "*") {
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
    }));

    if !options.idle_exit.is_zero() {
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
    let client_pid = connection.client_pid;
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
    if role == Role::Gui {
        // GUI role is same-user only. A sandbox-side process
        // claiming the GUI role is rejected even though the pipe
        // ACL let it connect as Proxy.
        let own = pipe::current_user_sid();
        let client = pipe::client_user_sid(client_pid);
        if own.is_none() || client.is_none() || own != client {
            let _ = write_frame(
                &mut writer,
                &[
                    ("type", str_value("error")),
                    ("error", str_value("gui role requires same user as core")),
                ],
            );
            return;
        }
        state.lock().unwrap().gui_connections += 1;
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
            let state = state.lock().unwrap();
            let jsonl = state
                .ledger
                .records
                .iter()
                .map(|record| record.to_line())
                .collect::<Vec<_>>()
                .join("\n");
            let tabs_jsonl = aggregate_tabs(&state.ledger.records, &TabConfig::default())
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
        "register_codex_session" => register_codex_session(state, frame),
        "append_chunk" => append_chunk(state, frame),
        "finish_session" => finish_session(state, frame),
        "poll_control" => poll_control(state, frame),
        "input" => input(state, frame),
        "interrupt" => interrupt(state, frame),
        "resize" => resize(state, frame),
        "close_session" => close_session(state, frame),
        "subscribe" => subscribe(state, frame, event_tx, connection_id),
        "shutdown" => {
            state.lock().unwrap().shutdown = true;
            Ok(Vec::new())
        }
        other => Err(format!("unknown method {other}")),
    }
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

fn create_human_session(state: &SharedState, frame: &JsonObject) -> Result<EventFrame, String> {
    let size = size_from(frame);
    let cwd = field_str(frame, "cwd").to_string();
    let config = SessionConfig {
        cwd: if cwd.is_empty() {
            None
        } else {
            Some(PathBuf::from(&cwd))
        },
        env: Vec::new(),
    };
    let session = Session::spawn(size, &config, || {}).map_err(|error| error.to_string())?;
    let job = session.child_pid().and_then(JobGuard::contain);
    let session_id = {
        let mut state = state.lock().unwrap();
        state.touch();
        let session_id = next_session_id(&mut state, SessionKind::Human);
        state.ledger.upsert(SessionRecord {
            session_id: session_id.clone(),
            kind: SessionKind::Human,
            project_id: field_str(frame, "project_id").to_string(),
            state: SessionState::Running,
            cwd,
            command: String::new(),
            rewritten_command: String::new(),
            execution_id: String::new(),
            codex_thread_id: String::new(),
            created_ms: now_ms(),
            finished_ms: 0,
            exit_code: None,
            lease_owner: "human".into(),
        });
        state.sessions.insert(
            session_id.clone(),
            Arc::new(Mutex::new(LiveSession {
                kind: SessionKind::Human,
                vt: VtState::new(size),
                human: Some(HumanSession { session, _job: job }),
                token: None,
                control_queue: VecDeque::new(),
            })),
        );
        session_id
    };
    spawn_human_pump(Arc::clone(state), session_id.clone());
    Ok(vec![("session_id".into(), str_value(session_id))])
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
                    }
                }
                state.ledger.save();
                state.broadcast(
                    &session_id,
                    session_event(&session_id, SessionState::Exited, Some(code)),
                );
            }
        }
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
        Arc::new(Mutex::new(LiveSession {
            kind: SessionKind::Codex,
            vt: VtState::new(size),
            human: None,
            token: Some(token.clone()),
            control_queue: VecDeque::new(),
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
    if let Some(record) = state.ledger.get_mut(&session_id) {
        record.state = SessionState::Exited;
        record.exit_code = exit_code;
        record.finished_ms = now_ms();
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

fn input(state: &SharedState, frame: &JsonObject) -> Result<EventFrame, String> {
    let session_id = field_str(frame, "session_id").to_string();
    let data = base64_decode(field_str(frame, "data_b64"))
        .ok_or_else(|| "data_b64 is not valid base64".to_string())?;
    let live = live_session(state, &session_id)?;
    let lease_owner = {
        let state = state.lock().unwrap();
        state
            .ledger
            .records
            .iter()
            .find(|record| record.session_id == session_id)
            .map(|record| record.lease_owner.clone())
            .unwrap_or_default()
    };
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
            // Lease acquisition itself is N4. Until then GUI input
            // to a Codex session is denied unless the lease is
            // already human-owned, so input never mixes silently.
            if lease_owner != "human" {
                return Err("input lease is not held by human".into());
            }
            live.control_queue.push_back(encode_object(&[
                ("kind", str_value("stdin")),
                ("data_b64", str_value(base64_encode(&data))),
            ]));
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
    let mut live = live.lock().unwrap();
    live.vt.resize(size);
    if let Some(human) = &mut live.human {
        human.session.resize(size);
    }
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
    if let Some(record) = state.ledger.get_mut(&session_id) {
        if record.state == SessionState::Running {
            record.state = SessionState::Interrupted;
            record.finished_ms = now_ms();
        }
    }
    state.ledger.save();
    state.broadcast(
        &session_id,
        session_event(&session_id, SessionState::Interrupted, None),
    );
    Ok(Vec::new())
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

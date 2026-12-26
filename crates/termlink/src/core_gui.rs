//! GUI side of the Core connection (N3).
//!
//! One background thread owns the control connection and a
//! second thread forwards subscription events. The GUI thread
//! only exchanges channel messages, so a slow or absent Core
//! never blocks rendering: on failure the GUI degrades to local
//! sessions and this thread keeps retrying in the background.

use std::path::PathBuf;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::time::Duration;

use termlink_core::json::{base64_decode, base64_encode, decode_object, JsonValue};
use termlink_core::{HistoryRecord, RecordingFilter};
use termlink_host::protocol::{field_int, field_str, int_value, str_value};
use termlink_host::{CoreClient, Role, SessionRecord, TabGroup};

#[derive(Debug, Clone)]
pub enum CoreEvent {
    Connected {
        records: Vec<SessionRecord>,
        tabs: Vec<TabGroup>,
    },
    Disconnected,
    Chunk {
        session_id: String,
        seq: u64,
        data: Vec<u8>,
    },
    Registered {
        session_id: String,
        kind: String,
        project_id: String,
        codex_thread_id: String,
        command: String,
        rewritten_command: String,
        cwd: String,
        tty: bool,
    },
    State {
        session_id: String,
        state: String,
        exit_code: Option<i64>,
    },
    /// Authoritative grid size set by the focused GUI window;
    /// other windows adopt it for display (multi-GUI).
    Resized {
        session_id: String,
        cols: u16,
        rows: u16,
    },
    Snapshot {
        session_id: String,
        snapshot_text: String,
        gap: bool,
        lease_owner: String,
        interactive: bool,
        held: Vec<HeldItem>,
    },
    Created {
        request_id: u64,
        session_id: String,
    },
    /// Lease state and held Codex input for one session (N4).
    Lease {
        session_id: String,
        lease_owner: String,
        #[allow(dead_code)]
        epoch: u64,
        interactive: bool,
        held: Vec<HeldItem>,
        held_known: bool,
    },
    LeaseConfirmRequired {
        session_id: String,
    },
    /// Human shell prompt state from shell integration:
    /// true while the shell waits at its prompt.
    ShellState {
        session_id: String,
        awaiting_input: bool,
    },
    CreateFailed {
        request_id: u64,
        error: String,
    },
    /// History listing plus recording filter (M4).
    History {
        records: Vec<HistoryRecord>,
        filter: RecordingFilter,
        corrupt_lines: i64,
    },
    /// Persisted project definitions and hidden tabs (M4).
    TabState {
        jsonl: String,
    },
    /// Manual retention pass result (M7 settings screen).
    Retention {
        message: String,
    },
    /// A tab was renamed in some window (title shared via Core).
    TabRenamed {
        tab_id: String,
        title: String,
    },
    /// A project's display name was changed in some window
    /// (shared via Core tab state). Empty name means the
    /// default display (the project id).
    ProjectRenamed {
        project_id: String,
        name: String,
    },
    /// Core rejected a project rename; the GUI keeps the
    /// pending rename and retries after reconnecting.
    ProjectRenameFailed {
        project_id: String,
        error: String,
    },
    /// An ended human tab was restarted (in some window) with a
    /// new session under the same stable tab id.
    TabRestarted {
        tab_id: String,
        session_id: String,
        title: String,
        cwd: String,
        /// The recorded working directory could not be used
        /// (missing folder or no record) and the tab started
        /// at the fallback instead; the GUI says so.
        cwd_fallback: bool,
        recorded_cwd: String,
    },
    /// Answer to a GetTabEnv request: the tab's recorded
    /// restore state (working directory + environment diff)
    /// as JSONL, for the environment-diff view.
    TabEnv {
        tab_id: String,
        found: bool,
        restore_jsonl: String,
    },
}

#[derive(Debug, Clone)]
pub enum CoreCommand {
    CreateHuman {
        request_id: u64,
        project_id: String,
        cwd: String,
        cols: u16,
        rows: u16,
    },
    Input {
        session_id: String,
        data: Vec<u8>,
    },
    Resize {
        session_id: String,
        cols: u16,
        rows: u16,
    },
    Close {
        session_id: String,
    },
    Snapshot {
        session_id: String,
    },
    RefreshList,
    AcquireLease {
        session_id: String,
        confirmed: bool,
    },
    ReleaseLease {
        session_id: String,
    },
    Interrupt {
        session_id: String,
    },
    HeldDecide {
        session_id: String,
        held_id: u64,
        send: bool,
    },
    RefreshHeld {
        session_id: String,
    },
    ListHistory {
        query: String,
        source: String,
        /// Per-tab history filter: accepted tab/session ids.
        tab_ids: Vec<String>,
    },
    DeleteHistory {
        record_id: String,
        query: String,
        source: String,
        tab_ids: Vec<String>,
    },
    PinHistory {
        record_id: String,
        pinned: bool,
        query: String,
        source: String,
        tab_ids: Vec<String>,
    },
    SetRecordingFilter {
        filter: RecordingFilter,
        query: String,
        source: String,
        tab_ids: Vec<String>,
    },
    #[allow(dead_code)]
    GetTabState,
    SetTabState {
        jsonl: String,
    },
    ApplyRetention,
    RenameTab {
        tab_id: String,
        title: String,
    },
    RenameProject {
        project_id: String,
        /// Stored display name; empty resets to the default.
        name: String,
        cwd: String,
    },
    RestartTab {
        tab_id: String,
        cols: u16,
        rows: u16,
    },
    GetTabEnv {
        tab_id: String,
        session_id: String,
    },
}

#[derive(Debug, Clone)]
pub struct HeldItem {
    pub id: u64,
    pub epoch: u64,
    pub eof: bool,
    pub preview: String,
}

fn parse_held(jsonl: &str) -> Vec<HeldItem> {
    jsonl
        .lines()
        .filter_map(|line| decode_object(line).ok())
        .map(|object| {
            let data = base64_decode(field_str(&object, "data_b64")).unwrap_or_default();
            let preview: String = String::from_utf8_lossy(&data)
                .chars()
                .take(80)
                .collect::<String>()
                .replace(['\r', '\n'], " ");
            HeldItem {
                id: field_int(&object, "id").max(0) as u64,
                epoch: field_int(&object, "epoch").max(0) as u64,
                eof: matches!(object.get("eof"), Some(JsonValue::Bool(true))),
                preview,
            }
        })
        .collect()
}

pub struct CoreLink {
    pub commands: Sender<CoreCommand>,
    pub events: Receiver<CoreEvent>,
}

pub fn data_dir() -> Option<PathBuf> {
    if let Ok(dir) = std::env::var("TERMLINK_DATA_DIR") {
        if !dir.is_empty() {
            return Some(PathBuf::from(dir));
        }
    }
    std::env::var("LOCALAPPDATA")
        .ok()
        .filter(|dir| !dir.is_empty())
        .map(|dir| PathBuf::from(dir).join("TermLink").join("data"))
}

fn parse_list(response: &termlink_core::json::JsonObject) -> (Vec<SessionRecord>, Vec<TabGroup>) {
    let records = field_str(response, "sessions_jsonl")
        .lines()
        .filter_map(SessionRecord::from_line)
        .collect();
    let tabs = field_str(response, "tabs_jsonl")
        .lines()
        .filter_map(TabGroup::from_line)
        .collect();
    (records, tabs)
}

/// Start the Core link thread. `on_event` is called after every
/// event is queued (the GUI passes a repaint request).
pub fn start(on_event: impl Fn() + Send + 'static) -> CoreLink {
    let (command_tx, command_rx) = channel::<CoreCommand>();
    let (event_tx, event_rx) = channel::<CoreEvent>();
    std::thread::spawn(move || {
        let send = |event: CoreEvent| -> bool {
            if event_tx.send(event).is_err() {
                return false;
            }
            on_event();
            true
        };
        loop {
            // GUI side may start Core; failure degrades to local
            // sessions and retries below.
            let exe = match std::env::current_exe() {
                Ok(exe) => exe,
                Err(_) => {
                    if !send(CoreEvent::Disconnected) {
                        return;
                    }
                    std::thread::sleep(Duration::from_secs(5));
                    continue;
                }
            };
            let pipe = termlink_host::DEFAULT_PIPE_NAME;
            if !termlink_host::ensure_core(&exe, pipe, data_dir().as_deref()) {
                if !send(CoreEvent::Disconnected) {
                    return;
                }
                // Drain commands that cannot be served so create
                // requests fail fast into local fallback.
                while let Ok(command) = command_rx.try_recv() {
                    if let CoreCommand::CreateHuman { request_id, .. } = command {
                        if !send(CoreEvent::CreateFailed {
                            request_id,
                            error: "core unavailable".into(),
                        }) {
                            return;
                        }
                    }
                }
                std::thread::sleep(Duration::from_secs(3));
                continue;
            }
            let mut control = match CoreClient::connect(pipe, Role::Gui) {
                Ok(client) => client,
                Err(_) => {
                    if !send(CoreEvent::Disconnected) {
                        return;
                    }
                    std::thread::sleep(Duration::from_secs(3));
                    continue;
                }
            };
            let mut events_conn = match CoreClient::connect(pipe, Role::Gui) {
                Ok(client) => client,
                Err(_) => {
                    if !send(CoreEvent::Disconnected) {
                        return;
                    }
                    std::thread::sleep(Duration::from_secs(3));
                    continue;
                }
            };
            // Subscribe to everything before listing, so no chunk
            // or registration is lost between list and snapshot;
            // the GUI deduplicates chunks by sequence number.
            if events_conn
                .request(
                    "subscribe",
                    &[("session_id", str_value("*")), ("after_seq", int_value(-1))],
                )
                .is_err()
            {
                if !send(CoreEvent::Disconnected) {
                    return;
                }
                std::thread::sleep(Duration::from_secs(3));
                continue;
            }
            let (forward_tx, forward_rx) = channel::<CoreEvent>();
            let forward_on_event = {
                // The event reader forwards into a local channel;
                // the command loop below relays to the GUI so a
                // dead GUI channel stops both threads.
                forward_tx.clone()
            };
            std::thread::spawn(move || {
                for event in events_conn.drain_events() {
                    if let Some(mapped) = map_event(&event) {
                        if forward_on_event.send(mapped).is_err() {
                            return;
                        }
                    }
                }
                loop {
                    match events_conn.read_event() {
                        Ok(Some(event)) => {
                            if let Some(mapped) = map_event(&event) {
                                if forward_on_event.send(mapped).is_err() {
                                    return;
                                }
                            }
                        }
                        _ => {
                            let _ = forward_on_event.send(CoreEvent::Disconnected);
                            return;
                        }
                    }
                }
            });
            match control.request("list_sessions", &[]) {
                Ok(response) => {
                    let (records, tabs) = parse_list(&response);
                    if !send(CoreEvent::Connected { records, tabs }) {
                        return;
                    }
                    if let Ok(state) = control.request("get_tab_state", &[]) {
                        if !send(CoreEvent::TabState {
                            jsonl: field_str(&state, "tab_state_jsonl").to_string(),
                        }) {
                            return;
                        }
                    }
                }
                Err(_) => {
                    if !send(CoreEvent::Disconnected) {
                        return;
                    }
                    std::thread::sleep(Duration::from_secs(3));
                    continue;
                }
            }
            // Command loop: relay forwarded events and serve GUI
            // commands until either side dies, then reconnect.
            let mut alive = true;
            while alive {
                while let Ok(event) = forward_rx.try_recv() {
                    let disconnected = matches!(event, CoreEvent::Disconnected);
                    if !send(event) {
                        return;
                    }
                    if disconnected {
                        alive = false;
                    }
                }
                match command_rx.recv_timeout(Duration::from_millis(50)) {
                    Ok(command) => {
                        if !serve(&mut control, command, &send) {
                            alive = false;
                        }
                    }
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return,
                }
                for event in control.drain_events() {
                    if let Some(mapped) = map_event(&event) {
                        if !send(mapped) {
                            return;
                        }
                    }
                }
            }
            std::thread::sleep(Duration::from_secs(2));
        }
    });
    CoreLink {
        commands: command_tx,
        events: event_rx,
    }
}

fn serve(control: &mut CoreClient, command: CoreCommand, send: &dyn Fn(CoreEvent) -> bool) -> bool {
    match command {
        CoreCommand::CreateHuman {
            request_id,
            project_id,
            cwd,
            cols,
            rows,
        } => match control.request(
            "create_human_session",
            &[
                ("project_id", str_value(project_id)),
                ("cwd", str_value(cwd)),
                ("cols", int_value(cols as i64)),
                ("rows", int_value(rows as i64)),
            ],
        ) {
            Ok(response) => send(CoreEvent::Created {
                request_id,
                session_id: field_str(&response, "session_id").to_string(),
            }),
            Err(error) => {
                let _ = send(CoreEvent::CreateFailed {
                    request_id,
                    error: error.to_string(),
                });
                false
            }
        },
        CoreCommand::Input { session_id, data } => control
            .request(
                "input",
                &[
                    ("session_id", str_value(session_id)),
                    ("data_b64", str_value(base64_encode(&data))),
                ],
            )
            .is_ok(),
        CoreCommand::Resize {
            session_id,
            cols,
            rows,
        } => control
            .request(
                "resize",
                &[
                    ("session_id", str_value(session_id)),
                    ("cols", int_value(cols as i64)),
                    ("rows", int_value(rows as i64)),
                ],
            )
            .is_ok(),
        CoreCommand::Close { session_id } => control
            .request("close_session", &[("session_id", str_value(session_id))])
            .is_ok(),
        CoreCommand::Snapshot { session_id } => match control.request(
            "subscribe",
            &[
                ("session_id", str_value(session_id.clone())),
                ("after_seq", int_value(-1)),
            ],
        ) {
            Ok(response) => send(CoreEvent::Snapshot {
                session_id,
                snapshot_text: field_str(&response, "snapshot").to_string(),
                gap: response.get("gap_requested").is_some(),
                lease_owner: field_str(&response, "lease_owner").to_string(),
                interactive: matches!(response.get("interactive"), Some(JsonValue::Bool(true))),
                held: parse_held(field_str(&response, "held_jsonl")),
            }),
            Err(_) => true,
        },
        CoreCommand::AcquireLease {
            session_id,
            confirmed,
        } => match control.request(
            "acquire_lease",
            &[
                ("session_id", str_value(session_id.clone())),
                ("confirmed", JsonValue::Bool(confirmed)),
            ],
        ) {
            Ok(response) => {
                if matches!(
                    response.get("requires_confirm"),
                    Some(JsonValue::Bool(true))
                ) {
                    send(CoreEvent::LeaseConfirmRequired { session_id })
                } else {
                    // Refresh held list together with the lease.
                    match control.request(
                        "list_held",
                        &[("session_id", str_value(session_id.clone()))],
                    ) {
                        Ok(held) => send(lease_event(&session_id, &held)),
                        Err(_) => true,
                    }
                }
            }
            Err(_) => true,
        },
        CoreCommand::ReleaseLease { session_id } => {
            let _ = control.request(
                "release_lease",
                &[("session_id", str_value(session_id.clone()))],
            );
            match control.request(
                "list_held",
                &[("session_id", str_value(session_id.clone()))],
            ) {
                Ok(held) => send(lease_event(&session_id, &held)),
                Err(_) => true,
            }
        }
        CoreCommand::Interrupt { session_id } => control
            .request("interrupt", &[("session_id", str_value(session_id))])
            .is_ok(),
        CoreCommand::HeldDecide {
            session_id,
            held_id,
            send: decision,
        } => {
            let _ = control.request(
                "held_decide",
                &[
                    ("session_id", str_value(session_id.clone())),
                    ("held_id", int_value(held_id as i64)),
                    (
                        "decision",
                        str_value(if decision { "send" } else { "discard" }),
                    ),
                ],
            );
            match control.request(
                "list_held",
                &[("session_id", str_value(session_id.clone()))],
            ) {
                Ok(held) => send(lease_event(&session_id, &held)),
                Err(_) => true,
            }
        }
        CoreCommand::RefreshHeld { session_id } => {
            match control.request(
                "list_held",
                &[("session_id", str_value(session_id.clone()))],
            ) {
                Ok(held) => send(lease_event(&session_id, &held)),
                Err(_) => true,
            }
        }
        CoreCommand::ListHistory {
            query,
            source,
            tab_ids,
        } => fetch_history(control, &query, &source, &tab_ids, send),
        CoreCommand::DeleteHistory {
            record_id,
            query,
            source,
            tab_ids,
        } => {
            let _ = control.request("delete_history", &[("record_id", str_value(record_id))]);
            fetch_history(control, &query, &source, &tab_ids, send)
        }
        CoreCommand::PinHistory {
            record_id,
            pinned,
            query,
            source,
            tab_ids,
        } => {
            let _ = control.request(
                "pin_history",
                &[
                    ("record_id", str_value(record_id)),
                    ("pinned", JsonValue::Bool(pinned)),
                ],
            );
            fetch_history(control, &query, &source, &tab_ids, send)
        }
        CoreCommand::SetRecordingFilter {
            filter,
            query,
            source,
            tab_ids,
        } => {
            let _ = control.request(
                "set_recording_filter",
                &[("filter", str_value(filter.to_line()))],
            );
            fetch_history(control, &query, &source, &tab_ids, send)
        }
        CoreCommand::GetTabState => match control.request("get_tab_state", &[]) {
            Ok(response) => send(CoreEvent::TabState {
                jsonl: field_str(&response, "tab_state_jsonl").to_string(),
            }),
            Err(_) => true,
        },
        CoreCommand::SetTabState { jsonl } => control
            .request("set_tab_state", &[("tab_state_jsonl", str_value(jsonl))])
            .is_ok(),
        CoreCommand::ApplyRetention => match control.request("apply_retention", &[]) {
            Ok(response) => send(CoreEvent::Retention {
                message: format!(
                    "清掃完了: チャンク {} 件、観測 {} 件、履歴 {} 件を削除しました",
                    field_int(&response, "chunks_removed"),
                    field_int(&response, "observations_removed"),
                    field_int(&response, "history_pruned")
                ),
            }),
            Err(error) => send(CoreEvent::Retention {
                message: format!("清掃に失敗しました: {error}"),
            }),
        },
        CoreCommand::RenameTab { tab_id, title } => control
            .request(
                "rename_tab",
                &[("tab_id", str_value(tab_id)), ("title", str_value(title))],
            )
            .is_ok(),
        // A rejected rename (e.g. an older Core still running)
        // must not tear down the connection: report it so the
        // GUI can keep the rename pending and retry on the next
        // reconnect instead of looping.
        CoreCommand::RenameProject {
            project_id,
            name,
            cwd,
        } => match control.request(
            "rename_project",
            &[
                ("project_id", str_value(project_id.clone())),
                ("name", str_value(name)),
                ("cwd", str_value(cwd)),
            ],
        ) {
            Ok(_) => true,
            // Server-side rejection arrives as ErrorKind::Other;
            // a dead connection must still trigger reconnect.
            Err(error) if error.kind() == std::io::ErrorKind::Other => {
                send(CoreEvent::ProjectRenameFailed {
                    project_id,
                    error: error.to_string(),
                })
            }
            Err(_) => false,
        },
        // The tab_restarted broadcast updates every window,
        // including this one; no direct event is needed here.
        CoreCommand::RestartTab { tab_id, cols, rows } => control
            .request(
                "restart_human_tab",
                &[
                    ("tab_id", str_value(tab_id)),
                    ("cols", int_value(cols as i64)),
                    ("rows", int_value(rows as i64)),
                ],
            )
            .is_ok(),
        CoreCommand::GetTabEnv { tab_id, session_id } => match control.request(
            "get_tab_env",
            &[
                ("tab_id", str_value(tab_id.clone())),
                ("session_id", str_value(session_id)),
            ],
        ) {
            Ok(response) => send(CoreEvent::TabEnv {
                tab_id,
                found: matches!(response.get("found"), Some(JsonValue::Bool(true))),
                restore_jsonl: field_str(&response, "restore_jsonl").to_string(),
            }),
            // An older Core without the method must not tear
            // down the connection; report "no record".
            Err(error) if error.kind() == std::io::ErrorKind::Other => send(CoreEvent::TabEnv {
                tab_id,
                found: false,
                restore_jsonl: String::new(),
            }),
            Err(_) => false,
        },
        CoreCommand::RefreshList => match control.request("list_sessions", &[]) {
            Ok(response) => {
                let (records, tabs) = parse_list(&response);
                send(CoreEvent::Connected { records, tabs })
            }
            Err(_) => false,
        },
    }
}

fn fetch_history(
    control: &mut CoreClient,
    query: &str,
    source: &str,
    tab_ids: &[String],
    send: &dyn Fn(CoreEvent) -> bool,
) -> bool {
    let Ok(response) = control.request(
        "list_history",
        &[
            ("query", str_value(query.to_string())),
            ("source", str_value(source.to_string())),
            ("tab_ids", str_value(tab_ids.join(","))),
            ("limit", int_value(500)),
        ],
    ) else {
        return true;
    };
    let records = field_str(&response, "history_jsonl")
        .lines()
        .filter_map(HistoryRecord::from_line)
        .collect();
    let filter = control
        .request("get_recording_filter", &[])
        .ok()
        .and_then(|response| RecordingFilter::from_line(field_str(&response, "filter")))
        .unwrap_or_default();
    send(CoreEvent::History {
        records,
        filter,
        corrupt_lines: field_int(&response, "corrupt_lines"),
    })
}

fn lease_event(session_id: &str, response: &termlink_core::json::JsonObject) -> CoreEvent {
    CoreEvent::Lease {
        session_id: session_id.to_string(),
        lease_owner: field_str(response, "lease_owner").to_string(),
        epoch: field_int(response, "epoch").max(0) as u64,
        interactive: matches!(response.get("interactive"), Some(JsonValue::Bool(true))),
        held: parse_held(field_str(response, "held_jsonl")),
        held_known: true,
    }
}

fn map_event(frame: &termlink_core::json::JsonObject) -> Option<CoreEvent> {
    match field_str(frame, "event") {
        "chunk" => Some(CoreEvent::Chunk {
            session_id: field_str(frame, "session_id").to_string(),
            seq: field_int(frame, "seq").max(0) as u64,
            data: base64_decode(field_str(frame, "data_b64")).unwrap_or_default(),
        }),
        "session_registered" => Some(CoreEvent::Registered {
            session_id: field_str(frame, "session_id").to_string(),
            kind: field_str(frame, "kind").to_string(),
            project_id: field_str(frame, "project_id").to_string(),
            codex_thread_id: field_str(frame, "codex_thread_id").to_string(),
            command: field_str(frame, "command").to_string(),
            rewritten_command: field_str(frame, "rewritten_command").to_string(),
            cwd: field_str(frame, "cwd").to_string(),
            tty: matches!(frame.get("tty"), Some(JsonValue::Bool(true))),
        }),
        "tab_renamed" => Some(CoreEvent::TabRenamed {
            tab_id: field_str(frame, "tab_id").to_string(),
            title: field_str(frame, "title").to_string(),
        }),
        "project_renamed" => Some(CoreEvent::ProjectRenamed {
            project_id: field_str(frame, "project_id").to_string(),
            name: field_str(frame, "name").to_string(),
        }),
        "tab_restarted" => Some(CoreEvent::TabRestarted {
            tab_id: field_str(frame, "tab_id").to_string(),
            session_id: field_str(frame, "session_id").to_string(),
            title: field_str(frame, "title").to_string(),
            cwd: field_str(frame, "cwd").to_string(),
            cwd_fallback: matches!(frame.get("cwd_fallback"), Some(JsonValue::Bool(true))),
            recorded_cwd: field_str(frame, "recorded_cwd").to_string(),
        }),
        "session_resize" => Some(CoreEvent::Resized {
            session_id: field_str(frame, "session_id").to_string(),
            cols: field_int(frame, "cols").clamp(1, 1000) as u16,
            rows: field_int(frame, "rows").clamp(1, 1000) as u16,
        }),
        "lease" => Some(CoreEvent::Lease {
            session_id: field_str(frame, "session_id").to_string(),
            lease_owner: field_str(frame, "lease_owner").to_string(),
            epoch: field_int(frame, "epoch").max(0) as u64,
            interactive: false,
            // Held contents are fetched via RefreshHeld; the
            // event only signals that they changed.
            held: Vec::new(),
            held_known: false,
        }),
        "shell_state" => Some(CoreEvent::ShellState {
            session_id: field_str(frame, "session_id").to_string(),
            awaiting_input: matches!(frame.get("awaiting_input"), Some(JsonValue::Bool(true))),
        }),
        "session_state" => Some(CoreEvent::State {
            session_id: field_str(frame, "session_id").to_string(),
            state: field_str(frame, "state").to_string(),
            exit_code: frame
                .get("exit_code")
                .and_then(|value| value.as_int())
                .or_else(|| match frame.get("exit_code") {
                    Some(JsonValue::Null) => None,
                    _ => None,
                }),
        }),
        _ => None,
    }
}

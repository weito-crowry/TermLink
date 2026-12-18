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

use termlink_core::json::{base64_decode, base64_encode, JsonValue};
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
    },
    State {
        session_id: String,
        state: String,
        exit_code: Option<i64>,
    },
    Snapshot {
        session_id: String,
        snapshot_text: String,
        gap: bool,
    },
    Created {
        request_id: u64,
        session_id: String,
    },
    CreateFailed {
        request_id: u64,
        error: String,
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
}

pub struct CoreLink {
    pub commands: Sender<CoreCommand>,
    pub events: Receiver<CoreEvent>,
}

fn data_dir() -> Option<PathBuf> {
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
            }),
            Err(_) => true,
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

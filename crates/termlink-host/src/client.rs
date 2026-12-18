//! Core IPC client used by the GUI (N3), the Proxy (N2) and
//! tests. Also owns `ensure_core`: start Core on demand when it
//! is not already running (design v2.1 section 3.4). Only the
//! GUI side starts Core; a sandbox-side Proxy must not, because
//! a Core it spawns would inherit sandbox restrictions.

use std::collections::VecDeque;
use std::fs::File;
use std::io;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use termlink_core::json::{JsonObject, JsonValue};

use crate::pipe;
use crate::protocol::{
    field_int, field_str, int_value, read_frame, str_value, write_frame, Role, PROTOCOL_VERSION,
};

pub struct CoreClient {
    reader: File,
    writer: File,
    next_id: i64,
    pending_events: VecDeque<JsonObject>,
    pub sandbox_detected: bool,
}

impl CoreClient {
    pub fn connect(pipe_name: &str, role: Role) -> io::Result<CoreClient> {
        let file = pipe::connect_client(pipe_name)?;
        let writer = file.try_clone()?;
        let mut client = CoreClient {
            reader: file,
            writer,
            next_id: 1,
            pending_events: VecDeque::new(),
            sandbox_detected: false,
        };
        write_frame(
            &mut client.writer,
            &[
                ("type", str_value("hello")),
                ("role", str_value(role.as_str())),
                ("protocol_version", int_value(PROTOCOL_VERSION)),
            ],
        )?;
        let hello = read_frame(&mut client.reader)?
            .ok_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "core closed hello"))?;
        if field_str(&hello, "type") != "hello_ok" {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                field_str(&hello, "error").to_string(),
            ));
        }
        client.sandbox_detected =
            matches!(hello.get("sandbox_detected"), Some(JsonValue::Bool(true)));
        Ok(client)
    }

    /// Send one request and wait for its response. Subscription
    /// events that arrive first are queued and returned by
    /// `drain_events` / `read_event`, never dropped.
    pub fn request(
        &mut self,
        method: &str,
        fields: &[(&str, JsonValue)],
    ) -> io::Result<JsonObject> {
        let id = self.next_id;
        self.next_id += 1;
        let mut frame: Vec<(&str, JsonValue)> = vec![
            ("type", str_value("request")),
            ("id", int_value(id)),
            ("method", str_value(method)),
        ];
        frame.extend(fields.iter().cloned());
        write_frame(&mut self.writer, &frame)?;
        loop {
            let response = read_frame(&mut self.reader)?
                .ok_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "core closed"))?;
            if field_str(&response, "type") == "event" {
                self.pending_events.push_back(response);
                continue;
            }
            if field_str(&response, "type") == "response" && field_int(&response, "id") == id {
                if matches!(response.get("ok"), Some(JsonValue::Bool(true))) {
                    return Ok(response);
                }
                return Err(io::Error::new(
                    io::ErrorKind::Other,
                    field_str(&response, "error").to_string(),
                ));
            }
        }
    }

    /// Events queued while waiting for a response.
    pub fn drain_events(&mut self) -> Vec<JsonObject> {
        self.pending_events.drain(..).collect()
    }

    /// Read the next subscription event frame. Blocks.
    pub fn read_event(&mut self) -> io::Result<Option<JsonObject>> {
        if let Some(event) = self.pending_events.pop_front() {
            return Ok(Some(event));
        }
        loop {
            let frame = read_frame(&mut self.reader)?;
            match frame {
                Some(frame) if field_str(&frame, "type") == "event" => return Ok(Some(frame)),
                Some(_) => continue,
                None => return Ok(None),
            }
        }
    }
}

/// Make sure Core is running, starting it from `exe_path` when it
/// is not. Returns true when Core answered a ping. Failure is not
/// fatal for callers: the GUI keeps working without Core-owned
/// sessions and the Proxy degrades to file observation.
pub fn ensure_core(exe_path: &Path, pipe_name: &str, data_dir: Option<&Path>) -> bool {
    if ping(pipe_name) {
        return true;
    }
    let mut command = Command::new(exe_path);
    command.arg("core").arg("--pipe").arg(pipe_name);
    if let Some(data_dir) = data_dir {
        command.arg("--data-dir").arg(data_dir);
    }
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // CREATE_NO_WINDOW: Core is a background host process.
        command.creation_flags(0x0800_0000);
    }
    if command.spawn().is_err() {
        return false;
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if ping(pipe_name) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    false
}

fn ping(pipe_name: &str) -> bool {
    match CoreClient::connect(pipe_name, Role::Gui) {
        Ok(mut client) => client.request("ping", &[]).is_ok(),
        Err(_) => false,
    }
}

//! Windows Named Pipe transport for Core IPC (design v2.1
//! section 4.1, experiment X1).
//!
//! ACL is the minimum X1 measured working: full access for the
//! current user, generic read/write for the sandbox user that
//! Codex commands run as, nobody else. Remote (network) pipe
//! clients are rejected by the pipe mode itself. If the sandbox
//! account cannot be detected, the pipe is current-user only and
//! sandbox-side proxies degrade to file observation instead of
//! widening the ACL.
//!
//! This module and `job` are the crate's only `unsafe` FFI.

use std::io::{self, Read, Write};
use std::path::Path;

/// Default pipe name. Deterministic so a sandbox-side proxy can
/// find Core without knowing the GUI user's identity; the ACL and
/// role authentication are what separate callers, not the name.
pub const DEFAULT_PIPE_NAME: &str = r"\\.\pipe\termlink-core-v1";

/// Candidate accounts Codex sandbox commands may run as. X1
/// measured `CodexSandboxOffline`; the online variant is tried
/// next so an environment change degrades to detection instead
/// of silently losing Proxy connectivity. The first account
/// that resolves wins: the ACL never grants more than one
/// sandbox account, and never a broad group.
pub fn sandbox_account_candidates(override_name: Option<&str>) -> Vec<String> {
    let mut candidates: Vec<String> = Vec::new();
    if let Some(name) = override_name.filter(|name| !name.trim().is_empty()) {
        candidates.push(name.trim().to_string());
    }
    for name in ["CodexSandboxOffline", "CodexSandboxOnline"] {
        if !candidates.iter().any(|existing| existing == name) {
            candidates.push(name.to_string());
        }
    }
    candidates
}

fn sandbox_account_candidates_from_env() -> Vec<String> {
    sandbox_account_candidates(std::env::var("TERMLINK_SANDBOX_USER").ok().as_deref())
}

/// Build the pipe security descriptor SDDL. Pure function so the
/// minimum-ACL shape is unit-testable without Windows calls.
pub fn pipe_sddl(current_user_sid: &str, sandbox_sid: Option<&str>) -> String {
    match sandbox_sid {
        Some(sandbox_sid) => format!("D:P(A;;GA;;;{current_user_sid})(A;;GRGW;;;{sandbox_sid})"),
        None => format!("D:P(A;;GA;;;{current_user_sid})"),
    }
}

/// One accepted pipe connection. Implements `Read`/`Write` over
/// the raw handle so protocol framing stays transport-agnostic.
pub struct PipeConnection {
    #[cfg(windows)]
    handle: windows_sys::Win32::Foundation::HANDLE,
    /// Per-handle overlapped event. The pipe is created with
    /// FILE_FLAG_OVERLAPPED because synchronous handles serialise
    /// a pending read against a concurrent write on the same
    /// instance, which deadlocks request/response plus events.
    #[cfg(windows)]
    event: windows_sys::Win32::Foundation::HANDLE,
    pub client_pid: u32,
    pub client_session_id: u32,
}

// SAFETY: the handle is owned exclusively by this connection and
// moved between threads whole; it is never shared concurrently.
#[cfg(windows)]
unsafe impl Send for PipeConnection {}

impl Read for PipeConnection {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        #[cfg(windows)]
        {
            read_handle(self.handle, self.event, buffer)
        }
        #[cfg(not(windows))]
        {
            let _ = buffer;
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "named pipes need Windows",
            ))
        }
    }
}

impl Write for PipeConnection {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        #[cfg(windows)]
        {
            write_handle(self.handle, self.event, buffer)
        }
        #[cfg(not(windows))]
        {
            let _ = buffer;
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "named pipes need Windows",
            ))
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(windows)]
impl Drop for PipeConnection {
    fn drop(&mut self) {
        // SAFETY: handle owned by this connection, closed once.
        unsafe {
            windows_sys::Win32::System::Pipes::DisconnectNamedPipe(self.handle);
            windows_sys::Win32::Foundation::CloseHandle(self.handle);
            windows_sys::Win32::Foundation::CloseHandle(self.event);
        }
    }
}

/// Listening side: creates one pipe instance at a time and blocks
/// in `accept`. The server loop spawns a thread per connection
/// and immediately accepts the next.
pub struct PipeListener {
    name: String,
    sddl: String,
    first: bool,
    pub sandbox_detected: bool,
    /// Detected sandbox account name (never its SID), for
    /// diagnostics. Empty when undetected; Proxy connections
    /// then degrade to file observation.
    pub sandbox_account: String,
}

impl PipeListener {
    pub fn bind(name: &str) -> io::Result<PipeListener> {
        #[cfg(windows)]
        {
            let current_sid = current_user_sid()
                .ok_or_else(|| io::Error::new(io::ErrorKind::Other, "cannot read own SID"))?;
            let mut sandbox_sid = None;
            let mut sandbox_account = String::new();
            for candidate in sandbox_account_candidates_from_env() {
                if let Some(sid) = lookup_account_sid(&candidate) {
                    sandbox_sid = Some(sid);
                    sandbox_account = candidate;
                    break;
                }
            }
            let sandbox_detected = sandbox_sid.is_some();
            Ok(PipeListener {
                name: name.to_string(),
                sddl: pipe_sddl(&current_sid, sandbox_sid.as_deref()),
                first: true,
                sandbox_detected,
                sandbox_account,
            })
        }
        #[cfg(not(windows))]
        {
            let _ = name;
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "named pipes need Windows",
            ))
        }
    }

    pub fn accept(&mut self) -> io::Result<PipeConnection> {
        #[cfg(windows)]
        {
            let connection = accept_windows(&self.name, &self.sddl, self.first)?;
            self.first = false;
            Ok(connection)
        }
        #[cfg(not(windows))]
        {
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "named pipes need Windows",
            ))
        }
    }
}

impl PipeConnection {
    /// Duplicate the handle so a writer thread can own one copy
    /// while the reader thread owns the other; duplex pipes allow
    /// concurrent read and write on separate handles.
    pub fn try_clone(&self) -> io::Result<PipeConnection> {
        #[cfg(windows)]
        {
            use windows_sys::Win32::Foundation::{DuplicateHandle, DUPLICATE_SAME_ACCESS, FALSE};
            use windows_sys::Win32::System::Threading::GetCurrentProcess;
            // SAFETY: source handle is live; the duplicate is owned
            // by the returned connection and closed exactly once.
            unsafe {
                let process = GetCurrentProcess();
                let mut duplicate = std::ptr::null_mut();
                let ok = DuplicateHandle(
                    process,
                    self.handle,
                    process,
                    &mut duplicate,
                    0,
                    FALSE,
                    DUPLICATE_SAME_ACCESS,
                );
                if ok == FALSE || duplicate.is_null() {
                    return Err(io::Error::last_os_error());
                }
                let event = create_event()?;
                Ok(PipeConnection {
                    handle: duplicate,
                    event,
                    client_pid: self.client_pid,
                    client_session_id: self.client_session_id,
                })
            }
        }
        #[cfg(not(windows))]
        {
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "named pipes need Windows",
            ))
        }
    }
}

/// Single-instance guard for Core. Holding it for the process
/// lifetime makes a second Core exit instead of splitting the
/// session registry.
pub struct InstanceGuard {
    #[cfg(windows)]
    handle: windows_sys::Win32::Foundation::HANDLE,
}

#[cfg(windows)]
impl Drop for InstanceGuard {
    fn drop(&mut self) {
        // SAFETY: handle owned by this guard, closed once.
        unsafe {
            windows_sys::Win32::Foundation::CloseHandle(self.handle);
        }
    }
}

/// Returns `Ok(Some(guard))` when this process is the instance,
/// `Ok(None)` when another Core already holds it.
pub fn acquire_instance(pipe_name: &str) -> io::Result<Option<InstanceGuard>> {
    #[cfg(windows)]
    {
        acquire_instance_windows(pipe_name)
    }
    #[cfg(not(windows))]
    {
        let _ = pipe_name;
        Ok(Some(InstanceGuard {}))
    }
}

/// SID string of the user this process runs as.
pub fn current_user_sid() -> Option<String> {
    #[cfg(windows)]
    {
        process_user_sid(unsafe { windows_sys::Win32::System::Threading::GetCurrentProcess() })
    }
    #[cfg(not(windows))]
    {
        None
    }
}

/// Same-user decision for GUI/MCP role authentication. Both
/// SIDs must be readable and identical; an unreadable client SID
/// (including the sandbox account, whose SID simply differs)
/// never authenticates.
pub fn same_user(own: Option<&str>, client: Option<&str>) -> bool {
    match (own, client) {
        (Some(own), Some(client)) => own == client,
        _ => false,
    }
}

impl PipeConnection {
    /// SID string of the user on the other end of this pipe,
    /// obtained by impersonating the pipe client and reading the
    /// impersonation token. This is the canonical named-pipe
    /// client authentication: it works across logon sessions and
    /// integrity levels, where opening the client process token
    /// from Core fails (a medium-integrity Core cannot open the
    /// token of a high-integrity client such as an SSH session,
    /// even for the same user; measured 2026-12-25). The thread
    /// reverts to its own token before returning, on every path.
    pub fn client_user_sid(&self) -> Option<String> {
        #[cfg(windows)]
        {
            impersonated_client_sid(self.handle)
                .or_else(|| client_process_user_sid(self.client_pid))
        }
        #[cfg(not(windows))]
        {
            None
        }
    }
}

/// Fallback client identification through the client process
/// token. OpenProcessToken needs PROCESS_QUERY_INFORMATION on
/// the process handle; the limited variant is not enough.
fn client_process_user_sid(pid: u32) -> Option<String> {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::{CloseHandle, FALSE};
        use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_INFORMATION};
        // SAFETY: handle checked and closed exactly once.
        unsafe {
            let process = OpenProcess(PROCESS_QUERY_INFORMATION, FALSE, pid);
            if process.is_null() {
                return None;
            }
            let sid = process_user_sid(process);
            CloseHandle(process);
            sid
        }
    }
    #[cfg(not(windows))]
    {
        let _ = pid;
        None
    }
}

/// Whether a failed client connect is worth retrying: 231
/// ERROR_PIPE_BUSY (all instances busy between accepts), 2
/// ERROR_FILE_NOT_FOUND (Core has not created the pipe yet) and
/// 233 ERROR_PIPE_NOT_CONNECTED (an instance was disconnected
/// between the client's open and the server's accept, seen on
/// rapid reconnects 2026-12-25). Anything else, notably access
/// denied from the ACL, fails at once.
fn connect_retryable(raw_os_error: Option<i32>) -> bool {
    matches!(raw_os_error, Some(231) | Some(2) | Some(233))
}

/// Connect as a client. Retries briefly while all pipe instances
/// are busy, which happens when Core is between accepts.

pub fn connect_client(pipe_name: &str) -> io::Result<std::fs::File> {
    let mut last_error = None;
    for _ in 0..50 {
        match std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(Path::new(pipe_name))
        {
            Ok(file) => return Ok(file),
            Err(error) => {
                let retryable = connect_retryable(error.raw_os_error());

                last_error = Some(error);
                if !retryable {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
        }
    }
    Err(last_error.unwrap_or_else(|| io::Error::new(io::ErrorKind::NotFound, "pipe not found")))
}

#[cfg(windows)]
fn create_event() -> io::Result<windows_sys::Win32::Foundation::HANDLE> {
    use windows_sys::Win32::Foundation::FALSE;
    use windows_sys::Win32::System::Threading::CreateEventW;
    // SAFETY: manual-reset event, initially unsignalled, no name.
    let event = unsafe { CreateEventW(std::ptr::null(), TRUE, FALSE, std::ptr::null()) };
    if event.is_null() {
        return Err(io::Error::last_os_error());
    }
    Ok(event)
}

#[cfg(windows)]
const TRUE: windows_sys::Win32::Foundation::BOOL = 1;

#[cfg(windows)]
fn overlapped_io(
    handle: windows_sys::Win32::Foundation::HANDLE,
    event: windows_sys::Win32::Foundation::HANDLE,
    start: impl FnOnce(*mut windows_sys::Win32::System::IO::OVERLAPPED) -> i32,
) -> io::Result<u32> {
    use windows_sys::Win32::Foundation::FALSE;
    use windows_sys::Win32::System::Threading::ResetEvent;
    use windows_sys::Win32::System::IO::{GetOverlappedResult, OVERLAPPED};
    // SAFETY: the OVERLAPPED struct and event outlive the wait;
    // the caller keeps its buffer alive until this returns.
    unsafe {
        ResetEvent(event);
        let mut overlapped: OVERLAPPED = std::mem::zeroed();
        overlapped.hEvent = event;
        let ok = start(&mut overlapped);
        if ok == FALSE {
            let error = io::Error::last_os_error();
            // 997 = ERROR_IO_PENDING: completion via the event.
            if error.raw_os_error() != Some(997) {
                return Err(error);
            }
        }
        let mut transferred: u32 = 0;
        let ok = GetOverlappedResult(handle, &overlapped, &mut transferred, TRUE);
        if ok == FALSE {
            return Err(io::Error::last_os_error());
        }
        Ok(transferred)
    }
}

#[cfg(windows)]
fn read_handle(
    handle: windows_sys::Win32::Foundation::HANDLE,
    event: windows_sys::Win32::Foundation::HANDLE,
    buffer: &mut [u8],
) -> io::Result<usize> {
    use windows_sys::Win32::Storage::FileSystem::ReadFile;
    let length = buffer.len() as u32;
    let pointer = buffer.as_mut_ptr();
    // SAFETY: pointer/length describe the caller's buffer, kept
    // alive by overlapped_io's wait.
    let result = overlapped_io(handle, event, |overlapped| unsafe {
        ReadFile(handle, pointer, length, std::ptr::null_mut(), overlapped)
    });
    match result {
        Ok(read) => Ok(read as usize),
        Err(error) => {
            // 109 = ERROR_BROKEN_PIPE: peer closed, report EOF.
            if error.raw_os_error() == Some(109) {
                Ok(0)
            } else {
                Err(error)
            }
        }
    }
}

#[cfg(windows)]
fn write_handle(
    handle: windows_sys::Win32::Foundation::HANDLE,
    event: windows_sys::Win32::Foundation::HANDLE,
    buffer: &[u8],
) -> io::Result<usize> {
    use windows_sys::Win32::Storage::FileSystem::WriteFile;
    let length = buffer.len() as u32;
    let pointer = buffer.as_ptr();
    // SAFETY: pointer/length describe the caller's buffer, kept
    // alive by overlapped_io's wait.
    let written = overlapped_io(handle, event, |overlapped| unsafe {
        WriteFile(handle, pointer, length, std::ptr::null_mut(), overlapped)
    })?;
    Ok(written as usize)
}

#[cfg(windows)]
fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(windows)]
fn accept_windows(name: &str, sddl: &str, first: bool) -> io::Result<PipeConnection> {
    use windows_sys::Win32::Foundation::{CloseHandle, FALSE, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Security::Authorization::ConvertStringSecurityDescriptorToSecurityDescriptorW;
    use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED, PIPE_ACCESS_DUPLEX,
    };
    use windows_sys::Win32::System::Pipes::{
        ConnectNamedPipe, CreateNamedPipeW, GetNamedPipeClientProcessId,
        GetNamedPipeClientSessionId, PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS,
        PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES, PIPE_WAIT,
    };

    // SAFETY: every handle/pointer is checked; the security
    // descriptor is freed after the pipe instance is created
    // (CreateNamedPipe copies it), and the pipe handle is either
    // returned inside PipeConnection or closed on error.
    unsafe {
        let mut descriptor: *mut core::ffi::c_void = std::ptr::null_mut();
        let sddl_wide = wide(sddl);
        let converted = ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl_wide.as_ptr(),
            1, // SDDL_REVISION_1
            &mut descriptor,
            std::ptr::null_mut(),
        );
        if converted == FALSE || descriptor.is_null() {
            return Err(io::Error::last_os_error());
        }
        let attributes = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor,
            bInheritHandle: FALSE,
        };
        let mut open_mode = PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED;
        if first {
            open_mode |= FILE_FLAG_FIRST_PIPE_INSTANCE;
        }
        let name_wide = wide(name);
        let handle = CreateNamedPipeW(
            name_wide.as_ptr(),
            open_mode,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            PIPE_UNLIMITED_INSTANCES,
            64 * 1024,
            64 * 1024,
            0,
            &attributes,
        );
        windows_sys::Win32::Foundation::LocalFree(descriptor as _);
        if handle == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        // Overlapped connect: wait on a dedicated event when the
        // connection is pending.
        let connect_event = match create_event() {
            Ok(event) => event,
            Err(error) => {
                CloseHandle(handle);
                return Err(error);
            }
        };
        let mut overlapped: windows_sys::Win32::System::IO::OVERLAPPED = std::mem::zeroed();
        overlapped.hEvent = connect_event;
        let connected = ConnectNamedPipe(handle, &mut overlapped);
        if connected == FALSE {
            let error = io::Error::last_os_error();
            match error.raw_os_error() {
                // 535 = ERROR_PIPE_CONNECTED: client connected
                // between creation and ConnectNamedPipe.
                Some(535) => {}
                // 997 = ERROR_IO_PENDING: wait for the client.
                Some(997) => {
                    let mut transferred: u32 = 0;
                    let ok = windows_sys::Win32::System::IO::GetOverlappedResult(
                        handle,
                        &overlapped,
                        &mut transferred,
                        TRUE,
                    );
                    if ok == FALSE {
                        let error = io::Error::last_os_error();
                        CloseHandle(connect_event);
                        CloseHandle(handle);
                        return Err(error);
                    }
                }
                _ => {
                    CloseHandle(connect_event);
                    CloseHandle(handle);
                    return Err(error);
                }
            }
        }
        CloseHandle(connect_event);
        let mut client_pid: u32 = 0;
        let mut client_session_id: u32 = 0;
        GetNamedPipeClientProcessId(handle, &mut client_pid);
        GetNamedPipeClientSessionId(handle, &mut client_session_id);
        let event = match create_event() {
            Ok(event) => event,
            Err(error) => {
                CloseHandle(handle);
                return Err(error);
            }
        };
        Ok(PipeConnection {
            handle,
            event,
            client_pid,
            client_session_id,
        })
    }
}

#[cfg(windows)]
fn acquire_instance_windows(pipe_name: &str) -> io::Result<Option<InstanceGuard>> {
    use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, FALSE};
    use windows_sys::Win32::System::Threading::CreateMutexW;

    // Mutex name derives from the pipe name so test instances with
    // unique pipe names do not collide with the real Core.
    let suffix: String = pipe_name
        .chars()
        .map(|ch| if ch.is_ascii_alphanumeric() { ch } else { '-' })
        .collect();
    let name = wide(&format!(r"Local\TermLinkCore-{suffix}"));
    // SAFETY: name is NUL-terminated; handle checked and owned by
    // the returned guard or closed here.
    unsafe {
        let handle = CreateMutexW(std::ptr::null(), FALSE, name.as_ptr());
        if handle.is_null() {
            return Err(io::Error::last_os_error());
        }
        // 183 = ERROR_ALREADY_EXISTS.
        if GetLastError() == 183 {
            CloseHandle(handle);
            return Ok(None);
        }
        Ok(Some(InstanceGuard { handle }))
    }
}

#[cfg(windows)]
fn process_user_sid(process: windows_sys::Win32::Foundation::HANDLE) -> Option<String> {
    use windows_sys::Win32::Foundation::{CloseHandle, FALSE};
    use windows_sys::Win32::Security::TOKEN_QUERY;
    use windows_sys::Win32::System::Threading::OpenProcessToken;

    // SAFETY: token handle checked and closed once.
    unsafe {
        let mut token = std::ptr::null_mut();
        if OpenProcessToken(process, TOKEN_QUERY, &mut token) == FALSE {
            return None;
        }
        let sid = token_user_sid(token);
        CloseHandle(token);
        sid
    }
}

/// SID string of the user a token belongs to. The caller owns
/// the token handle and closes it.
#[cfg(windows)]
fn token_user_sid(token: windows_sys::Win32::Foundation::HANDLE) -> Option<String> {
    use windows_sys::Win32::Foundation::FALSE;
    use windows_sys::Win32::Security::{GetTokenInformation, TokenUser, TOKEN_USER};

    // SAFETY: the token information buffer is sized by the first
    // call; the SID string is freed with LocalFree after copying
    // (inside sid_to_string).
    unsafe {
        let mut needed: u32 = 0;
        GetTokenInformation(token, TokenUser, std::ptr::null_mut(), 0, &mut needed);
        if needed == 0 {
            return None;
        }
        let mut buffer = vec![0u8; needed as usize];
        let ok = GetTokenInformation(
            token,
            TokenUser,
            buffer.as_mut_ptr() as *mut core::ffi::c_void,
            needed,
            &mut needed,
        );
        if ok == FALSE {
            return None;
        }
        let token_user = &*(buffer.as_ptr() as *const TOKEN_USER);
        sid_to_string(token_user.User.Sid)
    }
}

/// Impersonate the client on this pipe instance, read the user
/// SID from the impersonation token, and always revert. The
/// pipe ACL has already limited who could connect (current user
/// plus the one sandbox account); this identifies which of them
/// it is, so GUI/MCP roles stay current-user only and the
/// sandbox account is rejected by SID mismatch.
#[cfg(windows)]
fn impersonated_client_sid(handle: windows_sys::Win32::Foundation::HANDLE) -> Option<String> {
    use windows_sys::Win32::Foundation::{CloseHandle, FALSE, TRUE};
    use windows_sys::Win32::Security::{RevertToSelf, TOKEN_QUERY};
    use windows_sys::Win32::System::Pipes::ImpersonateNamedPipeClient;
    use windows_sys::Win32::System::Threading::{GetCurrentThread, OpenThreadToken};

    // SAFETY: impersonation is reverted on every path after a
    // successful ImpersonateNamedPipeClient; the thread token
    // handle is checked and closed exactly once.
    unsafe {
        if ImpersonateNamedPipeClient(handle) == FALSE {
            return None;
        }
        let mut token = std::ptr::null_mut();
        let opened = OpenThreadToken(GetCurrentThread(), TOKEN_QUERY, TRUE, &mut token);
        let sid = if opened == FALSE || token.is_null() {
            None
        } else {
            let sid = token_user_sid(token);
            CloseHandle(token);
            sid
        };
        RevertToSelf();
        sid
    }
}

#[cfg(windows)]
fn sid_to_string(sid: windows_sys::Win32::Security::PSID) -> Option<String> {
    use windows_sys::Win32::Foundation::{LocalFree, FALSE};
    use windows_sys::Win32::Security::Authorization::ConvertSidToStringSidW;
    // SAFETY: sid comes from a live token/account lookup; the
    // returned string is copied then freed with LocalFree.
    unsafe {
        let mut text_ptr: *mut u16 = std::ptr::null_mut();
        if ConvertSidToStringSidW(sid, &mut text_ptr) == FALSE || text_ptr.is_null() {
            return None;
        }
        let mut length = 0;
        while *text_ptr.add(length) != 0 {
            length += 1;
        }
        let text = String::from_utf16_lossy(std::slice::from_raw_parts(text_ptr, length));
        LocalFree(text_ptr as _);
        Some(text)
    }
}

#[cfg(windows)]
fn lookup_account_sid(account: &str) -> Option<String> {
    use windows_sys::Win32::Foundation::FALSE;
    use windows_sys::Win32::Security::{LookupAccountNameW, SID_NAME_USE};

    // SAFETY: buffers are sized by the first call and only read
    // after a successful second call.
    unsafe {
        let account_wide = wide(account);
        let mut sid_len: u32 = 0;
        let mut domain_len: u32 = 0;
        let mut use_kind: SID_NAME_USE = 0;
        LookupAccountNameW(
            std::ptr::null(),
            account_wide.as_ptr(),
            std::ptr::null_mut(),
            &mut sid_len,
            std::ptr::null_mut(),
            &mut domain_len,
            &mut use_kind,
        );
        if sid_len == 0 {
            return None;
        }
        let mut sid = vec![0u8; sid_len as usize];
        let mut domain = vec![0u16; domain_len.max(1) as usize];
        let ok = LookupAccountNameW(
            std::ptr::null(),
            account_wide.as_ptr(),
            sid.as_mut_ptr() as *mut core::ffi::c_void,
            &mut sid_len,
            domain.as_mut_ptr(),
            &mut domain_len,
            &mut use_kind,
        );
        if ok == FALSE {
            return None;
        }
        sid_to_string(sid.as_mut_ptr() as *mut core::ffi::c_void)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sandbox_candidates_are_ordered_and_deduplicated() {
        assert_eq!(
            sandbox_account_candidates(None),
            vec!["CodexSandboxOffline", "CodexSandboxOnline"]
        );
        assert_eq!(
            sandbox_account_candidates(Some("CustomSandbox")),
            vec!["CustomSandbox", "CodexSandboxOffline", "CodexSandboxOnline"]
        );
        assert_eq!(
            sandbox_account_candidates(Some("CodexSandboxOnline")),
            vec!["CodexSandboxOnline", "CodexSandboxOffline"]
        );
        assert_eq!(
            sandbox_account_candidates(Some("  ")),
            vec!["CodexSandboxOffline", "CodexSandboxOnline"]
        );
    }

    #[test]
    fn sddl_is_minimum_acl() {
        assert_eq!(
            pipe_sddl("S-1-5-21-1", Some("S-1-5-21-2")),
            "D:P(A;;GA;;;S-1-5-21-1)(A;;GRGW;;;S-1-5-21-2)"
        );
        assert_eq!(pipe_sddl("S-1-5-21-1", None), "D:P(A;;GA;;;S-1-5-21-1)");
        assert!(!pipe_sddl("S-1-5-21-1", Some("S-1-5-21-2")).contains("WD"));
    }

    #[test]
    fn same_user_requires_identical_readable_sids() {
        // The sandbox account connects through the ACL as Proxy,
        // but its SID differs, so GUI/MCP roles reject it.
        assert!(same_user(Some("S-1-5-21-1"), Some("S-1-5-21-1")));
        assert!(!same_user(Some("S-1-5-21-1"), Some("S-1-5-21-2")));
        assert!(!same_user(Some("S-1-5-21-1"), None));
        assert!(!same_user(None, Some("S-1-5-21-1")));
        assert!(!same_user(None, None));
    }

    #[test]
    fn connect_retries_only_transient_pipe_errors() {
        assert!(connect_retryable(Some(231)));
        assert!(connect_retryable(Some(2)));
        assert!(connect_retryable(Some(233)));
        // 5 = ERROR_ACCESS_DENIED from the ACL: never retried.
        assert!(!connect_retryable(Some(5)));
        assert!(!connect_retryable(None));
    }
}

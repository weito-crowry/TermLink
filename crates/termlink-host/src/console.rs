//! Parent-console attachment for the CLI roles.
//!
//! The single executable is built with the Windows (GUI)
//! subsystem so double-clicking it in Explorer opens only the
//! GUI, with no console window alongside (real-device report
//! 2026-12-21). The trade-off is that a GUI-subsystem process
//! starts without standard handles when launched from a
//! terminal, so the CLI roles (`core` / `proxy` / `hook` /
//! `--help` / `--version`) attach to the parent console first
//! and reopen any missing standard handle on `CONIN$` /
//! `CONOUT$`.
//!
//! Handles that are already valid are left untouched: when
//! Codex runs the hook/proxy with pipes, or Core is started
//! with null stdio and `CREATE_NO_WINDOW`, every handle is
//! already a pipe or the null device, nothing attaches, and
//! no console appears. Only a terminal launch (invalid
//! handles, parent has a console) attaches.

/// Attach to the parent console and reopen missing standard
/// handles, for CLI roles of the GUI-subsystem executable.
/// Must run before anything reads stdin or writes stdout /
/// stderr, because Rust caches the standard handles on first
/// use. No-op off Windows and when stdio is already set up.
pub fn attach_parent_console_for_cli() {
    #[cfg(windows)]
    attach_parent_console_windows();
}

#[cfg(windows)]
fn attach_parent_console_windows() {
    use windows_sys::Win32::Foundation::{HANDLE, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
    };
    use windows_sys::Win32::System::Console::{
        AttachConsole, GetStdHandle, SetStdHandle, ATTACH_PARENT_PROCESS, STD_ERROR_HANDLE,
        STD_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
    };

    // GENERIC_READ / GENERIC_WRITE (Win32 access rights).
    const GENERIC_READ: u32 = 0x8000_0000;
    const GENERIC_WRITE: u32 = 0x4000_0000;

    fn is_valid(handle: HANDLE) -> bool {
        !handle.is_null() && handle != INVALID_HANDLE_VALUE
    }

    // SAFETY: plain Win32 console calls with checked results.
    // Handles opened here become the process standard handles
    // and intentionally live until process exit, so they are
    // not closed. Nothing here runs concurrently: this is
    // called once at startup before any stdio use.
    unsafe {
        let streams: [(STD_HANDLE, &[u16], u32); 3] = [
            (
                STD_INPUT_HANDLE,
                &[
                    'C' as u16, 'O' as u16, 'N' as u16, 'I' as u16, 'N' as u16, '$' as u16, 0,
                ],
                GENERIC_READ | GENERIC_WRITE,
            ),
            (
                STD_OUTPUT_HANDLE,
                &[
                    'C' as u16, 'O' as u16, 'N' as u16, 'O' as u16, 'U' as u16, 'T' as u16,
                    '$' as u16, 0,
                ],
                GENERIC_READ | GENERIC_WRITE,
            ),
            (
                STD_ERROR_HANDLE,
                &[
                    'C' as u16, 'O' as u16, 'N' as u16, 'O' as u16, 'U' as u16, 'T' as u16,
                    '$' as u16, 0,
                ],
                GENERIC_READ | GENERIC_WRITE,
            ),
        ];
        if streams
            .iter()
            .all(|(which, _, _)| is_valid(GetStdHandle(*which)))
        {
            // Pipes, files, null device, or an inherited
            // console: stdio already works, do not attach.
            return;
        }
        if AttachConsole(ATTACH_PARENT_PROCESS) == 0 {
            // No parent console (e.g. Explorer launch of a CLI
            // role): leave stdio as-is rather than allocating
            // a new console window.
            return;
        }
        for (which, name, access) in streams {
            if is_valid(GetStdHandle(which)) {
                continue;
            }
            let handle = CreateFileW(
                name.as_ptr(),
                access,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                std::ptr::null(),
                OPEN_EXISTING,
                0,
                std::ptr::null_mut(),
            );
            if is_valid(handle) {
                let _ = SetStdHandle(which, handle);
            }
        }
    }
}

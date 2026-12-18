//! Windows Job Object containment for the proxied child process.
//!
//! When the proxy itself is terminated (Codex cancellation kills
//! the outer shell, which may kill the proxy), the inner shell and
//! its descendants must not be left running. Assigning the child
//! to a job object with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` makes
//! the OS terminate the whole tree when the last job handle closes,
//! which happens when the proxy process exits for any reason.
//!
//! This is the one place in the workspace that needs `unsafe` FFI;
//! it is contained in this module and the crate-level lint override
//! is documented in `Cargo.toml`.

/// Owns the job handle for the lifetime of one proxied execution.
/// Dropping it (normal exit) does not kill a finished child; if the
/// child is somehow still running at drop time, the OS terminates
/// the tree, which is the desired containment.
pub struct JobGuard {
    #[cfg(windows)]
    handle: windows_sys::Win32::Foundation::HANDLE,
}

// SAFETY: the job handle is only used for TerminateJobObject
// (thread-safe) and closed exactly once on drop; sharing the
// guard through Arc between the runner and control threads does
// not race on Rust-side state.
#[cfg(windows)]
unsafe impl Send for JobGuard {}
#[cfg(windows)]
unsafe impl Sync for JobGuard {}

impl JobGuard {
    /// Create a kill-on-close job and assign `pid` to it.
    /// Returns `None` when containment is unavailable; execution
    /// continues without it rather than failing the command.
    /// Terminate the whole contained tree with `exit_code`
    /// (GUI interrupt path, experiment X2: the proxy normalises
    /// the interrupted exit to 130 and records the cause).
    pub fn terminate(&self, exit_code: u32) -> bool {
        #[cfg(windows)]
        {
            // SAFETY: handle is live for the guard's lifetime.
            unsafe {
                windows_sys::Win32::System::JobObjects::TerminateJobObject(self.handle, exit_code)
                    != windows_sys::Win32::Foundation::FALSE
            }
        }
        #[cfg(not(windows))]
        {
            let _ = exit_code;
            false
        }
    }

    pub fn contain(pid: u32) -> Option<JobGuard> {
        #[cfg(windows)]
        {
            contain_windows(pid)
        }
        #[cfg(not(windows))]
        {
            let _ = pid;
            Some(JobGuard {})
        }
    }
}

#[cfg(windows)]
fn contain_windows(pid: u32) -> Option<JobGuard> {
    use windows_sys::Win32::Foundation::{CloseHandle, FALSE};
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
        SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    };
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_SET_QUOTA, PROCESS_TERMINATE,
    };

    // SAFETY: all handles are checked for null before use and closed
    // exactly once. The limit struct is zero-initialised and only
    // the documented fields are set.
    unsafe {
        let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
        if job.is_null() {
            return None;
        }
        let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        let set_ok = SetInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            &limits as *const _ as *const core::ffi::c_void,
            std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        );
        if set_ok == FALSE {
            CloseHandle(job);
            return None;
        }
        let process = OpenProcess(PROCESS_SET_QUOTA | PROCESS_TERMINATE, FALSE, pid);
        if process.is_null() {
            CloseHandle(job);
            return None;
        }
        let assigned = AssignProcessToJobObject(job, process);
        CloseHandle(process);
        if assigned == FALSE {
            CloseHandle(job);
            return None;
        }
        Some(JobGuard { handle: job })
    }
}

#[cfg(windows)]
impl Drop for JobGuard {
    fn drop(&mut self) {
        // SAFETY: handle was created by CreateJobObjectW and is
        // closed exactly once here.
        unsafe {
            windows_sys::Win32::Foundation::CloseHandle(self.handle);
        }
    }
}

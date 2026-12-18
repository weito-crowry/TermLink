//! Windows Job Object containment for Core-owned session children.
//!
//! Human sessions are owned by Core; if Core dies, its shells
//! must not be left as orphans (experiment X3: without a job the
//! child survived). Assigning the child to a job object with
//! `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` makes the OS terminate
//! the whole tree when the last job handle closes.
//!
//! This is the one place in the workspace that needs `unsafe` FFI;
//! it is contained in this module and the crate-level lint override
//! is documented in `Cargo.toml`.

/// Owns the job handle for the lifetime of one session.
/// Dropping it (normal exit) does not kill a finished child; if the
/// child is somehow still running at drop time, the OS terminates
/// the tree, which is the desired containment.
pub struct JobGuard {
    #[cfg(windows)]
    handle: windows_sys::Win32::Foundation::HANDLE,
}

impl JobGuard {
    /// Create a kill-on-close job and assign `pid` to it.
    /// Returns `None` when containment is unavailable; execution
    /// continues without it rather than failing the command.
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

// SAFETY: the job handle is owned exclusively by the guard and
// closed exactly once on drop; job objects are thread-safe kernel
// objects and the guard is only moved, never shared concurrently
// (Core keeps it inside a Mutex).
#[cfg(windows)]
unsafe impl Send for JobGuard {}

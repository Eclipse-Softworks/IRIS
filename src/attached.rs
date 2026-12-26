//! Runs a program that ends when this process is ended.
//!
//! An editor stops `iris run` by ending `iris`. The program that it had
//! started went on: a window stayed open, a camera stayed in use.

use std::process::{Command, ExitStatus};

/// Runs `command` to its end. If this process is ended first, so is the
/// program (on Windows and Linux), but nothing that the program started.
pub fn status(command: &mut Command) -> std::io::Result<ExitStatus> {
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::process::CommandExt;
        // SAFETY: `prctl` is async-signal-safe and touches no memory.
        unsafe {
            command.pre_exec(|| {
                libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
                Ok(())
            });
        }
    }
    let mut child = command.spawn()?;
    #[cfg(windows)]
    let job = windows::Job::holding(&child);
    let status = child.wait();
    #[cfg(windows)]
    drop(job);
    status
}

#[cfg(windows)]
mod windows {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use std::ptr::null;

    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
        SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK,
    };

    /// Ends its process when the last handle to it closes, which Windows does
    /// for a process that is ended.
    pub(super) struct Job(#[allow(dead_code)] OwnedHandle);

    impl Job {
        /// `None` when Windows refuses; the program then runs all the same.
        pub(super) fn holding(child: &std::process::Child) -> Option<Job> {
            // SAFETY: an anonymous job; the handle is checked and then owned.
            let job = unsafe {
                let handle = CreateJobObjectW(null(), null());
                if handle.is_null() {
                    return None;
                }
                Job(OwnedHandle::from_raw_handle(handle))
            };
            let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            limits.BasicLimitInformation.LimitFlags =
                JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK;
            // SAFETY: both handles are open, and `limits` is the structure
            // that this information class takes.
            let held = unsafe {
                SetInformationJobObject(
                    job.0.as_raw_handle(),
                    JobObjectExtendedLimitInformation,
                    (&raw const limits).cast(),
                    std::mem::size_of_val(&limits) as u32,
                ) != 0
                    && AssignProcessToJobObject(job.0.as_raw_handle(), child.as_raw_handle()) != 0
            };
            held.then_some(job)
        }
    }
}

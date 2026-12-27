//! Platform bits the supervisor process owns for itself, as opposed to the
//! per-service mechanics in the process runtime: the job object that outlives
//! a crash, and spawning our own binary as a detached supervisor.

use anyhow::Context;

#[cfg(unix)]
pub fn spawn_detached(cmd: &mut std::process::Command) -> anyhow::Result<std::process::Child> {
    cmd.spawn().context("spawn detached supervisor")
}

#[cfg(windows)]
pub fn spawn_detached(cmd: &mut std::process::Command) -> anyhow::Result<std::process::Child> {
    use std::os::windows::process::CommandExt;
    // DETACHED_PROCESS: no console attachment.
    // CREATE_NEW_PROCESS_GROUP: own group so it doesn't share our Ctrl+C.
    // CREATE_BREAKAWAY_FROM_JOB: escape any job we (or our parent) sit in that
    // has KILL_ON_JOB_CLOSE, so the supervisor outlives this CLI.
    const DETACHED_PROCESS: u32 = 0x00000008;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x00000200;
    const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x01000000;
    const ERROR_ACCESS_DENIED: i32 = 5;

    withhold_std_handles();
    cmd.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP | CREATE_BREAKAWAY_FROM_JOB);
    match cmd.spawn() {
        Ok(c) => Ok(c),
        Err(e) if e.raw_os_error() == Some(ERROR_ACCESS_DENIED) => {
            // The outer job (a shell wrapper, a terminal multiplexer, or this
            // session's harness) does not allow CREATE_BREAKAWAY_FROM_JOB.
            // Retry without it: the supervisor will be assigned to that job
            // and may die when it closes if KILL_ON_JOB_CLOSE is set.
            eprintln!(
                "arig: outer job denied breakaway; supervisor will inherit it (closing this shell may kill it)"
            );
            cmd.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
            cmd.spawn()
                .context("spawn detached supervisor (no breakaway)")
        }
        Err(e) => Err(anyhow::Error::new(e).context("spawn detached supervisor")),
    }
}

/// Stop this process's own stdin, stdout and stderr from being inherited.
///
/// A child is given the handles it is told to use, and every other
/// inheritable handle its parent holds as well. Ours are inheritable, having
/// been inherited, so a detached supervisor would hold the pipes of whoever
/// ran `arig up -d` for as long as it lives, and a caller reading our output
/// to the end, a script or a CI step, would wait on the supervisor instead of
/// on us. This process is about to exit and spawns nothing else.
#[cfg(windows)]
fn withhold_std_handles() {
    use windows_sys::Win32::Foundation::{
        HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE, SetHandleInformation,
    };
    use windows_sys::Win32::System::Console::{
        GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
    };

    for which in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
        unsafe {
            let handle = GetStdHandle(which);
            if !handle.is_null() && handle != INVALID_HANDLE_VALUE {
                // A failure leaves the handle as it was, which is no worse
                // than not having tried.
                SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0);
            }
        }
    }
}

#[cfg(windows)]
pub mod win {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
        SetInformationJobObject,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;

    /// Put this process in a job that kills everything in it once its last
    /// handle closes, so children do not outlive a supervisor that crashed.
    ///
    /// The handle is never closed here. The supervisor is in the job too, so
    /// closing it kills the supervisor along with its children, before an
    /// error can be reported or the exit code set. Left open, the system
    /// closes it when the process ends, however it ends, and by then the exit
    /// code is already decided.
    pub fn kill_children_on_exit() -> anyhow::Result<()> {
        unsafe {
            let handle = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if handle.is_null() {
                anyhow::bail!("CreateJobObjectW failed");
            }

            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let ok = SetInformationJobObject(
                handle,
                JobObjectExtendedLimitInformation,
                &info as *const _ as *const _,
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            );
            if ok == 0 {
                CloseHandle(handle);
                anyhow::bail!("SetInformationJobObject failed");
            }

            // Assign ourselves so children inherit the job
            AssignProcessToJobObject(handle, GetCurrentProcess());
        }
        Ok(())
    }
}

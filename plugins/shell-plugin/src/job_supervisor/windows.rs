//! Windows job processes: a detached supervisor, a named Job Object holding the command and
//! everything it starts, and `TerminateJobObject` to stop it.
//!
//! The Job Object does not kill its processes when its last handle closes, so the job does not
//! depend on any process but its own. It is named after the job, so a later daemon can open it
//! to terminate the job while the supervisor (which holds it open) runs.

use super::{ProcessIdentity, ProcessRecord, Stop};
use std::os::windows::io::AsRawHandle as _;
use std::os::windows::process::CommandExt as _;
use std::process::{Child, Command, ExitStatus};
use windows_sys::Win32::Foundation::{
    CloseHandle, FILETIME, HANDLE, INVALID_HANDLE_VALUE, STILL_ACTIVE, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, OpenJobObjectW, TerminateJobObject,
};
use windows_sys::Win32::System::SystemServices::JOB_OBJECT_TERMINATE;
use windows_sys::Win32::System::Threading::{
    CREATE_BREAKAWAY_FROM_JOB, CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW, CREATE_SUSPENDED,
    DETACHED_PROCESS, GetExitCodeProcess, GetProcessTimes, INFINITE, OpenProcess, OpenThread,
    PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, ResumeThread, THREAD_SUSPEND_RESUME,
    WaitForSingleObject,
};

/// Exit code of processes ended by terminating their Job Object.
const TERMINATED_EXIT_CODE: u32 = 1;

/// An owned handle, closed on drop.
struct Owned(HANDLE);

impl Drop for Owned {
    fn drop(&mut self) {
        // SAFETY: the handle is owned and closed once.
        unsafe {
            CloseHandle(self.0);
        }
    }
}

fn owned(handle: HANDLE) -> Option<Owned> {
    (!handle.is_null() && handle != INVALID_HANDLE_VALUE).then_some(Owned(handle))
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

fn job_object_name(job_id: &str) -> String {
    format!("Local\\bcode-shell-job-{job_id}")
}

fn terminate(job: HANDLE) {
    // SAFETY: `job` is a valid Job Object handle with terminate access.
    unsafe {
        TerminateJobObject(job, TERMINATED_EXIT_CODE);
    }
}

/// The command's Job Object.
pub struct Group {
    job: Owned,
    name: String,
}

impl Group {
    /// Stop the group. Windows has no gentle stop for console-less processes, so both stops
    /// terminate the Job Object.
    pub fn stop(&self, _stop: Stop) {
        terminate(self.job.0);
    }

    /// End what the exited command left in its Job Object.
    pub fn hang_up(&self) {
        terminate(self.job.0);
    }

    /// The Job Object's name.
    pub fn job_object_name(&self) -> Option<String> {
        Some(self.name.clone())
    }
}

/// Resume the only thread of the suspended process `pid`.
fn resume_process(pid: u32) -> std::io::Result<()> {
    // SAFETY: plain snapshot call; the returned handle is owned below.
    let snapshot = owned(unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) })
        .ok_or_else(std::io::Error::last_os_error)?;
    let mut entry = THREADENTRY32 {
        dwSize: u32::try_from(std::mem::size_of::<THREADENTRY32>()).unwrap_or(0),
        cntUsage: 0,
        th32ThreadID: 0,
        th32OwnerProcessID: 0,
        tpBasePri: 0,
        tpDeltaPri: 0,
        dwFlags: 0,
    };
    // SAFETY: `entry` is a writable THREADENTRY32 with `dwSize` set.
    let mut more = unsafe { Thread32First(snapshot.0, &raw mut entry) } != 0;
    let mut resumed = false;
    while more {
        if entry.th32OwnerProcessID == pid {
            // SAFETY: plain call; the returned handle is owned below.
            if let Some(thread) =
                owned(unsafe { OpenThread(THREAD_SUSPEND_RESUME, 0, entry.th32ThreadID) })
            {
                // SAFETY: `thread` has suspend/resume access.
                resumed |= unsafe { ResumeThread(thread.0) } != u32::MAX;
            }
        }
        // SAFETY: as above.
        more = unsafe { Thread32Next(snapshot.0, &raw mut entry) } != 0;
    }
    if resumed {
        Ok(())
    } else {
        Err(std::io::Error::other(
            "the command's thread could not be resumed",
        ))
    }
}

/// Start `command` suspended, place it in a new named Job Object, then let it run, so nothing
/// it starts escapes the Job Object.
pub fn spawn_in_group(mut command: Command, job_id: &str) -> std::io::Result<(Child, Group)> {
    let name = job_object_name(job_id);
    let wide_name = wide(&name);
    // SAFETY: default security and a NUL-terminated name; the handle is owned below.
    let job = owned(unsafe { CreateJobObjectW(std::ptr::null(), wide_name.as_ptr()) })
        .ok_or_else(std::io::Error::last_os_error)?;
    command.creation_flags(CREATE_SUSPENDED | CREATE_NO_WINDOW);
    let mut child = command.spawn()?;
    drop(command);
    // SAFETY: both handles are valid; the child's handle is owned by `child`.
    let assigned = unsafe { AssignProcessToJobObject(job.0, child.as_raw_handle() as HANDLE) } != 0;
    let started = if assigned {
        resume_process(child.id())
    } else {
        Err(std::io::Error::last_os_error())
    };
    if let Err(error) = started {
        let _ = child.kill();
        let _ = child.wait();
        return Err(error);
    }
    Ok((child, Group { job, name }))
}

/// Start a supervisor detached from the caller's console and process group, and outside the
/// caller's Job Object when that Job Object allows it.
pub fn spawn_detached(command: &mut Command) -> std::io::Result<Child> {
    let flags = DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP;
    command.creation_flags(flags | CREATE_BREAKAWAY_FROM_JOB);
    match command.spawn() {
        Ok(child) => Ok(child),
        Err(_) => {
            command.creation_flags(flags);
            command.spawn()
        }
    }
}

/// Windows reports no signals.
pub const fn exit_signal(_status: ExitStatus) -> Option<i32> {
    None
}

/// Terminate the recorded job's Job Object, which exists while its supervisor runs.
pub fn stop_recorded(process: &ProcessRecord, _stop: Stop) -> bool {
    let Some(name) = process.job_object.as_deref() else {
        return false;
    };
    let wide_name = wide(name);
    // SAFETY: NUL-terminated name; the handle is owned below.
    let Some(job) = owned(unsafe { OpenJobObjectW(JOB_OBJECT_TERMINATE, 0, wide_name.as_ptr()) })
    else {
        return false;
    };
    terminate(job.0);
    true
}

fn open_process(pid: u32) -> Option<Owned> {
    // SAFETY: plain call; the returned handle is owned.
    owned(unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) })
}

fn creation_time(process: &Owned) -> Option<u64> {
    let zero = FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };
    let (mut created, mut exited, mut kernel, mut user) = (zero, zero, zero, zero);
    // SAFETY: valid process handle and writable FILETIMEs.
    let read = unsafe {
        GetProcessTimes(
            process.0,
            &raw mut created,
            &raw mut exited,
            &raw mut kernel,
            &raw mut user,
        )
    } != 0;
    read.then(|| (u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime))
}

/// Creation time of `pid` in 100 ns intervals since 1601, while it runs.
pub fn start_time(pid: u32) -> Option<u64> {
    creation_time(&open_process(pid)?)
}

/// Whether the identified process still runs.
pub fn alive(identity: &ProcessIdentity) -> bool {
    let Some(process) = open_process(identity.pid) else {
        return false;
    };
    let mut code = 0_u32;
    // SAFETY: valid process handle and a writable exit code.
    let running = unsafe { GetExitCodeProcess(process.0, &raw mut code) } != 0
        && code == STILL_ACTIVE.cast_unsigned();
    running
        && identity
            .started
            .is_none_or(|started| creation_time(&process) == Some(started))
}

/// Wait until the process that was alive just now ends, or for `limit`. Whether it ended; `None` when the
/// system does not tell.
pub fn wait_gone(identity: &ProcessIdentity, limit: Option<std::time::Duration>) -> Option<bool> {
    let access = PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE;
    // SAFETY: plain call; the returned handle is owned.
    let process = owned(unsafe { OpenProcess(access, 0, identity.pid) })?;
    // Its number may have been given to another one before.
    if identity
        .started
        .is_some_and(|started| creation_time(&process) != Some(started))
    {
        return Some(true);
    }
    let limit = limit.map_or(INFINITE, |limit| {
        u32::try_from(limit.as_millis() + 1).unwrap_or(INFINITE - 1)
    });
    // SAFETY: a valid handle that may be waited for.
    match unsafe { WaitForSingleObject(process.0, limit) } {
        WAIT_OBJECT_0 => Some(true),
        WAIT_TIMEOUT => Some(false),
        _ => None,
    }
}

/// A Job Object holds everything the command started; nothing is listed apart from it.
pub struct Processes;

#[allow(clippy::unused_self)]
impl Processes {
    pub const fn read() -> Self {
        Self
    }

    pub const fn children(&self, _pid: u32) -> Vec<u32> {
        Vec::new()
    }

    pub const fn session_members(&self, _leader: u32) -> Vec<u32> {
        Vec::new()
    }
}

/// See [`Processes`].
pub const fn in_group(_pid: u32, _leader: u32) -> bool {
    true
}

/// See [`Processes`].
pub const fn stop_process(_pid: u32, _stop: Stop) {}

/// See [`Processes`].
pub const fn in_session(_pid: u32, _leader: u32) -> bool {
    false
}

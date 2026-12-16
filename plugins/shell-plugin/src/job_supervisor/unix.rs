//! Unix job processes: a new session for the supervisor, a process group for the command, and
//! signals to stop it.

use super::{ProcessIdentity, ProcessRecord, Stop};
use std::os::unix::process::{CommandExt as _, ExitStatusExt as _};
use std::process::{Child, Command, ExitStatus};

/// The command's process group, led by the command.
pub struct Group {
    pgid: i32,
}

impl Group {
    fn signal(&self, signal: i32) {
        // SAFETY: `kill` takes plain integers and only signals the job's process group.
        unsafe {
            libc::kill(-self.pgid, signal);
        }
    }

    /// Stop the group.
    pub fn stop(&self, stop: Stop) {
        self.signal(signal_of(stop));
    }

    /// Hang up on what the exited command left in its group.
    pub fn hang_up(&self) {
        self.signal(libc::SIGHUP);
    }

    /// Unix groups have no name.
    #[allow(clippy::unused_self)]
    pub const fn job_object_name(&self) -> Option<String> {
        None
    }
}

const fn signal_of(stop: Stop) -> i32 {
    match stop {
        Stop::Terminate => libc::SIGTERM,
        Stop::Kill => libc::SIGKILL,
    }
}

/// Start `command` as the leader of a new process group.
pub fn spawn_in_group(mut command: Command, _job_id: &str) -> std::io::Result<(Child, Group)> {
    // Its own process group, so stopping the job reaches everything the command started.
    command.process_group(0);
    let child = command.spawn()?;
    drop(command);
    let pgid = i32::try_from(child.id()).map_err(std::io::Error::other)?;
    Ok((child, Group { pgid }))
}

/// Start a supervisor in a new session, detached from the caller's terminal and process group.
pub fn spawn_detached(command: &mut Command) -> std::io::Result<Child> {
    // SAFETY: the closure runs between fork and exec and calls only `setsid`, which is
    // async-signal-safe.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    command.spawn()
}

/// The signal that ended the command.
pub fn exit_signal(status: ExitStatus) -> Option<i32> {
    status.signal()
}

/// Stop the recorded group while its leader is still the recorded command.
pub fn stop_recorded(process: &ProcessRecord, stop: Stop) -> bool {
    if !process.command.alive() {
        return false;
    }
    let Ok(pgid) = i32::try_from(process.command.pid) else {
        return false;
    };
    Group { pgid }.stop(stop);
    true
}

/// Whether the identified process still runs (zombies count as ended).
pub fn alive(identity: &ProcessIdentity) -> bool {
    let Ok(pid) = i32::try_from(identity.pid) else {
        return false;
    };
    // SAFETY: signal 0 only checks that the process exists.
    let exists = unsafe { libc::kill(pid, 0) } == 0
        || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM);
    if !exists {
        return false;
    }
    match (identity.started, start_time(identity.pid)) {
        (Some(recorded), Some(current)) => recorded == current,
        // A process whose start time cannot be read now is gone or a zombie.
        (Some(_), None) => false,
        (None, _) => true,
    }
}

/// Start time of `pid` in microseconds since the epoch, or `None` when it is gone or a zombie.
#[cfg(target_os = "macos")]
pub fn start_time(pid: u32) -> Option<u64> {
    let pid = i32::try_from(pid).ok()?;
    let mut info = std::mem::MaybeUninit::<libc::proc_bsdinfo>::zeroed();
    let size = i32::try_from(std::mem::size_of::<libc::proc_bsdinfo>()).ok()?;
    // SAFETY: `info` is a writable buffer of exactly `size` bytes for PROC_PIDTBSDINFO.
    let written = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTBSDINFO,
            0,
            info.as_mut_ptr().cast(),
            size,
        )
    };
    if written != size {
        return None;
    }
    // SAFETY: the kernel filled the whole structure.
    let info = unsafe { info.assume_init() };
    if info.pbi_status == libc::SZOMB {
        return None;
    }
    Some(info.pbi_start_tvsec * 1_000_000 + info.pbi_start_tvusec)
}

/// Start time of `pid` in clock ticks since boot, or `None` when it is gone or a zombie.
#[cfg(any(target_os = "linux", target_os = "android"))]
pub fn start_time(pid: u32) -> Option<u64> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // The command name may contain spaces and parentheses; fields resume after the last `)`.
    let fields = stat.get(stat.rfind(')')? + 2..)?;
    let mut fields = fields.split_whitespace();
    if fields.next()? == "Z" {
        return None;
    }
    // `starttime` is field 22; the state was field 3.
    fields.nth(18)?.parse().ok()
}

/// Other Unix platforms report no start time; liveness then rests on the process id alone.
#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "android")))]
pub const fn start_time(_pid: u32) -> Option<u64> {
    None
}

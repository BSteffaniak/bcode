//! Unix job processes: a new session for the supervisor, a process group for the command, and
//! signals to stop it.

use super::{ProcessIdentity, ProcessRecord, Stop};
#[cfg(any(target_os = "linux", target_os = "android"))]
use std::collections::BTreeMap;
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

/// Construct a [`Group`] handle for an already-spawned process group leader.
pub fn group_of(leader_pid: u32) -> std::io::Result<Group> {
    let pgid = i32::try_from(leader_pid).map_err(std::io::Error::other)?;
    Ok(Group { pgid })
}

/// Start `command` as the leader of a new process group.
pub fn spawn_in_group(mut command: Command, _job_id: &str) -> std::io::Result<(Child, Group)> {
    // Its own process group, so stopping the job reaches everything the command started.
    command.process_group(0);
    let child = command.spawn()?;
    drop(command);
    let group = group_of(child.id())?;
    Ok((child, group))
}

/// Configure `command` to start in a new session (`setsid`), detached from the caller's
/// terminal and process group. Call at most once per [`Command`].
pub fn configure_detached(command: &mut Command) {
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
}

/// Start a supervisor in a new session, detached from the caller's terminal and process group.
pub fn spawn_detached(command: &mut Command) -> std::io::Result<Child> {
    configure_detached(command);
    command.spawn()
}

/// The signal that ended the command.
pub fn exit_signal(status: ExitStatus) -> Option<i32> {
    status.signal()
}

/// Non-blocking, non-reaping check of whether child `pid` has exited, returning `Some(true)` for
/// exit status 0, `Some(false)` for non-zero exit or signal, and `None` while still running.
///
/// Leaving the zombie unreaped (`WNOWAIT`) prevents the kernel from recycling `pid`, its process
/// group, or its session until cleanup has finished and the caller explicitly reaps `pid`.
pub fn peek_exited_success(pid: u32) -> std::io::Result<Option<bool>> {
    let id = libc::id_t::from(pid);
    // SAFETY: `siginfo_t` is plain C data; zero-initialization is required by POSIX `waitid`
    // with `WNOHANG` so `si_pid == 0` reliably indicates the child has not exited.
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    // SAFETY: `waitid` with `P_PID | WEXITED | WNOHANG | WNOWAIT` only inspects our child `pid`
    // without reaping it and writes into the valid `info` pointer.
    let result = unsafe {
        libc::waitid(
            libc::P_PID,
            id,
            &raw mut info,
            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
        )
    };
    if result != 0 {
        let error = std::io::Error::last_os_error();
        if error.kind() == std::io::ErrorKind::Interrupted {
            return Ok(None);
        }
        return Err(error);
    }
    // SAFETY: `waitid` succeeded; reading `si_pid` and `si_status` from a `waitid`-populated
    // `siginfo_t` is valid per POSIX.
    let exited_pid = unsafe { info.si_pid() };
    if exited_pid == 0 {
        return Ok(None);
    }
    let success = info.si_code == libc::CLD_EXITED && unsafe { info.si_status() } == 0;
    Ok(Some(success))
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

/// Whether the identified process still runs (zombies count as ended where a start time was
/// recorded).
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

/// Whether `pid` belongs to the process group `leader` leads. A process that is gone does.
pub fn in_group(pid: u32, leader: u32) -> bool {
    let (Ok(pid), Ok(leader)) = (i32::try_from(pid), i32::try_from(leader)) else {
        return true;
    };
    // SAFETY: plain call taking an integer.
    let group = unsafe { libc::getpgid(pid) };
    group == -1 || group == leader
}

/// Signal the single process `pid`.
pub fn stop_process(pid: u32, stop: Stop) {
    if let Ok(pid) = i32::try_from(pid)
        && pid > 1
    {
        // SAFETY: `kill` takes plain integers; a positive id names one process.
        unsafe {
            libc::kill(pid, signal_of(stop));
        }
    }
}

/// Whether `pid` belongs to the session `leader` leads.
pub fn in_session(pid: u32, leader: u32) -> bool {
    let (Ok(pid), Ok(leader)) = (i32::try_from(pid), i32::try_from(leader)) else {
        return false;
    };
    // SAFETY: plain call taking an integer.
    unsafe { libc::getsid(pid) == leader }
}

/// The process ids `list` writes into a buffer of a given size in bytes, answering their number.
#[cfg(target_os = "macos")]
fn listed(list: impl Fn(*mut libc::c_void, libc::c_int) -> libc::c_int) -> Vec<u32> {
    /// More than macOS lets run at once.
    const MAX_LISTED: usize = 1 << 17;
    let mut found = vec![0_i32; 256];
    loop {
        let Ok(bytes) = i32::try_from(std::mem::size_of_val(found.as_slice())) else {
            return Vec::new();
        };
        let count = usize::try_from(list(found.as_mut_ptr().cast(), bytes)).unwrap_or(0);
        if count < found.len() || found.len() >= MAX_LISTED {
            found.truncate(count);
            break;
        }
        // Full: there may be more.
        found.resize(found.len() * 2, 0);
    }
    found
        .into_iter()
        .filter_map(|process| u32::try_from(process).ok())
        .filter(|process| *process != 0)
        .collect()
}

/// The running processes, as the system lists them on request.
#[cfg(target_os = "macos")]
pub struct Processes;

#[cfg(target_os = "macos")]
#[allow(clippy::unused_self)]
impl Processes {
    /// Nothing is read ahead: the system answers for one parent at a time.
    pub const fn read() -> Self {
        Self
    }

    /// The processes whose parent is `pid`.
    pub fn children(&self, pid: u32) -> Vec<u32> {
        let Ok(parent) = i32::try_from(pid) else {
            return Vec::new();
        };
        // SAFETY: `listed` passes a writable buffer of exactly `bytes` bytes.
        listed(|buffer, bytes| unsafe { libc::proc_listchildpids(parent, buffer, bytes) })
    }

    /// The processes of the session `leader` leads.
    pub fn session_members(&self, leader: u32) -> Vec<u32> {
        // SAFETY: `listed` passes a writable buffer of exactly `bytes` bytes.
        let mut members = listed(|buffer, bytes| unsafe { libc::proc_listallpids(buffer, bytes) });
        members.retain(|process| in_session(*process, leader));
        members
    }
}

/// The fields of `/proc/<pid>/stat` after the process name: state, parent, group, session, ….
#[cfg(any(target_os = "linux", target_os = "android"))]
fn stat_fields(pid: u32) -> Option<String> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // The name may contain spaces and parentheses; it ends at the last `)`.
    Some(stat.get(stat.rfind(')')? + 2..)?.to_owned())
}

/// The running processes by parent and by session, from one read of `/proc`.
#[cfg(any(target_os = "linux", target_os = "android"))]
pub struct Processes {
    children: BTreeMap<u32, Vec<u32>>,
    sessions: BTreeMap<u32, Vec<u32>>,
}

#[cfg(any(target_os = "linux", target_os = "android"))]
impl Processes {
    /// Read the processes that run now.
    pub fn read() -> Self {
        #[cfg(test)]
        PROCESS_READS.set(PROCESS_READS.get() + 1);
        let mut processes = Self {
            children: BTreeMap::new(),
            sessions: BTreeMap::new(),
        };
        let listed = std::fs::read_dir("/proc")
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|entry| entry.file_name().to_str()?.parse::<u32>().ok());
        for process in listed {
            let Some(fields) = stat_fields(process) else {
                continue;
            };
            // State, parent, group, session.
            let mut fields = fields.split_whitespace().skip(1);
            let mut next = |skipped| fields.nth(skipped)?.parse::<u32>().ok();
            if let Some(parent) = next(0) {
                processes.children.entry(parent).or_default().push(process);
            }
            if let Some(session) = next(1) {
                processes.sessions.entry(session).or_default().push(process);
            }
        }
        processes
    }

    /// The processes whose parent is `pid`.
    pub fn children(&self, pid: u32) -> Vec<u32> {
        self.children.get(&pid).cloned().unwrap_or_default()
    }

    /// The processes of the session `leader` leads.
    pub fn session_members(&self, leader: u32) -> Vec<u32> {
        self.sessions.get(&leader).cloned().unwrap_or_default()
    }
}

#[cfg(all(test, any(target_os = "linux", target_os = "android")))]
thread_local! {
    /// How often this thread read all processes.
    pub static PROCESS_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Other Unix platforms list no processes; only the process group is stopped there.
#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "android")))]
pub struct Processes;

#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "android")))]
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
    let fields = stat_fields(pid)?;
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

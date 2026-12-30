//! Ending a daemon and observing that it ended.
//!
//! A daemon that is told to stop closes its endpoint before it has finished, so from then on it
//! can neither answer for its identity nor be told apart by classification from a process that is
//! merely unreachable. Identity is therefore verified once, on a handle that was bound to the
//! process beforehand, and everything afterwards goes through that handle, which can never reach
//! another process that later got the same number.

use std::time::{Duration, Instant};

use sysinfo::{Pid, ProcessStatus, ProcessesToUpdate, System};

use crate::{DaemonRecord, DaemonRecordClassification, classify_daemon_record};

const POLL_INTERVAL: Duration = Duration::from_millis(50);
/// How long a daemon that was told to stop may take. An ordinary shutdown takes seconds on a busy
/// system, and killing it then would leave its state behind.
const STOP_WAIT: Duration = Duration::from_secs(20);
/// How long a killed process may take to be torn down by a busy system.
#[cfg(unix)]
const KILL_WAIT: Duration = Duration::from_secs(30);

/// Why a daemon could not be ended, or could not be seen to have ended.
#[derive(Debug, thiserror::Error)]
pub enum DaemonTerminationError {
    /// The registry record names no usable process.
    #[error("verified daemon record has no usable process id")]
    NoProcessId,
    /// The process could not be verified to be the recorded daemon, so it was not signaled.
    #[error("refusing termination because daemon identity is {0:?}")]
    Refused(DaemonRecordClassification),
    /// The process still runs.
    #[error("daemon {instance_id} did not exit within {} seconds", waited.as_secs())]
    StillRunning {
        /// Instance that was waited for.
        instance_id: String,
        /// How long it was waited for.
        waited: Duration,
    },
    /// The process could not be observed or signaled.
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

/// A handle bound to one process, which stays bound to it after it ended.
struct ProcessHandle {
    pid: Pid,
    binding: Binding,
}

enum Binding {
    /// Kernel reference to the process.
    #[cfg(target_os = "linux")]
    Pidfd(std::os::fd::OwnedFd),
    /// Where there is no pidfd, the start time tells a reused number apart.
    StartTime(u64),
}

/// Whether every thread of the process ended, so that only its unreaped entry is left.
pub fn has_ended(process: &sysinfo::Process) -> bool {
    // `Dead` is not asked for: on some systems it stands for a process that waits uninterruptibly.
    if process.status() != ProcessStatus::Zombie {
        return false;
    }
    // Linux shows the state of the main thread, which can end before the others do. The process
    // ended when no other is left.
    #[cfg(target_os = "linux")]
    return match std::fs::read_dir(format!("/proc/{}/task", process.pid())) {
        Ok(threads) => threads.count() <= 1,
        Err(error) => error.kind() == std::io::ErrorKind::NotFound,
    };
    #[cfg(not(target_os = "linux"))]
    true
}

/// Start time of the process with this number, unless it is gone or already ended.
fn running_start_time(pid: Pid) -> Option<u64> {
    let mut system = System::new();
    system.refresh_processes(ProcessesToUpdate::Some(&[pid]), true);
    system
        .process(pid)
        .filter(|process| !has_ended(process))
        .map(sysinfo::Process::start_time)
}

#[cfg(unix)]
fn native_pid(pid: Pid) -> std::io::Result<rustix::process::Pid> {
    i32::try_from(pid.as_u32())
        .ok()
        .filter(|pid| *pid > 0)
        .and_then(rustix::process::Pid::from_raw)
        .ok_or_else(|| std::io::Error::other("daemon PID is out of range"))
}

impl ProcessHandle {
    /// Bind to the process with this number; `None` when there is none.
    // Only the pidfd calls of Linux can fail.
    #[cfg_attr(not(target_os = "linux"), allow(clippy::unnecessary_wraps))]
    fn open(pid: u32) -> std::io::Result<Option<Self>> {
        #[cfg(target_os = "linux")]
        match rustix::process::pidfd_open(
            native_pid(Pid::from_u32(pid))?,
            rustix::process::PidfdFlags::empty(),
        ) {
            Ok(pidfd) => {
                return Ok(Some(Self {
                    pid: Pid::from_u32(pid),
                    binding: Binding::Pidfd(pidfd),
                }));
            }
            // No process has this number; `INVAL` and `NOENT` mean only a thread has it.
            Err(rustix::io::Errno::SRCH | rustix::io::Errno::INVAL | rustix::io::Errno::NOENT) => {
                return Ok(None);
            }
            // Old kernels and some sandboxes have no pidfd.
            Err(rustix::io::Errno::NOSYS | rustix::io::Errno::PERM) => {}
            Err(error) => return Err(error.into()),
        }
        Ok(Self::open_by_start_time(pid))
    }

    fn open_by_start_time(pid: u32) -> Option<Self> {
        let pid = Pid::from_u32(pid);
        running_start_time(pid).map(|start_time| Self {
            pid,
            binding: Binding::StartTime(start_time),
        })
    }

    /// Whether the bound process ended. A process that was not yet reaped has ended.
    // Only the pidfd calls of Linux can fail.
    #[cfg_attr(not(target_os = "linux"), allow(clippy::unnecessary_wraps))]
    fn has_exited(&self) -> std::io::Result<bool> {
        match &self.binding {
            #[cfg(target_os = "linux")]
            Binding::Pidfd(pidfd) => {
                // A pidfd becomes readable once every thread of the process has ended.
                let mut fds = [rustix::event::PollFd::new(
                    pidfd,
                    rustix::event::PollFlags::IN,
                )];
                let now = rustix::event::Timespec::default();
                let ready =
                    rustix::io::retry_on_intr(|| rustix::event::poll(&mut fds, Some(&now)))?;
                Ok(ready > 0)
            }
            Binding::StartTime(start_time) => Ok(running_start_time(self.pid) != Some(*start_time)),
        }
    }

    /// Signal the bound process. One that ended is left alone.
    #[cfg(unix)]
    fn signal(&self, signal: rustix::process::Signal) -> std::io::Result<()> {
        let result = match &self.binding {
            #[cfg(target_os = "linux")]
            Binding::Pidfd(pidfd) => rustix::process::pidfd_send_signal(pidfd, signal),
            Binding::StartTime(_) => {
                if self.has_exited()? {
                    return Ok(());
                }
                rustix::process::kill_process(native_pid(self.pid)?, signal)
            }
        };
        match result {
            Ok(()) | Err(rustix::io::Errno::SRCH) => Ok(()),
            Err(error) => Err(error.into()),
        }
    }

    /// Whether the process ended within `wait`.
    #[cfg(unix)]
    async fn exited_within(&self, wait: Duration) -> std::io::Result<bool> {
        let deadline = Instant::now() + wait;
        loop {
            if self.has_exited()? {
                return Ok(true);
            }
            if Instant::now() >= deadline {
                return Ok(false);
            }
            tokio::time::sleep(POLL_INTERVAL).await;
        }
    }
}

#[cfg(unix)]
const fn proves_identity(classification: DaemonRecordClassification) -> bool {
    matches!(
        classification,
        DaemonRecordClassification::CurrentHealthy
            | DaemonRecordClassification::HistoricalExactResponsive
            | DaemonRecordClassification::HistoricalProcessVerifiedProtocolUnsupported
    )
}

/// Wait for a daemon that was asked to stop.
///
/// It counts as ended once its process ended, reaped or not, or once the number belongs to
/// another process. An unreachable daemon whose process still runs has not ended.
///
/// # Errors
///
/// Returns an error when the process still runs after 20 seconds or cannot be observed.
pub async fn wait_for_daemon_exit(record: &DaemonRecord) -> Result<(), DaemonTerminationError> {
    wait_for_exit_within(record, STOP_WAIT).await
}

async fn wait_for_exit_within(
    record: &DaemonRecord,
    wait: Duration,
) -> Result<(), DaemonTerminationError> {
    let pid = record.pid.ok_or(DaemonTerminationError::NoProcessId)?;
    let process = ProcessHandle::open(pid)?;
    let deadline = Instant::now() + wait;
    loop {
        if let Some(process) = &process
            && process.has_exited()?
        {
            return Ok(());
        }
        // Without a process this still asks whether the endpoint is gone: a daemon that this system
        // shows no process for may be running elsewhere.
        if classify_daemon_record(record).await == DaemonRecordClassification::UnreachableStale {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(DaemonTerminationError::StillRunning {
                instance_id: record.instance_id.clone(),
                waited: wait,
            });
        }
        tokio::time::sleep(POLL_INTERVAL).await;
    }
}

/// End the recorded daemon: ask it to stop, and kill it when it does not.
///
/// Nothing is signaled unless the running process is verified to be the recorded daemon. A
/// daemon whose process already ended counts as ended, unless its endpoint still accepts
/// connections.
///
/// # Errors
///
/// Returns an error when the identity cannot be verified, the process cannot be signaled, or it
/// still runs after being killed.
#[cfg(unix)]
pub async fn terminate_daemon(record: &DaemonRecord) -> Result<(), DaemonTerminationError> {
    let pid = record.pid.ok_or(DaemonTerminationError::NoProcessId)?;
    // Bound before the verification, so that what is verified is what gets signaled.
    let process = ProcessHandle::open(pid)?;
    terminate_bound(record, process, STOP_WAIT).await
}

#[cfg(unix)]
async fn terminate_bound(
    record: &DaemonRecord,
    process: Option<ProcessHandle>,
    grace: Duration,
) -> Result<(), DaemonTerminationError> {
    let classification = classify_daemon_record(record).await;
    let gone = match &process {
        Some(process) => process.has_exited()?,
        None => true,
    };
    if gone {
        if process.is_some() && proves_identity(classification) {
            return Ok(());
        }
        // Asked again now that the process is known to be gone: it may have ended in between. When
        // something still accepts connections, the recorded daemon may be running elsewhere.
        return match classify_daemon_record(record).await {
            DaemonRecordClassification::UnreachableStale => Ok(()),
            classification => Err(DaemonTerminationError::Refused(classification)),
        };
    }
    let Some(process) = process.filter(|_| proves_identity(classification)) else {
        return Err(DaemonTerminationError::Refused(classification));
    };
    process.signal(rustix::process::Signal::TERM)?;
    if process.exited_within(grace).await? {
        return Ok(());
    }
    process.signal(rustix::process::Signal::KILL)?;
    if process.exited_within(KILL_WAIT).await? {
        return Ok(());
    }
    Err(DaemonTerminationError::StillRunning {
        instance_id: record.instance_id.clone(),
        waited: KILL_WAIT,
    })
}

#[cfg(all(test, unix))]
mod tests;

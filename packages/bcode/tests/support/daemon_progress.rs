//! Waits on foreground `bcode server run` daemons by readiness and progress,
//! never by wall-clock deadlines.
//!
//! Shared by the integration targets that start their own daemon; each includes
//! it with `#[path = "support/daemon_progress.rs"] mod daemon_progress;`.

use std::process::Output;
use std::time::{Duration, Instant};

/// A long-running process a test started: a foreground daemon or a watcher.
///
/// While it lives, its CPU time counts as progress for a CLI command the test
/// runs (see [`long_running_cpu_readings`]): one waiting on a slow daemon is
/// progressing, not hung.
pub struct ForegroundDaemon(pub std::process::Child);

/// Process ids of the live [`ForegroundDaemon`]s. nextest runs each test in its
/// own process, so these are this test's processes.
static LONG_RUNNING_PIDS: std::sync::Mutex<Vec<u32>> = std::sync::Mutex::new(Vec::new());

/// The foreground server's own readiness event: `bcode_server` logs it at info
/// level, which a foreground `server run` writes to stderr, once its listener
/// accepts clients (just before it would notify a launcher).
const DAEMON_READY_LOG_MARKER: &str = "server ready; accepting clients";

impl ForegroundDaemon {
    pub fn new(child: std::process::Child) -> Self {
        LONG_RUNNING_PIDS.lock().unwrap().push(child.id());
        Self(child)
    }

    /// Wait for the daemon's own readiness event in `log_path`, then check the
    /// IPC handshake once with `probe`.
    ///
    /// There is no startup deadline: a loaded machine may take any time to start
    /// the daemon. The daemon exiting fails at once, with its log; a daemon that
    /// stops making progress (see [`ProgressWatch`]) before it is ready fails as
    /// hung. Probing only after the readiness event keeps the probes' own load
    /// off a starting daemon, and keeps their work from counting as its progress.
    pub fn wait_until_ready(&mut self, log_path: &std::path::Path, probe: impl FnOnce() -> Output) {
        let pid = self.0.id();
        let mut progress = ProgressWatch::new();
        loop {
            if let Some(status) = self.0.try_wait().unwrap() {
                panic!(
                    "daemon exited ({status}) before becoming ready: {}",
                    std::fs::read_to_string(log_path).unwrap_or_default()
                );
            }
            let log = std::fs::read_to_string(log_path).unwrap_or_default();
            if log.contains(DAEMON_READY_LOG_MARKER) {
                break;
            }
            assert!(
                !progress.stalled(|| vec![process_cpu_reading(pid), file_len_reading(log_path)]),
                "daemon hung during startup: no CPU time used and no log written for {STALL_WINDOW:?}: {log}"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
        let output = probe();
        assert!(
            output.status.success(),
            "daemon logged readiness but refused the IPC handshake: status={} stdout={} stderr={}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

impl Drop for ForegroundDaemon {
    fn drop(&mut self) {
        let pid = self.0.id();
        LONG_RUNNING_PIDS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retain(|live| *live != pid);
        if !matches!(self.0.try_wait(), Ok(Some(_))) {
            let _ = self.0.kill();
        }
        let _ = self.0.wait();
    }
}

/// How long everything a wait observes may show no progress at all before the
/// wait reports a hang.
///
/// This bounds stalls, not durations: any CPU time a watched process uses (the
/// readings resolve 10 ms) or any output it writes restarts the window, so a
/// slow start on a loaded machine never reaches it. A process that is not
/// scheduled even once in two minutes is blocked: on a lock, a dead peer, or a
/// child that never answers. A process spinning without ever finishing still
/// looks busy; only the test runner's own timeout can tell that from slow work.
pub const STALL_WINDOW: Duration = Duration::from_secs(120);

/// Detects when a wait stops seeing progress, sampling at most once a second
/// (on macOS each CPU reading runs `ps`).
pub struct ProgressWatch {
    readings: Option<Vec<Option<String>>>,
    changed: Instant,
    sampled: Option<Instant>,
}

impl ProgressWatch {
    pub fn new() -> Self {
        Self {
            readings: None,
            changed: Instant::now(),
            sampled: None,
        }
    }

    /// Whether `sample`'s readings (CPU times, output lengths, event counts)
    /// have not changed for [`STALL_WINDOW`].
    pub fn stalled(&mut self, sample: impl FnOnce() -> Vec<Option<String>>) -> bool {
        if self
            .sampled
            .is_some_and(|sampled| sampled.elapsed() < Duration::from_secs(1))
        {
            return false;
        }
        self.sampled = Some(Instant::now());
        let readings = sample();
        if self.readings.as_ref() != Some(&readings) {
            self.readings = Some(readings);
            self.changed = Instant::now();
        }
        self.changed.elapsed() >= STALL_WINDOW
    }
}

/// CPU readings of every live [`ForegroundDaemon`].
pub fn long_running_cpu_readings() -> Vec<Option<String>> {
    let pids = LONG_RUNNING_PIDS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    pids.into_iter().map(process_cpu_reading).collect()
}

/// An opaque reading of the CPU time `pid` has used: equal readings mean it used
/// none in between. `None` once the process is gone or cannot be read.
pub fn process_cpu_reading(pid: u32) -> Option<String> {
    #[cfg(target_os = "linux")]
    {
        // utime and stime, in clock ticks: fields 14 and 15, after the
        // parenthesized command name (which may contain spaces).
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let fields: Vec<&str> = stat.rsplit_once(')')?.1.split_whitespace().collect();
        Some(format!("{} {}", fields.get(11)?, fields.get(12)?))
    }
    #[cfg(not(target_os = "linux"))]
    {
        // Cumulative user and system time, in hundredths of a second on macOS.
        let output = std::process::Command::new("ps")
            .args(["-o", "time=", "-p", &pid.to_string()])
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .output()
            .ok()?;
        output
            .status
            .success()
            .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
    }
}

pub fn file_len_reading(path: &std::path::Path) -> Option<String> {
    std::fs::metadata(path)
        .ok()
        .map(|metadata| metadata.len().to_string())
}

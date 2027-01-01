//! Supervisor of one durable background job, and the files it shares with the plugin.
//!
//! A background command does not run as a child of the daemon. The plugin writes the job's
//! record and starts a supervisor process, detached from the daemon (its own session on Unix;
//! a detached, new process group on Windows), through the Bcode executable serving the session
//! (`bcode __bcode-shell-job-supervisor`, with the record's path in [`RECORD_ENV`]). The
//! supervisor:
//!
//! * starts the command in its own process group (Unix) or Job Object (Windows), with stdin
//!   closed and output copied to the job's log, kept up to the record's `max_log_bytes`;
//! * records the supervisor's and the command's process identity (process id and start time,
//!   which defeats process-id reuse) in the process file;
//! * terminates the group, and all else the command started ([`Strays`]), when the
//!   record's deadline passes (`SIGTERM`, then `SIGKILL` after
//!   [`TERMINATE_GRACE`]; `TerminateJobObject` on Windows), or when the record disappears
//!   because the session was deleted;
//! * hangs up what the command left behind when it exits, as a closing terminal does
//!   (`SIGHUP` to the group; on Windows the Job Object's remaining processes are terminated);
//! * atomically writes the exit file: exit code or signal, whether the deadline killed it, the
//!   end time and the log size.
//!
//! The daemon stopping does not touch the supervisor, so a job outlives daemon restarts; the
//! next daemon reads the files to resume following it.
//!
//! Files of job `<id>` in its directory (`<session artifacts>/shell-jobs/`):
//!
//! * `<id>.json`: the [`JobRecord`], written by the plugin before the supervisor starts;
//! * `<id>.pid.json`: the [`ProcessRecord`], written by the supervisor once the command runs;
//! * `<id>.exit.json`: the [`ExitRecord`], written by the supervisor when the command ended;
//! * `<id>.seen`: written by the plugin when the session saw the exit in a tool result;
//! * `<id>.stop.json`: the [`UserStop`], written by the plugin when a person stops the job, and
//!   again with the processes it found and those it could not end;
//! * `<id>.left.json`: the [`Leftovers`], written by the plugin when it ends a job that no person
//!   stopped;
//! * `<id>.log`: the command's output.
//!
//! The JSON files are versioned; a reader treats an unreadable or unknown one as absent.

use std::ffi::OsStr;
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

pub(crate) mod direnv;

#[cfg(unix)]
#[path = "job_supervisor/unix.rs"]
mod platform;
#[cfg(not(any(unix, windows)))]
#[path = "job_supervisor/unsupported.rs"]
mod platform;
#[cfg(windows)]
#[path = "job_supervisor/windows.rs"]
mod platform;

/// First argument that makes the Bcode executable run a job supervisor.
pub const PROCESS_MARKER: &str = "__bcode-shell-job-supervisor";
/// Environment variable naming the supervised job's record.
pub const RECORD_ENV: &str = "BCODE_SHELL_JOB_RECORD";
/// Version of every JSON job file this build writes and reads.
pub const FORMAT_VERSION: u32 = 1;
/// How long a terminated group has before it is killed.
pub const TERMINATE_GRACE: Duration = Duration::from_secs(2);
/// How long killed processes may take to be gone.
const KILL_WAIT: Duration = Duration::from_secs(1);
/// Most processes examined for what a stopped command started.
const MAX_DESCENDANTS: usize = 4096;
/// How often the supervisor checks the deadline while the command runs.
const WATCH_INTERVAL: Duration = Duration::from_millis(100);
/// How often the supervisor checks that its record still exists.
const RECORD_CHECK_INTERVAL: Duration = Duration::from_secs(2);
/// How long an exited command's output may take to reach the log.
const DRAIN_WAIT: Duration = Duration::from_millis(250);
/// Longest job identifier accepted as a file name.
const MAX_JOB_ID_BYTES: usize = 64;

/// Milliseconds since the Unix epoch.
#[must_use]
pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| {
            u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
        })
}

/// Whether `job_id` is usable as a job file name: ASCII letters, digits and `-`, bounded.
#[must_use]
pub fn is_valid_job_id(job_id: &str) -> bool {
    !job_id.is_empty()
        && job_id.len() <= MAX_JOB_ID_BYTES
        && job_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
}

/// Paths of one job's files.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobFiles {
    dir: PathBuf,
    job_id: String,
}

impl JobFiles {
    /// Files of `job_id` in `dir`, when the identifier is a valid file name.
    #[must_use]
    pub fn new(dir: &Path, job_id: &str) -> Option<Self> {
        is_valid_job_id(job_id).then(|| Self {
            dir: dir.to_path_buf(),
            job_id: job_id.to_owned(),
        })
    }

    /// Files of the job whose record is at `record`.
    #[must_use]
    pub fn from_record(record: &Path) -> Option<Self> {
        let job_id = record.file_name()?.to_str()?.strip_suffix(".json")?;
        Self::new(record.parent()?, job_id)
    }

    /// The job's identifier.
    #[must_use]
    pub fn job_id(&self) -> &str {
        &self.job_id
    }

    /// Directory holding the job's files.
    #[must_use]
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn file(&self, suffix: &str) -> PathBuf {
        self.dir.join(format!("{}{suffix}", self.job_id))
    }

    /// The [`JobRecord`].
    #[must_use]
    pub fn record(&self) -> PathBuf {
        self.file(".json")
    }

    /// The [`ProcessRecord`].
    #[must_use]
    pub fn process(&self) -> PathBuf {
        self.file(".pid.json")
    }

    /// The [`ExitRecord`].
    #[must_use]
    pub fn exit(&self) -> PathBuf {
        self.file(".exit.json")
    }

    /// Marker that the session saw the exit.
    #[must_use]
    pub fn seen(&self) -> PathBuf {
        self.file(".seen")
    }

    /// The [`UserStop`].
    #[must_use]
    pub fn user_stop(&self) -> PathBuf {
        self.file(".stop.json")
    }

    /// The [`Leftovers`].
    #[must_use]
    pub fn leftovers(&self) -> PathBuf {
        self.file(".left.json")
    }

    /// Marker written when `shell.job terminate` asks a job to stop, so a supervisor waiting on
    /// or finishing a `direnv` load never starts the command.
    #[must_use]
    pub fn stop_requested(&self) -> PathBuf {
        self.file(".term")
    }

    /// The command's output.
    #[must_use]
    pub fn log(&self) -> PathBuf {
        self.file(".log")
    }

    /// Remove every file of the job, ignoring files that do not exist or cannot be removed.
    pub fn remove_all(&self) {
        // The record goes first: a supervisor that still runs sees it gone and stops the job.
        for path in [
            self.record(),
            self.process(),
            self.exit(),
            self.seen(),
            self.user_stop(),
            self.leftovers(),
            self.stop_requested(),
            self.log(),
        ] {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Optional `direnv` environment load performed by the supervisor before starting `program`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DirenvJobLoad {
    /// Direnv executable (`"direnv"` in production; stand-in path in tests).
    pub program: String,
    /// Working directory passed to `direnv exec`.
    pub cwd: PathBuf,
    /// Hex lock identifier derived from the canonical `.envrc` (or directory) path.
    pub lock_id: String,
    /// Private per-user lock directory resolved by the host before applying command env removals,
    /// ensuring foreground and supervised loads serialize on the same path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lock_dir: Option<PathBuf>,
    /// Bounded display path of the `.envrc` or directory for diagnostics.
    pub target_display: String,
    /// Time limit for loading the environment, separate from the command's `timeout_ms`.
    pub timeout_ms: u64,
}

/// What the plugin asks a supervisor to run, written before the supervisor starts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JobRecord {
    /// [`FORMAT_VERSION`].
    pub version: u32,
    /// The job's identifier.
    pub job_id: String,
    /// Session that owns the job.
    pub session_id: String,
    /// The command as the model wrote it.
    pub command: String,
    /// Program to execute.
    pub program: String,
    /// Its arguments.
    pub args: Vec<String>,
    /// When the job started, in milliseconds since the Unix epoch.
    pub started_at_ms: u64,
    /// The job's `timeout_ms`, when it has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
    /// When the supervisor terminates the job, in milliseconds since the Unix epoch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deadline_at_ms: Option<u64>,
    /// Bytes of output kept in the log.
    pub max_log_bytes: u64,
    /// Optional `direnv` environment load performed by the supervisor before starting `program`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub direnv: Option<DirenvJobLoad>,
}

/// One process, identified across process-id reuse.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProcessIdentity {
    /// Process id.
    pub pid: u32,
    /// Platform start time of the process, when the platform reports one.
    #[serde(default)]
    pub started: Option<u64>,
}

impl ProcessIdentity {
    /// The identity of the running process `pid`.
    #[must_use]
    pub fn of(pid: u32) -> Self {
        Self {
            pid,
            started: platform::start_time(pid),
        }
    }

    /// Whether this process still runs: its id is live and, where the platform reports start
    /// times, it started when recorded (so a reused id does not count).
    #[must_use]
    pub fn alive(&self) -> bool {
        platform::alive(self)
    }
}

/// The supervisor's and the command's identities, written once the command runs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProcessRecord {
    /// [`FORMAT_VERSION`].
    pub version: u32,
    /// The supervisor.
    pub supervisor: ProcessIdentity,
    /// The command; on Unix it leads the job's process group.
    pub command: ProcessIdentity,
    /// Name of the job's Job Object (Windows).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job_object: Option<String>,
}

impl ProcessRecord {
    /// Whether the supervisor or the command still runs.
    #[must_use]
    pub fn alive(&self) -> bool {
        self.supervisor.alive() || self.command.alive()
    }
}

/// How the command ended, written once by its supervisor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExitRecord {
    /// [`FORMAT_VERSION`].
    pub version: u32,
    /// Exit code, when the command exited normally.
    #[serde(default)]
    pub code: Option<i32>,
    /// Signal that ended the command (Unix).
    #[serde(default)]
    pub signal: Option<i32>,
    /// The job's deadline passed and the supervisor terminated it.
    #[serde(default)]
    pub timed_out: bool,
    /// When the command ended, in milliseconds since the Unix epoch.
    pub ended_at_ms: u64,
    /// Bytes in the log.
    #[serde(default)]
    pub log_bytes: u64,
    /// Output beyond `max_log_bytes` was discarded.
    #[serde(default)]
    pub log_truncated: bool,
    /// Why the command could not start.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl ExitRecord {
    fn failed(message: String) -> Self {
        Self {
            version: FORMAT_VERSION,
            code: None,
            signal: None,
            timed_out: false,
            ended_at_ms: now_ms(),
            log_bytes: 0,
            log_truncated: false,
            error: Some(message),
        }
    }
}

/// A person asked to stop the job.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UserStop {
    /// [`FORMAT_VERSION`].
    pub version: u32,
    /// When it was asked for, in milliseconds since the Unix epoch.
    pub asked_at_ms: u64,
    /// The job's processes that were running when it was stopped; after the stop, those that
    /// could not be ended.
    pub processes: Vec<ProcessIdentity>,
}

impl Versioned for UserStop {
    fn version(&self) -> u32 {
        self.version
    }
}

/// Processes of a job that no person stopped, noted while the job is being ended. Afterwards those
/// that could not be ended.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Leftovers {
    /// [`FORMAT_VERSION`].
    pub version: u32,
    /// The processes.
    pub processes: Vec<ProcessIdentity>,
}

impl Versioned for Leftovers {
    fn version(&self) -> u32 {
        self.version
    }
}

/// Write `value` as JSON to `path` atomically: readers see the old file or the whole new one.
///
/// # Errors
/// Returns the error of serializing `value`, or the I/O error of creating, writing, syncing or
/// renaming the file.
pub fn write_atomic(path: &Path, value: &impl Serialize) -> std::io::Result<()> {
    let bytes = serde_json::to_vec(value).map_err(std::io::Error::other)?;
    let mut temporary = path.as_os_str().to_owned();
    temporary.push(format!(".{}.tmp", std::process::id()));
    let temporary = PathBuf::from(temporary);
    let written = (|| {
        let mut file = std::fs::File::create(&temporary)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        std::fs::rename(&temporary, path)
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    written
}

/// Read a versioned job file; `None` when it is missing, unreadable or of another version.
#[must_use]
pub fn read_versioned<T: serde::de::DeserializeOwned + Versioned>(path: &Path) -> Option<T> {
    let bytes = std::fs::read(path).ok()?;
    serde_json::from_slice::<T>(&bytes)
        .ok()
        .filter(|value| value.version() == FORMAT_VERSION)
}

/// A job file carrying [`FORMAT_VERSION`].
pub trait Versioned {
    /// The file's version.
    fn version(&self) -> u32;
}

impl Versioned for JobRecord {
    fn version(&self) -> u32 {
        self.version
    }
}

impl Versioned for ProcessRecord {
    fn version(&self) -> u32 {
        self.version
    }
}

impl Versioned for ExitRecord {
    fn version(&self) -> u32 {
        self.version
    }
}

/// How a job's group is stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stop {
    /// Ask it to end (`SIGTERM`; Windows has no gentler stop than terminating the Job Object).
    Terminate,
    /// End it (`SIGKILL`; `TerminateJobObject`).
    Kill,
}

/// What a signal to the process group of a command that is being stopped may leave behind.
///
/// Those are a build tool's workers in groups of their own, and members of the group that ignore
/// the request to end and outlive the command, after which the group can no longer be signalled.
///
/// A process counts while its chain of parents leads to the command, so it must be noted before
/// the command ends. The command of a job also counts itself, with every process of its session,
/// whose parents may be gone ([`Strays::note_job`]). A process that started a session of its own
/// and whose parent already exited is not found. Windows needs none of this: a Job Object holds
/// everything the command started. Among Unix platforms, only Linux, Android and macOS find any.
#[derive(Debug, Default)]
pub struct Strays {
    noted: Vec<Stray>,
    /// Leader of the session that holds only the job: its supervisor.
    session: Option<u32>,
}

#[derive(Debug, Clone, Copy)]
struct Stray {
    process: ProcessIdentity,
    /// Signalled with the command's group when that is asked to end.
    in_group: bool,
}

impl Strays {
    /// Processes that an earlier stop left behind.
    #[must_use]
    pub fn left_by_earlier_stop(processes: &[ProcessIdentity]) -> Self {
        Self {
            noted: processes
                .iter()
                .map(|process| Stray {
                    process: *process,
                    in_group: false,
                })
                .collect(),
            session: None,
        }
    }

    fn add(&mut self, pid: u32, in_group: bool) {
        let process = ProcessIdentity::of(pid);
        // Without a start time it already ended, and its number may name another one soon.
        if process.started.is_some()
            && self.noted.len() < MAX_DESCENDANTS
            && !self.noted.iter().any(|known| known.process == process)
        {
            self.noted.push(Stray { process, in_group });
        }
    }

    /// Note what the process `command`, which leads its own group, started outside it so far.
    pub fn note(&mut self, command: u32) {
        self.note_descendants(&platform::Processes::read(), Some(command));
    }

    /// Note every process in a verified `session_leader`'s session (other than `exclude`) and
    /// descendants of a verified-live `root` (and of already-noted processes).
    ///
    /// * `root` is traversed only while [`ProcessIdentity::alive`] confirms the exact recorded
    ///   process is still live (never a reaped or recycled PID).
    /// * `session_leader` must be owned/pinned by the caller (for example this running process or
    ///   an unreaped child handle that still pins its session id).
    /// * When `separate_group_signal` is `false`, noted processes are signalled individually by
    ///   [`Self::stop`] on both `Terminate` and `Kill`.
    pub(crate) fn note_verified_session_tree(
        &mut self,
        root: Option<ProcessIdentity>,
        session_leader: Option<u32>,
        exclude: Option<u32>,
        separate_group_signal: bool,
    ) {
        let processes = platform::Processes::read();
        let group_leader = root.filter(ProcessIdentity::alive).map(|id| id.pid);
        let mut pending: Vec<u32> = self.running().map(|process| process.pid).collect();
        if let Some(root_pid) = group_leader {
            pending.push(root_pid);
        }
        if let Some(session_leader) = session_leader {
            for member in processes.session_members(session_leader) {
                if Some(member) != exclude {
                    pending.push(member);
                    let in_group = separate_group_signal
                        && group_leader.is_some_and(|leader| platform::in_group(member, leader));
                    self.add(member, in_group);
                }
            }
        }
        let mut visited = std::collections::BTreeSet::new();
        while let Some(parent) = pending.pop() {
            if !visited.insert(parent) || visited.len() > MAX_DESCENDANTS {
                continue;
            }
            for child in processes.children(parent) {
                if Some(child) != exclude {
                    pending.push(child);
                    let in_group = separate_group_signal
                        && group_leader.is_some_and(|leader| platform::in_group(child, leader));
                    self.add(child, in_group);
                }
            }
        }
    }

    /// Note what the noted processes, and those of the group that `command` leads, started
    /// outside that group.
    fn note_descendants(&mut self, processes: &platform::Processes, command: Option<u32>) {
        let mut pending = command.into_iter().collect::<Vec<_>>();
        pending.extend(self.running().map(|process| process.pid));
        let mut visited = std::collections::BTreeSet::new();
        while let Some(parent) = pending.pop() {
            if !visited.insert(parent) || visited.len() > MAX_DESCENDANTS {
                continue;
            }
            for child in processes.children(parent) {
                pending.push(child);
                if command.is_none_or(|command| !platform::in_group(child, command)) {
                    self.add(child, false);
                }
            }
        }
    }

    /// Note a job's `command` and all it started so far. `supervisor` leads the job's session, in
    /// which nothing else runs.
    pub fn note_job(&mut self, command: u32, supervisor: u32) {
        let processes = platform::Processes::read();
        self.add(command, true);
        self.note_descendants(&processes, Some(command));
        if platform::in_session(command, supervisor) {
            self.session = Some(supervisor);
            for process in processes.session_members(supervisor) {
                if process != supervisor {
                    self.add(process, platform::in_group(process, command));
                }
            }
        }
    }

    /// Note what the noted processes started meanwhile.
    fn refresh(&mut self) {
        let processes = platform::Processes::read();
        self.note_descendants(&processes, None);
        // The session's number is not given to another while a member of it runs.
        let session = self.session.filter(|session| {
            self.running()
                .any(|process| platform::in_session(process.pid, *session))
        });
        if let Some(session) = session {
            for process in processes.session_members(session) {
                if process != session {
                    self.add(process, false);
                }
            }
        }
    }

    fn running(&self) -> impl Iterator<Item = ProcessIdentity> {
        self.noted
            .iter()
            .map(|known| known.process)
            .filter(ProcessIdentity::alive)
    }

    /// The noted processes that still run.
    #[must_use]
    pub fn remaining(&self) -> Vec<ProcessIdentity> {
        self.running().collect()
    }

    /// Stop the noted processes that still run. Asking to end leaves out the members of the
    /// command's group, which is asked as a whole.
    pub fn stop(&self, stop: Stop) {
        for known in &self.noted {
            if (stop == Stop::Kill || !known.in_group) && known.process.alive() {
                platform::stop_process(known.process.pid, stop);
            }
        }
    }

    /// Give the noted processes, already asked to end, until `deadline`, then kill the rest and
    /// what they start meanwhile. Returns those that even so still run.
    #[must_use = "the processes that still run"]
    pub fn finish(&mut self, deadline: Instant) -> Vec<ProcessIdentity> {
        let mut killed_until = None;
        loop {
            self.refresh();
            let remaining = self.remaining();
            let now = Instant::now();
            if remaining.is_empty() || killed_until.is_some_and(|until| now >= until) {
                return remaining;
            }
            if now >= deadline {
                self.stop(Stop::Kill);
                killed_until.get_or_insert(now + KILL_WAIT);
            }
            std::thread::sleep(WATCH_INTERVAL);
        }
    }
}

/// How often this thread read all processes.
#[cfg(all(test, target_os = "linux"))]
#[must_use]
pub fn process_reads() -> usize {
    platform::PROCESS_READS.get()
}

/// Stop the group of the job `process` describes, and what else it started, from a process other
/// than its supervisor. `strays` keeps the job's processes between calls.
///
/// On Unix the group is signalled only while its leader, the command, is the process recorded
/// (same id and start time), so a reused process id is never signalled. On Windows the job's
/// named Job Object is terminated, which exists only while its supervisor runs. Returns whether
/// the group or Job Object was signalled; processes in `strays` do not count.
#[must_use = "whether anything was signalled"]
pub fn stop_recorded(process: &ProcessRecord, stop: Stop, strays: &mut Strays) -> bool {
    if process.command.alive() {
        strays.note_job(process.command.pid, process.supervisor.pid);
    }
    let signalled = platform::stop_recorded(process, stop);
    strays.stop(stop);
    signalled
}

/// Start a supervisor from `command`, detached from the starting process.
///
/// On Unix it gets its own session; on Windows a detached new process group outside the caller's
/// Job Object, where allowed.
///
/// # Errors
/// Returns the error of starting the supervisor.
pub fn spawn_detached(command: &mut std::process::Command) -> std::io::Result<std::process::Child> {
    platform::spawn_detached(command)
}

/// Run the job supervisor when this process was started as one, returning its exit code.
///
/// The Bcode executable calls this before anything else; `None` means the process is not a
/// supervisor.
#[must_use]
pub fn process_entry() -> Option<i32> {
    let mut args = std::env::args_os().skip(1);
    if args.next().as_deref() != Some(OsStr::new(PROCESS_MARKER)) {
        return None;
    }
    let Some(record) = std::env::var_os(RECORD_ENV) else {
        return Some(2);
    };
    Some(supervise(Path::new(&record)))
}

/// Output copied to the log so far.
#[derive(Debug, Default)]
struct Output {
    bytes: AtomicU64,
    truncated: AtomicBool,
    done: AtomicBool,
}

/// Copy the command's output to its log, keeping at most `limit` bytes.
fn copy_output(mut output: impl std::io::Read, mut log: std::fs::File, limit: u64, state: &Output) {
    let mut buffer = [0_u8; 16 * 1024];
    let mut kept = 0_u64;
    loop {
        let read = match output.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => read,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        };
        if state.truncated.load(Ordering::Relaxed) {
            continue;
        }
        let room = usize::try_from(limit.saturating_sub(kept)).unwrap_or(usize::MAX);
        let take = read.min(room);
        if take > 0 && log.write_all(&buffer[..take]).is_ok() {
            kept += take as u64;
            state.bytes.store(kept, Ordering::Release);
        }
        if take < read {
            let note =
                format!("\n[bcode: log truncated at {limit} bytes; later output was discarded]\n");
            if log.write_all(note.as_bytes()).is_ok() {
                kept += note.len() as u64;
                state.bytes.store(kept, Ordering::Release);
            }
            state.truncated.store(true, Ordering::Release);
        }
    }
    let _ = log.flush();
    state.done.store(true, Ordering::Release);
}

/// How the supervised command ended.
struct Watched {
    status: Option<std::process::ExitStatus>,
    timed_out: bool,
    orphaned: bool,
}

/// Wait for the command's exit, stopping its group when the deadline passes on `clock` or the
/// job's record disappears.
fn watch(
    receiver: &std::sync::mpsc::Receiver<std::io::Result<std::process::ExitStatus>>,
    group: &platform::Group,
    command: u32,
    files: &JobFiles,
    deadline_at_ms: Option<u64>,
    clock: &dyn Fn() -> u64,
) -> Watched {
    let mut timed_out = false;
    let mut orphaned = false;
    let mut kill_at: Option<Instant> = None;
    let mut killed = false;
    let mut strays = Strays::default();
    let mut next_record_check = Instant::now() + RECORD_CHECK_INTERVAL;
    let status = loop {
        match receiver.recv_timeout(WATCH_INTERVAL) {
            Ok(status) => break status.ok(),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break None,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
        }
        let now = Instant::now();
        match kill_at {
            None => {
                if deadline_at_ms.is_some_and(|deadline| clock() >= deadline) {
                    timed_out = true;
                } else if now >= next_record_check {
                    next_record_check = now + RECORD_CHECK_INTERVAL;
                    // The record goes when the session is deleted; nobody follows the job then.
                    orphaned = matches!(files.record().try_exists(), Ok(false));
                }
                if timed_out || orphaned {
                    strays.note_job(command, std::process::id());
                    group.stop(Stop::Terminate);
                    strays.stop(Stop::Terminate);
                    kill_at = Some(now + TERMINATE_GRACE);
                }
            }
            Some(at) if !killed && now >= at => {
                strays.note_job(command, std::process::id());
                group.stop(Stop::Kill);
                strays.stop(Stop::Kill);
                killed = true;
            }
            Some(_) => {}
        }
    };
    if let Some(deadline) = kill_at {
        // Nobody could do more about what even this leaves running.
        let _ = strays.finish(deadline);
    }
    Watched {
        status,
        timed_out,
        orphaned,
    }
}

/// Supervise the job whose record is at `record_path` until its command ends, returning the
/// supervisor's exit code.
#[must_use]
pub fn supervise(record_path: &Path) -> i32 {
    supervise_with_clock(record_path, &now_ms)
}

fn stop_intended(files: &JobFiles) -> bool {
    files.stop_requested().exists() || files.user_stop().exists()
}

fn write_stopped_exit(files: &JobFiles, signal: Option<i32>) -> i32 {
    let exit = ExitRecord {
        version: FORMAT_VERSION,
        code: None,
        signal,
        timed_out: false,
        ended_at_ms: now_ms(),
        log_bytes: 0,
        log_truncated: false,
        error: None,
    };
    i32::from(write_atomic(&files.exit(), &exit).is_err())
}

fn record_direnv_load_failure(
    files: &JobFiles,
    target_display: &str,
    error: &direnv::LoadError,
) -> i32 {
    if matches!(files.record().try_exists(), Ok(false)) {
        files.remove_all();
        return 0;
    }
    let signal = match error {
        direnv::LoadError::Exit(status) => platform::exit_signal(*status),
        _ => None,
    };
    if stop_intended(files) {
        return write_stopped_exit(files, signal);
    }
    let exit = ExitRecord {
        version: FORMAT_VERSION,
        code: None,
        signal,
        timed_out: matches!(error, direnv::LoadError::TimedOut { .. }),
        ended_at_ms: now_ms(),
        log_bytes: 0,
        log_truncated: false,
        error: Some(error.describe(target_display)),
    };
    i32::from(write_atomic(&files.exit(), &exit).is_err())
}

/// Load a job's `direnv` environment inside the supervisor process before starting the command.
///
/// Returns `Ok(loaded_env)` when the command should launch, or `Err(exit_code)` when the
/// supervisor has already finished (written `files.exit()` or cleaned up an orphaned job).
fn load_direnv_for_job(
    files: &JobFiles,
    supervisor_identity: ProcessIdentity,
    direnv_load: &DirenvJobLoad,
    clock: &dyn Fn() -> u64,
) -> Result<direnv::LoadedEnv, i32> {
    // Record the supervisor's identity immediately so `start_supervisor` returns promptly and
    // `shell.job terminate` can stop the job even while direnv is waiting or loading.
    let initial_process = ProcessRecord {
        version: FORMAT_VERSION,
        supervisor: supervisor_identity,
        command: supervisor_identity,
        job_object: None,
    };
    if let Err(error) = write_atomic(&files.process(), &initial_process) {
        let _ = write_atomic(
            &files.exit(),
            &ExitRecord::failed(format!("cannot record the job's processes: {error}")),
        );
        return Err(1);
    }
    let timeout_ms = direnv_load.timeout_ms.max(1);
    let load_deadline = clock().saturating_add(timeout_ms);
    let timed_out = || clock() >= load_deadline;
    let orphaned = || matches!(files.record().try_exists(), Ok(false));
    let cancelled = || orphaned() || stop_intended(files);
    let lock = direnv_load
        .lock_dir
        .as_deref()
        .map_or_else(
            || {
                direnv::acquire_cross_process_lock(
                    &direnv_load.lock_id,
                    timeout_ms,
                    &timed_out,
                    &cancelled,
                )
            },
            |dir| {
                direnv::acquire_cross_process_lock_in(
                    dir,
                    &direnv_load.lock_id,
                    timeout_ms,
                    &timed_out,
                    &cancelled,
                )
            },
        )
        .map_err(|error| record_direnv_load_failure(files, &direnv_load.target_display, &error))?;
    let remove_record_env = [std::ffi::OsString::from(RECORD_ENV)];
    let mut on_spawn = |loader_pid: u32, job_object: Option<String>| {
        let loader_process = ProcessRecord {
            version: FORMAT_VERSION,
            supervisor: supervisor_identity,
            command: ProcessIdentity::of(loader_pid),
            job_object,
        };
        let _ = write_atomic(&files.process(), &loader_process);
    };
    let captured = direnv::run_capture(
        &direnv::CaptureSpec {
            program: OsStr::new(&direnv_load.program),
            cwd: &direnv_load.cwd,
            remove_env: &remove_record_env,
            set_env: &[],
            timeout_ms,
            timed_out: &timed_out,
            cancelled: &cancelled,
        },
        direnv::Isolation::InSupervisorSession {
            job_id: files.job_id(),
            supervisor_pid: std::process::id(),
            on_spawn: &mut on_spawn,
        },
    );
    drop(lock);
    let env = captured
        .map_err(|error| record_direnv_load_failure(files, &direnv_load.target_display, &error))?;
    // Even if a loader handled TERM by finishing capture cleanly, never launch the command once
    // deletion or termination has been requested.
    if orphaned() {
        files.remove_all();
        return Err(0);
    }
    if stop_intended(files) {
        return Err(write_stopped_exit(files, None));
    }
    Ok(env)
}

fn build_supervised_command(
    record: &JobRecord,
    loaded_env: &direnv::LoadedEnv,
    stdout: std::io::PipeWriter,
    stderr: std::io::PipeWriter,
) -> std::process::Command {
    let mut command = std::process::Command::new(&record.program);
    command
        .args(&record.args)
        .stdin(std::process::Stdio::null())
        .stdout(stdout)
        .stderr(stderr)
        .env_remove(RECORD_ENV);
    // Apply loaded project environment changes only to the supervised command, never to the
    // supervisor itself.
    for name in &loaded_env.remove_env {
        command.env_remove(name);
    }
    for (name, value) in &loaded_env.set_env {
        command.env(name, value);
    }
    command
}

fn resolve_job_direnv(
    files: &JobFiles,
    supervisor_identity: ProcessIdentity,
    record: &JobRecord,
    clock: &dyn Fn() -> u64,
) -> Result<(direnv::LoadedEnv, Option<u64>), i32> {
    let Some(direnv_load) = &record.direnv else {
        return Ok((direnv::LoadedEnv::default(), record.deadline_at_ms));
    };
    let env = load_direnv_for_job(files, supervisor_identity, direnv_load, clock)?;
    let deadline = record
        .timeout_ms
        .map(|timeout| clock().saturating_add(timeout));
    Ok((env, deadline))
}

fn check_prelaunch_stop(files: &JobFiles) -> Option<i32> {
    if matches!(files.record().try_exists(), Ok(false)) {
        files.remove_all();
        return Some(0);
    }
    stop_intended(files).then(|| write_stopped_exit(files, None))
}

/// [`supervise`], judging the record's deadline by `clock` (milliseconds since the Unix epoch,
/// like [`now_ms`]); tests hold the deadline off until the command reached a known point.
#[must_use]
pub fn supervise_with_clock(record_path: &Path, clock: &dyn Fn() -> u64) -> i32 {
    let Some(files) = JobFiles::from_record(record_path) else {
        return 2;
    };
    let fail = |message: String| {
        let _ = write_atomic(&files.exit(), &ExitRecord::failed(message));
        1
    };
    let Some(record) = read_versioned::<JobRecord>(&files.record())
        .filter(|record| record.job_id == files.job_id())
    else {
        return fail("the job record is missing or unreadable".to_owned());
    };
    let log = match std::fs::File::create(files.log()) {
        Ok(log) => log,
        Err(error) => return fail(format!("cannot create {}: {error}", files.log().display())),
    };
    let supervisor_identity = ProcessIdentity::of(std::process::id());
    let (loaded_env, command_deadline_at_ms) =
        match resolve_job_direnv(&files, supervisor_identity, &record, clock) {
            Ok(resolved) => resolved,
            Err(code) => return code,
        };
    if let Some(code) = check_prelaunch_stop(&files) {
        return code;
    }
    let pipe = std::io::pipe().and_then(|(reader, writer)| {
        let error_writer = writer.try_clone()?;
        Ok((reader, writer, error_writer))
    });
    let (reader, writer, error_writer) = match pipe {
        Ok(pipe) => pipe,
        Err(error) => return fail(format!("cannot create the output pipe: {error}")),
    };
    let command = build_supervised_command(&record, &loaded_env, writer, error_writer);
    // `spawn_in_group` consumes the command, so only the command holds the pipe's write ends.
    let (mut child, group) = match platform::spawn_in_group(command, files.job_id()) {
        Ok(spawned) => spawned,
        Err(error) => return fail(format!("cannot start `{}`: {error}", record.program)),
    };
    let process = ProcessRecord {
        version: FORMAT_VERSION,
        supervisor: supervisor_identity,
        command: ProcessIdentity::of(child.id()),
        job_object: group.job_object_name(),
    };
    if let Err(error) = write_atomic(&files.process(), &process) {
        group.stop(Stop::Kill);
        let _ = child.wait();
        return fail(format!("cannot record the job's processes: {error}"));
    }
    if stop_intended(&files) {
        group.stop(Stop::Terminate);
    }
    let output = Arc::new(Output::default());
    {
        let output = Arc::clone(&output);
        let limit = record.max_log_bytes;
        std::thread::spawn(move || copy_output(reader, log, limit, &output));
    }
    let command = child.id();
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = sender.send(child.wait());
    });

    let Watched {
        status,
        timed_out,
        orphaned,
    } = watch(
        &receiver,
        &group,
        command,
        &files,
        command_deadline_at_ms,
        clock,
    );
    // The command is gone; hang up on what it left behind, as a closing terminal does.
    group.hang_up();
    let drain_deadline = Instant::now() + DRAIN_WAIT;
    while !output.done.load(Ordering::Acquire) && Instant::now() < drain_deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    if orphaned {
        files.remove_all();
        return 0;
    }
    let exit = ExitRecord {
        version: FORMAT_VERSION,
        code: status.and_then(|status| status.code()),
        signal: status.and_then(platform::exit_signal),
        timed_out,
        ended_at_ms: now_ms(),
        log_bytes: output.bytes.load(Ordering::Acquire),
        log_truncated: output.truncated.load(Ordering::Acquire),
        error: None,
    };
    i32::from(write_atomic(&files.exit(), &exit).is_err())
}

/// Read up to `length` bytes of `path` from `offset`.
///
/// # Errors
/// Returns the I/O error of opening, seeking or reading the file.
pub fn read_range(path: &Path, offset: u64, length: u64) -> std::io::Result<Vec<u8>> {
    use std::io::Seek as _;
    let mut file = std::fs::File::open(path)?;
    file.seek(std::io::SeekFrom::Start(offset))?;
    let mut bytes = Vec::new();
    file.take(length).read_to_end(&mut bytes)?;
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn job_files_derive_from_a_valid_identifier() {
        let files = JobFiles::new(Path::new("/jobs"), "job-0a1b").unwrap();
        assert_eq!(files.record(), Path::new("/jobs/job-0a1b.json"));
        assert_eq!(files.exit(), Path::new("/jobs/job-0a1b.exit.json"));
        assert_eq!(
            JobFiles::from_record(&files.record()).as_ref(),
            Some(&files)
        );
        for invalid in ["", "../x", "job 1", "job/1", &"j".repeat(65)] {
            assert!(
                JobFiles::new(Path::new("/jobs"), invalid).is_none(),
                "{invalid}"
            );
        }
    }

    #[test]
    fn files_of_another_version_read_as_absent() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("exit.json");
        let mut exit = ExitRecord::failed("x".into());
        write_atomic(&path, &exit).unwrap();
        assert_eq!(read_versioned::<ExitRecord>(&path), Some(exit.clone()));
        exit.version = FORMAT_VERSION + 1;
        write_atomic(&path, &exit).unwrap();
        assert_eq!(read_versioned::<ExitRecord>(&path), None);
        std::fs::write(&path, b"{\"version\":1").unwrap();
        assert_eq!(read_versioned::<ExitRecord>(&path), None);
    }

    #[test]
    fn this_process_is_alive_and_a_stale_start_time_is_not() {
        let me = ProcessIdentity::of(std::process::id());
        assert!(me.alive());
        if let Some(started) = me.started {
            let reused = ProcessIdentity {
                started: Some(started + 1),
                ..me
            };
            assert!(!reused.alive(), "a reused process id counts as alive");
        }
    }

    #[cfg(unix)]
    #[test]
    fn reused_root_pid_does_not_note_unrelated_children() {
        let dir = tempfile::tempdir().unwrap();
        let child_pid_file = dir.path().join("child.pid");
        let mut parent = std::process::Command::new("sh")
            .args([
                "-c",
                &format!("sleep 30 & echo $! > '{}'; wait", child_pid_file.display()),
            ])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let child_pid: u32 = loop {
            if let Ok(text) = std::fs::read_to_string(&child_pid_file)
                && let Ok(pid) = text.trim().parse::<u32>()
            {
                break pid;
            }
            assert!(Instant::now() < deadline, "child pid never written");
            std::thread::sleep(Duration::from_millis(10));
        };
        let actual = ProcessIdentity::of(parent.id());
        if let Some(started) = actual.started {
            let stale_reused = ProcessIdentity {
                pid: actual.pid,
                started: Some(started.wrapping_add(1)),
            };
            let mut strays = Strays::default();
            strays.note_verified_session_tree(Some(stale_reused), None, None, false);
            assert!(
                strays.remaining().is_empty(),
                "stale/recycled root identity must not note unrelated live children: {:?}",
                strays.remaining()
            );
        }
        platform::stop_process(child_pid, Stop::Kill);
        let _ = parent.kill();
        let _ = parent.wait();
    }
}

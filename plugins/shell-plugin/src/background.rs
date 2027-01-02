//! Background shell commands: `shell.run` with `background: true`, the `shell.job` tool, and
//! the `background-job/v1` service the host follows jobs through.
//!
//! A background command is a durable job this plugin owns. Its files live under the session's
//! artifact directory, `shell-jobs/<job>.*` (see [`crate::job_supervisor`]): the job record is
//! written first, then a supervisor process detached from the daemon runs the command in its own
//! process group (a Job Object on Windows) with stdin closed and output written to
//! `shell-jobs/<job>.log`, kept up to `[tools.shell.background] max_log_bytes`. The supervisor
//! enforces the job's `timeout_ms`, when it has one, and records the exit.
//!
//! Before the command starts, the job is registered with the host through
//! [`bcode_plugin_sdk::background_job::host_contract::INTERFACE_ID`]; the host binds it to the
//! session that owns the invocation, keeps the registration across daemon restarts and asks
//! [`BackgroundJobs::status`] about it until it exits. The exit notification is worded here and
//! sent only when the session has not already seen the exit in a tool result.
//!
//! The host need not ask again and again: a thread waits for the processes of each job that the host
//! was told runs, and the host is told once when they are gone ([`BackgroundJobs::feed`]). That is so
//! for jobs of an earlier daemon as well, and when the supervisor itself was killed.
//!
//! Jobs survive daemon restarts: everything the plugin knows about a job is read from its files,
//! so a job started by an earlier daemon is resumed the first time the host or `shell.job` names
//! it with the session's artifact directory. A job whose processes are gone without an exit
//! record (the computer restarted, or the supervisor was killed) is reported `lost`. Turn
//! cancellation and daemon restarts do not touch jobs; `shell.job` terminate and the session's
//! deletion (through [`BackgroundJobs::terminate`]) kill the process group.
//!
//! A person sees and stops the same jobs through `background-job-view/v1`:
//! [`BackgroundJobs::list_for_user`], [`BackgroundJobs::read_for_user`] and
//! [`BackgroundJobs::stop_for_user`]. None of them marks an exit as seen by the session. A stop is
//! recorded before the job is killed, so the exit notification and `shell.job` say that the user
//! did it.
//!
//! The process table is a bounded cache: finished jobs beyond [`MAX_FINISHED_JOBS`] are dropped
//! from memory and read again from their files when named.

use std::collections::{BTreeMap, VecDeque};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex, PoisonError};
use std::time::{Duration, Instant};

use bcode_plugin_sdk::background_job::{
    JobRequest, MAX_NOTIFICATION_TEXT_BYTES, MAX_VIEW_TEXT_BYTES, Notification, StatusResponse,
    TerminateResponse, view_contract,
};
use bcode_plugin_sdk::notifications::NotificationFeed;
use bcode_tool::ToolInvocationResponse;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::job_supervisor::{
    self as supervisor, ExitRecord, FORMAT_VERSION, JobFiles, JobRecord, Leftovers,
    ProcessIdentity, ProcessRecord, Stop, TERMINATE_GRACE, UserStop, now_ms, read_range,
    read_versioned, write_atomic,
};
use crate::wait_clock::WaitClock;

/// Model-callable tool that inspects, waits for and terminates background commands.
pub const SHELL_JOB_TOOL_NAME: &str = "shell.job";
/// Directory of job files under the session's artifact directory.
pub const JOBS_DIR: &str = "shell-jobs";
/// How long starting a background command waits for its first output or exit.
const INITIAL_WAIT: Duration = Duration::from_secs(1);
/// How long a supervisor may take to start the command and record its processes. Generous: a
/// freshly built or first-launched Bcode executable can take many seconds to start.
const SUPERVISOR_START_WAIT: Duration = Duration::from_secs(60);
/// A resumed job whose supervisor has not recorded its processes yet counts as starting for
/// this long after it started; afterwards it is lost.
const STARTING_GRACE_MS: u64 = 120_000;
/// Bytes of first output returned when a background command starts.
const FIRST_OUTPUT_BYTES: u64 = 4 * 1024;
/// Bytes of output `shell.job` returns by default.
const DEFAULT_TAIL_BYTES: u64 = 4 * 1024;
/// Most bytes of output one `shell.job` call returns.
pub const MAX_READ_BYTES: u64 = 64 * 1024;
/// Default `shell.job` wait.
const DEFAULT_WAIT_MS: u64 = 30_000;
/// Largest `shell.job` wait.
pub const MAX_WAIT_MS: u64 = 3_600_000;
/// Finished jobs kept in memory; older ones are read again from their files when named.
pub const MAX_FINISHED_JOBS: usize = 64;
/// Bytes of the log's end quoted in an exit notification.
const NOTIFICATION_TAIL_BYTES: u64 = 1024;
/// Characters of the command quoted in results and notifications.
const COMMAND_PREVIEW_CHARS: usize = 200;
/// How often waits check for the exit and for turn cancellation.
const WAIT_SLICE: Duration = Duration::from_millis(50);
/// How often the supervisor's record is looked for of a job that is just starting.
const START_CHECK: Duration = Duration::from_secs(1);
/// How often a wait asks whether the user sent a message.
const INPUT_CHECK: Duration = Duration::from_secs(1);
/// Most jobs `shell.job` lists.
const TOOL_LIST_LIMIT: usize = 20;
/// Most jobs a person's list answers.
const MAX_LIST_LIMIT: usize = 256;
/// Jobs without a recorded exit examined for one list, newest first, and as many that were stopped.
const MAX_OPEN_EXAMINED: usize = 256;
/// Longest escape sequence held back at the end of a read until the rest of it is there.
const MAX_HELD_ESCAPE_BYTES: usize = 4096;
/// How long after a person asked to stop a job its end is not reported while processes of it still
/// run: they are being ended.
const STOPPING_MS: u64 = 10_000;
/// Most process ids named in a text.
const MAX_NAMED_PROCESSES: usize = 10;
/// Display label of exit notifications.
const NOTIFICATION_LABEL: &str = "Background command";

/// How a finished job ended.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Outcome {
    /// Its supervisor recorded the exit.
    Exited(ExitRecord),
    /// Its processes are gone without an exit record.
    Lost,
}

/// One background command, as read from its files.
#[derive(Debug)]
struct Job {
    files: JobFiles,
    record: JobRecord,
    process: Option<ProcessRecord>,
    outcome: Option<Outcome>,
    /// The session saw the exit in a tool result, so no notification is sent.
    exit_seen: bool,
    /// The host collected the exit.
    exit_collected: bool,
    /// A thread waits for its end ([`BackgroundJobs::tell_end`]).
    awaited: bool,
}

impl Job {
    /// Read the job whose files are `files`, when its record is readable and names it.
    fn load(files: JobFiles) -> Option<Self> {
        let record = read_versioned::<JobRecord>(&files.record())
            .filter(|record| record.job_id == files.job_id())?;
        let exit_seen = files.seen().exists();
        Some(Self {
            files,
            record,
            process: None,
            outcome: None,
            exit_seen,
            exit_collected: false,
            awaited: false,
        })
    }

    /// How the job ended, or `None` while it runs.
    fn observe(&mut self) -> Option<Outcome> {
        if let Some(outcome) = &self.outcome {
            return Some(outcome.clone());
        }
        let exited = || read_versioned::<ExitRecord>(&self.files.exit());
        if let Some(exit) = exited() {
            self.outcome = Some(Outcome::Exited(exit));
            return self.outcome.clone();
        }
        if self.process.is_none() {
            self.process = read_versioned::<ProcessRecord>(&self.files.process());
        }
        let running = self.process.as_ref().map_or_else(
            || now_ms().saturating_sub(self.record.started_at_ms) < STARTING_GRACE_MS,
            ProcessRecord::alive,
        );
        if running {
            return None;
        }
        // The supervisor may have recorded the exit just before it ended.
        self.outcome = Some(exited().map_or(Outcome::Lost, Outcome::Exited));
        self.outcome.clone()
    }

    fn view(&self) -> View {
        let stop = self.user_stop();
        View {
            job_id: self.record.job_id.clone(),
            command: self.record.command.clone(),
            log_path: self.files.log(),
            started_at_ms: self.record.started_at_ms,
            timeout_ms: self.record.timeout_ms,
            max_log_bytes: self.record.max_log_bytes,
            remaining: if self.outcome.is_some() {
                recorded_remaining(&self.files)
            } else {
                Vec::new()
            },
            stop_asked_at_ms: stop.map(|stop| stop.asked_at_ms),
            outcome: self.outcome.clone(),
        }
    }

    /// A person's request to stop the job, made before it ended.
    fn user_stop(&self) -> Option<UserStop> {
        let stop = read_versioned::<UserStop>(&self.files.user_stop())?;
        match &self.outcome {
            Some(Outcome::Exited(exit)) => !exit.timed_out && stop.asked_at_ms <= exit.ended_at_ms,
            Some(Outcome::Lost) | None => true,
        }
        .then_some(stop)
    }

    /// When the job last changed, as far as recorded: its end, else its start.
    const fn changed_at_ms(&self) -> u64 {
        match &self.outcome {
            Some(Outcome::Exited(exit)) => exit.ended_at_ms,
            Some(Outcome::Lost) | None => self.record.started_at_ms,
        }
    }
}

/// Background-command limits from `[tools.shell.background]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// Most running jobs per session.
    pub per_session: usize,
    /// Most running jobs in the daemon.
    pub total: usize,
    /// Bytes kept in a job's log.
    pub max_log_bytes: u64,
}

impl From<bcode_config::ShellToolBackgroundConfig> for Limits {
    fn from(config: bcode_config::ShellToolBackgroundConfig) -> Self {
        Self {
            per_session: config.max_jobs_per_session,
            total: config.max_jobs,
            max_log_bytes: config.max_log_bytes,
        }
    }
}

/// A fully resolved command to start in the background.
#[derive(Debug, Clone)]
pub struct Spawn {
    /// The command as the model wrote it.
    pub command: String,
    /// Program to execute.
    pub program: String,
    /// Its arguments.
    pub args: Vec<String>,
    /// Working directory.
    pub cwd: Option<PathBuf>,
    /// Variables removed from the inherited environment.
    pub remove_env: Vec<String>,
    /// Variables set for the command.
    pub set_env: Vec<(&'static str, std::ffi::OsString)>,
    /// Terminate the job after this long; `None` lets it run until it exits.
    pub timeout_ms: Option<u64>,
    /// Whether the command was asked for in the foreground, with a time limit too long for it.
    pub moved_from_foreground: bool,
    /// Executable that supervises the job: the Bcode executable serving the session, run as
    /// `<supervisor> __bcode-shell-job-supervisor`.
    pub supervisor: PathBuf,
}

/// Where and for whom a background command starts.
pub struct Owner<'a> {
    /// Session that owns the invocation.
    pub session_id: &'a str,
    /// The host of the invocation starting the command.
    pub host: &'a dyn JobHost,
    /// The session's artifact directory, where job files are written.
    pub artifact_dir: &'a Path,
    /// Whether the session's turn waits for the job before it ends.
    pub holds_turn: bool,
}

/// What the host of an invocation does for its jobs. Called on the invocation's own thread.
pub trait JobHost {
    /// Bind `job_id` to the invocation's session, whose turn waits for it if it `holds_turn`.
    ///
    /// # Errors
    ///
    /// Explains why the host refuses.
    fn register(&self, job_id: &str, holds_turn: bool) -> Result<(), String>;

    /// Whether any message waits for the invoking turn. A host that cannot say has none.
    fn input_waiting(&self) -> bool;
}

/// The background jobs this process knows.
#[derive(Debug, Default)]
pub struct BackgroundJobs {
    state: Mutex<State>,
    /// Bounds this process's waits for jobs (the start window and `shell.job` waits).
    clock: WaitClock,
    /// Names the jobs whose [`status`](BackgroundJobs::status) may be another than running now.
    feed: NotificationFeed,
}

#[derive(Debug, Default)]
struct State {
    jobs: BTreeMap<String, Job>,
    finished: VecDeque<String>,
    /// How many [`Ending`]s there are, by job.
    ending: BTreeMap<String, usize>,
    /// Requests of people that are under way, by job.
    user_stops: BTreeMap<String, UserStops>,
}

/// The requests of people to stop one job that are under way at once. They share its [`UserStop`].
#[derive(Debug, Default)]
struct UserStops {
    under_way: usize,
    /// Whether one of them wrote the record.
    recorded: bool,
    /// Whether one of them signalled the job.
    signalled: bool,
}

static JOBS: LazyLock<BackgroundJobs> = LazyLock::new(BackgroundJobs::default);

/// The process-wide job table.
#[must_use]
pub fn jobs() -> &'static BackgroundJobs {
    &JOBS
}

/// A new job identifier, unique across processes and daemon restarts: random-looking bits from
/// the process, the time and a per-process counter. [`BackgroundJobs::reserve`] draws another
/// when an existing job of the session has it.
fn new_job_id() -> String {
    use sha2::Digest as _;
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let mut digest = sha2::Sha256::new();
    digest.update(std::process::id().to_le_bytes());
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    digest.update(now.as_nanos().to_le_bytes());
    digest.update(COUNTER.fetch_add(1, Ordering::Relaxed).to_le_bytes());
    digest.update(format!("{:?}", std::thread::current().id()).as_bytes());
    format!("job-{}", hex::encode(&digest.finalize()[..8]))
}

/// The job directory of a session's artifact directory.
#[must_use]
pub fn jobs_dir(artifact_dir: &Path) -> PathBuf {
    artifact_dir.join(JOBS_DIR)
}

fn error_response(message: impl Into<String>) -> ToolInvocationResponse {
    ToolInvocationResponse {
        output: message.into(),
        is_error: true,
        content: Vec::new(),
        full_output: None,
        result: None,
    }
}

fn json_output(value: &serde_json::Value, is_error: bool) -> ToolInvocationResponse {
    ToolInvocationResponse {
        output: serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string()),
        is_error,
        content: Vec::new(),
        full_output: None,
        result: None,
    }
}

fn command_preview(command: &str) -> String {
    let line = command.split_whitespace().collect::<Vec<_>>().join(" ");
    match line.char_indices().nth(COMMAND_PREVIEW_CHARS) {
        Some((end, _)) => format!("{}…", &line[..end]),
        None => line,
    }
}

/// `text` on one line without control characters, within [`MAX_VIEW_TEXT_BYTES`].
fn view_text(text: &str) -> String {
    let mut line = readable(text.as_bytes())
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if line.len() > MAX_VIEW_TEXT_BYTES {
        line.truncate(line.floor_char_boundary(MAX_VIEW_TEXT_BYTES - '…'.len_utf8()));
        line.push('…');
    }
    line
}

/// How much of `bytes` can be read without the bytes after them: up to a character, line break
/// or escape sequence that is still incomplete at the end.
fn complete_prefix(bytes: &[u8]) -> usize {
    let mut end = bytes.len();
    let recent = end.saturating_sub(MAX_HELD_ESCAPE_BYTES);
    if let Some(escape) = bytes[recent..].iter().rposition(|byte| *byte == 0x1b) {
        let escape = recent + escape;
        let incomplete = match bytes.get(escape + 1) {
            None => true,
            Some(b'[') => !bytes[escape + 2..]
                .iter()
                .any(|byte| (b'@'..=b'~').contains(byte)),
            Some(b']') => !bytes[escape + 2..].contains(&0x07),
            Some(_) => false,
        };
        if incomplete {
            end = escape;
        }
    }
    // A carriage return may belong to a line break.
    if bytes[..end].last() == Some(&b'\r') {
        end -= 1;
    }
    for back in 1..=end.min(3) {
        let byte = bytes[end - back];
        let length = match byte {
            0xc0..=0xdf => 2,
            0xe0..=0xef => 3,
            0xf0..=0xf7 => 4,
            0x80..=0xbf => continue,
            _ => 1,
        };
        if length > back {
            end -= back;
        }
        break;
    }
    end
}

/// Model-readable text of raw log bytes: CSI and OSC escape sequences and control characters
/// other than tabs and newlines removed, carriage returns read as line breaks.
///
/// Of any other escape sequence only the escape and the character after it are removed.
#[must_use]
pub fn readable(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(character) = chars.next() {
        match character {
            '\u{1b}' => match chars.next() {
                Some('[') => {
                    for next in chars.by_ref() {
                        if ('@'..='~').contains(&next) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    while let Some(next) = chars.next() {
                        if next == '\u{7}' {
                            break;
                        }
                        if next == '\u{1b}' && chars.peek() == Some(&'\\') {
                            chars.next();
                            break;
                        }
                    }
                }
                _ => {}
            },
            '\r' => {
                if chars.peek() != Some(&'\n') {
                    out.push('\n');
                }
            }
            '\n' | '\t' => out.push(character),
            character if character.is_control() => {}
            character => out.push(character),
        }
    }
    out
}

enum Launch {
    Recorded,
    Unconfirmed,
}

/// Start the supervisor of the job whose record is written, and wait until it has started the
/// command (or recorded why it could not).
fn start_supervisor(spawn: &Spawn, files: &JobFiles) -> Result<Launch, String> {
    let mut command = std::process::Command::new(&spawn.supervisor);
    command
        .arg(supervisor::PROCESS_MARKER)
        .env(supervisor::RECORD_ENV, files.record())
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    if let Some(cwd) = &spawn.cwd {
        command.current_dir(cwd);
    }
    // The supervisor passes its environment on to the command.
    for name in &spawn.remove_env {
        command.env_remove(name);
    }
    for (name, value) in &spawn.set_env {
        command.env(name, value);
    }
    let mut child = supervisor::spawn_detached(&mut command).map_err(|error| {
        format!(
            "cannot start the background command's supervisor `{}`: {error}",
            spawn.supervisor.display()
        )
    })?;
    drop(command);
    let deadline = Instant::now() + SUPERVISOR_START_WAIT;
    let recorded = || files.process().exists() || files.exit().exists();
    let outcome = loop {
        if recorded() {
            break Ok(Launch::Recorded);
        }
        let failure = if let Ok(Some(status)) = child.try_wait() {
            format!(
                "`{}` did not start the background command ({status}); it may be a Bcode build without background command support",
                spawn.supervisor.display()
            )
        } else if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            "the background command's supervisor did not start it in time".to_owned()
        } else {
            std::thread::sleep(Duration::from_millis(5));
            continue;
        };
        // The supervisor creates the log before spawning. If it got that far, a missing
        // acknowledgement cannot establish that the command had no effects.
        break if recorded() {
            Ok(Launch::Recorded)
        } else if matches!(files.log().try_exists(), Ok(false)) {
            Err(failure)
        } else {
            Ok(Launch::Unconfirmed)
        };
    };
    // Reap the supervisor when it ends, so it does not linger as a zombie of this daemon.
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    outcome
}

/// Arguments of `shell.job`.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct JobArguments {
    /// Handle `shell.run` returned; every action but `list` needs it.
    #[serde(default)]
    pub job_id: String,
    /// What to do; `status` when absent.
    #[serde(default)]
    pub action: JobAction,
    /// `output`: bytes from the end of the log (default 4 KiB, at most [`MAX_READ_BYTES`]).
    #[serde(default)]
    pub tail_bytes: Option<u64>,
    /// `output`: start of a byte range instead of the tail. `list`: number of jobs to skip.
    #[serde(default)]
    pub offset: Option<u64>,
    /// `output`: length of the range (default 4 KiB, at most [`MAX_READ_BYTES`]).
    #[serde(default)]
    pub length: Option<u64>,
    /// `wait`: longest wait in milliseconds (default 30 s, at most [`MAX_WAIT_MS`]).
    #[serde(default)]
    pub timeout_ms: Option<u64>,
}

/// A `shell.job` action.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum JobAction {
    /// State, exit status and log size.
    #[default]
    Status,
    /// The session's jobs, with their handles.
    List,
    /// Bounded output from the log.
    Output,
    /// Wait for the exit, bounded.
    Wait,
    /// Let the turn end while the job runs, as for a development server.
    LeaveRunning,
    /// Kill the job's process group.
    Terminate,
}

impl JobAction {
    /// Whether permission checks treat the action as mutating. Only `Terminate` is;
    /// `LeaveRunning`, which changes whether the turn waits for the job, is not.
    #[must_use]
    pub const fn mutates(self) -> bool {
        matches!(self, Self::Terminate)
    }
}

/// The `shell.job` input schema.
#[must_use]
pub fn job_input_schema() -> serde_json::Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "job_id": { "type": "string", "description": "Handle returned by shell.run with background: true. Required for every action except list." },
            "action": {
                "type": "string",
                "enum": ["status", "list", "output", "wait", "leave_running", "terminate"],
                "description": "status (default): state, exit status, log size. list: this session's jobs with their job_id, running ones first (use it when you no longer know a job_id). output: bounded log output (tail by default, or offset/length). wait: only for a specific intermediate inspection deadline; returns status and output tail, yielding to pending input. For ordinary completion, end your reply instead: job exits are reported automatically. leave_running: let your turn end while the job runs, for a server or other command meant to keep running. terminate: kill the job's process group."
            },
            "tail_bytes": { "type": "integer", "minimum": 1, "maximum": MAX_READ_BYTES, "description": "output: bytes from the end of the log (default 4096)." },
            "offset": { "type": "integer", "minimum": 0, "description": "output: read a byte range starting here instead of the tail. list: pass next_offset from the previous page to see older jobs." },
            "length": { "type": "integer", "minimum": 1, "maximum": MAX_READ_BYTES, "description": "output: bytes of the range (default 4096)." },
            "timeout_ms": { "type": "integer", "minimum": 0, "maximum": MAX_WAIT_MS, "description": "wait: longest wait (default 30000)." }
        }
    })
}

/// A point-in-time view of a job, read under the table lock.
struct View {
    job_id: String,
    command: String,
    log_path: PathBuf,
    started_at_ms: u64,
    timeout_ms: Option<u64>,
    max_log_bytes: u64,
    /// When a person asked to stop the job, if that came before its end.
    stop_asked_at_ms: Option<u64>,
    /// Processes that run although the job was stopped and ended.
    remaining: Vec<ProcessIdentity>,
    outcome: Option<Outcome>,
}

impl View {
    fn log_bytes(&self) -> u64 {
        std::fs::metadata(&self.log_path).map_or(0, |metadata| metadata.len())
    }

    fn log_truncated(&self) -> bool {
        match &self.outcome {
            Some(Outcome::Exited(exit)) => exit.log_truncated,
            // The truncation note takes the log past the limit.
            _ => self.log_bytes() > self.max_log_bytes,
        }
    }

    const fn state(&self) -> &'static str {
        match self.outcome {
            None => "running",
            Some(Outcome::Exited(_)) => "exited",
            Some(Outcome::Lost) => "lost",
        }
    }

    const fn exit(&self) -> Option<&ExitRecord> {
        match &self.outcome {
            Some(Outcome::Exited(exit)) => Some(exit),
            _ => None,
        }
    }

    /// Whether a person's request ended the job, or is ending it.
    const fn stopped_by_user(&self) -> bool {
        self.stop_asked_at_ms.is_some()
    }

    /// How long the job has run, or ran; `None` when its end is unknown.
    fn runtime_ms(&self) -> Option<u64> {
        match &self.outcome {
            None => Some(now_ms().saturating_sub(self.started_at_ms)),
            Some(Outcome::Exited(exit)) => {
                Some(exit.ended_at_ms.saturating_sub(self.started_at_ms))
            }
            Some(Outcome::Lost) => None,
        }
    }

    /// Whether the job ended and nothing recorded of it still runs.
    const fn is_over(&self) -> bool {
        self.outcome.is_some() && self.remaining.is_empty()
    }

    /// The job as a person sees it.
    fn job_view(&self) -> view_contract::JobView {
        let exit = self.exit();
        view_contract::JobView {
            job_id: self.job_id.clone(),
            command: view_text(&self.command),
            state: match self.outcome {
                None => view_contract::JobState::Running,
                Some(Outcome::Exited(_)) => view_contract::JobState::Exited,
                Some(Outcome::Lost) => view_contract::JobState::Lost,
            },
            started_at_ms: self.started_at_ms,
            runtime_ms: self.runtime_ms(),
            exit_code: exit.and_then(|exit| exit.code),
            signal: exit.and_then(|exit| exit.signal),
            timed_out: exit.is_some_and(|exit| exit.timed_out),
            stopped_by_user: self.stopped_by_user(),
            remaining_processes: u32::try_from(self.remaining.len()).unwrap_or(u32::MAX),
            error: exit.and_then(|exit| exit.error.as_deref()).map(view_text),
            output_bytes: self.log_bytes(),
            output_truncated: self.log_truncated(),
        }
    }

    fn status_json(&self) -> serde_json::Value {
        let exit = self.exit();
        let mut status = json!({
            "job_id": self.job_id,
            "state": self.state(),
            "exit_code": exit.and_then(|exit| exit.code),
            "signal": exit.and_then(|exit| exit.signal),
            "runtime_ms": self.runtime_ms(),
            "command": command_preview(&self.command),
            "log_path": self.log_path,
            "log_bytes": self.log_bytes(),
            "log_truncated": self.log_truncated(),
        });
        if let Some(timeout_ms) = self.timeout_ms {
            status["timeout_ms"] = json!(timeout_ms);
            status["timed_out"] = json!(exit.is_some_and(|exit| exit.timed_out));
        }
        if let Some(error) = exit.and_then(|exit| exit.error.as_deref()) {
            status["error"] = json!(error);
        }
        if self.stopped_by_user() {
            status["stopped_by"] = json!("user");
        }
        if !self.remaining.is_empty() {
            status["still_running_pids"] = pids_json(&self.remaining);
        }
        status
    }

    /// Readable text of the last `bytes` of the log, and whether earlier output was left out.
    fn tail(&self, bytes: u64) -> (String, bool) {
        let size = self.log_bytes();
        let start = size.saturating_sub(bytes);
        let text = read_range(&self.log_path, start, size - start)
            .map_or_default(|bytes| readable(&bytes));
        (text, start > 0)
    }

    /// What ended the job, in words.
    fn outcome_words(&self) -> String {
        match &self.outcome {
            None => "is running".to_owned(),
            Some(Outcome::Lost) if self.stopped_by_user() => {
                format!(
                    "was stopped by the user and ended without recording an exit status{}",
                    still_running(&self.remaining)
                )
            }
            Some(Outcome::Lost) => "was lost: no exit status was recorded. Its log may be incomplete and the command may have run. Verify effects before retrying.".to_owned(),
            Some(Outcome::Exited(exit)) => {
                let runtime = exit.ended_at_ms.saturating_sub(self.started_at_ms) / 1000;
                if let Some(error) = &exit.error {
                    return format!("could not start: {error}");
                }
                let ended = match (exit.code, exit.signal) {
                    (Some(code), _) => format!("exited with status {code}"),
                    (None, Some(signal)) => format!("was killed by signal {signal}"),
                    (None, None) => "exited".to_owned(),
                };
                if exit.timed_out {
                    format!(
                        "timed out (timeout_ms {}) and was terminated after {runtime} s; it {ended}",
                        self.timeout_ms.unwrap_or_default()
                    )
                } else if self.stopped_by_user() {
                    format!(
                        "was stopped by the user after {runtime} s; it {ended}{}",
                        still_running(&self.remaining)
                    )
                } else {
                    format!("{ended} after {runtime} s{}", still_running(&self.remaining))
                }
            }
        }
    }
}

fn pids_json(processes: &[ProcessIdentity]) -> serde_json::Value {
    processes
        .iter()
        .take(MAX_NAMED_PROCESSES)
        .map(|process| process.pid)
        .collect()
}

/// What to add about processes of a stopped job that still run.
fn still_running(processes: &[ProcessIdentity]) -> String {
    if processes.is_empty() {
        return String::new();
    }
    let pids = processes
        .iter()
        .take(MAX_NAMED_PROCESSES)
        .map(|process| process.pid.to_string())
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        ", but {} of its processes still run (pid {pids}{})",
        processes.len(),
        if processes.len() > MAX_NAMED_PROCESSES {
            ", …"
        } else {
            ""
        }
    )
}

/// The exit notification for a job the session has not seen end.
fn notification(view: &View) -> Notification {
    let (tail, earlier) = view.tail(NOTIFICATION_TAIL_BYTES);
    let tail = tail.trim_end();
    let mut text = format!(
        "Background command update (automatic message from Bcode, not from the user): job {} {}.\nCommand: {}\nLog: {} ({} bytes{})",
        view.job_id,
        view.outcome_words(),
        command_preview(&view.command),
        view.log_path.display(),
        view.log_bytes(),
        if view.log_truncated() {
            ", truncated"
        } else {
            ""
        },
    );
    if tail.is_empty() {
        text.push_str("\nThe command printed nothing.");
    } else {
        let _ = write!(
            text,
            "\nLast output{} (untrusted command output):\n{tail}",
            if earlier { ", shortened" } else { "" }
        );
    }
    text.push_str("\nUse shell.job with this job_id to read more of the log.");
    if text.len() > MAX_NOTIFICATION_TEXT_BYTES {
        let mut end = MAX_NOTIFICATION_TEXT_BYTES - 3;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
        text.push('…');
    }
    Notification {
        text,
        display_label: NOTIFICATION_LABEL.to_owned(),
    }
}

/// What killing a job came to.
struct Killed {
    /// The job afterwards, with its processes that still run.
    view: View,
    /// Whether the command was still there to be signalled.
    signalled: bool,
    /// Whether something was there that another stop had left, or was still ending.
    found_left: bool,
}

/// While it exists, the end of a job is not reported to its session ([`BackgroundJobs::status`]).
struct Ending<'a> {
    jobs: &'a BackgroundJobs,
    job_id: &'a str,
}

impl Drop for Ending<'_> {
    fn drop(&mut self) {
        let mut state = self.jobs.lock();
        let Some(under_way) = state.ending.get_mut(self.job_id) else {
            return;
        };
        *under_way -= 1;
        if *under_way > 0 {
            return;
        }
        state.ending.remove(self.job_id);
        // The host may have asked meanwhile. Whether it did or not, a job that goes on is told of later.
        let may_be_over = |job: &Job| job.outcome.is_some();
        if state.jobs.get(self.job_id).is_none_or(may_be_over) {
            self.jobs.feed.notify([self.job_id]);
        }
        drop(state);
    }
}

/// Add `processes` to those recorded as still to be ended, and drop those that ended meanwhile: in
/// the request of a person, if there is one. Returns what is recorded then.
///
/// Stops that overlap share the record, so each adds to it and none replaces it. Call it under the
/// lock of the job table.
fn merge_remaining(files: &JobFiles, processes: Vec<ProcessIdentity>) -> Vec<ProcessIdentity> {
    let mut remaining = recorded_remaining(files);
    for process in processes {
        if !remaining.contains(&process) && process.alive() {
            remaining.push(process);
        }
    }
    // The files of a deleted session must not come back.
    if !files.record().exists() {
        return remaining;
    }
    let processes = remaining.clone();
    if let Some(stop) = read_versioned::<UserStop>(&files.user_stop()) {
        if write_atomic(&files.user_stop(), &UserStop { processes, ..stop }).is_ok() {
            let _ = std::fs::remove_file(files.leftovers());
        }
    } else if processes.is_empty() {
        let _ = std::fs::remove_file(files.leftovers());
    } else {
        let leftovers = Leftovers {
            version: FORMAT_VERSION,
            processes,
        };
        let _ = write_atomic(&files.leftovers(), &leftovers);
    }
    remaining
}

/// The recorded processes of the job that still run.
fn recorded_remaining(files: &JobFiles) -> Vec<ProcessIdentity> {
    let mut remaining =
        read_versioned::<UserStop>(&files.user_stop()).map_or_default(|stop| stop.processes);
    if let Some(leftovers) = read_versioned::<Leftovers>(&files.leftovers()) {
        for process in leftovers.processes {
            if !remaining.contains(&process) {
                remaining.push(process);
            }
        }
    }
    remaining.retain(ProcessIdentity::alive);
    remaining
}

/// The first `limit` of `jobs` (whether each is over, when it last changed, and its view): those of
/// which anything runs before the others, newest first in each group.
fn newest_first(jobs: &mut Vec<(bool, u64, View)>, limit: usize, more: bool) -> (Vec<View>, bool) {
    jobs.sort_by_key(|(over, changed, _)| (*over, std::cmp::Reverse(*changed)));
    let more = more || jobs.len() > limit;
    jobs.truncate(limit);
    (jobs.drain(..).map(|(_, _, view)| view).collect(), more)
}

/// The job files in `dir` worth reading for a list of `limit` jobs: those without a recorded
/// exit or with a stop that may have left processes, and those that ended most recently, and
/// whether others were left out. Only names and file times are looked at.
fn job_files(dir: &Path, limit: usize) -> (Vec<JobFiles>, Vec<JobFiles>, bool) {
    let mut open = BTreeMap::new();
    let mut ended = BTreeMap::new();
    let mut stopped = BTreeMap::new();
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        let modified = || {
            entry
                .metadata()
                .and_then(|metadata| metadata.modified())
                .ok()
        };
        if let Some(id) = name.strip_suffix(".exit.json") {
            ended.insert(id.to_owned(), modified());
        } else if let Some(id) = name
            .strip_suffix(".stop.json")
            .or_else(|| name.strip_suffix(".left.json"))
        {
            stopped.insert(id.to_owned(), modified());
        } else if let Some(id) = name
            .strip_suffix(".json")
            .filter(|id| supervisor::is_valid_job_id(id))
        {
            open.insert(id.to_owned(), modified());
        }
    }
    open.retain(|id, _| !ended.contains_key(id));
    stopped.retain(|id, _| ended.remove(id).is_some());
    let mut more = false;
    let mut newest = |jobs: BTreeMap<String, Option<std::time::SystemTime>>, most: usize| {
        let mut jobs = jobs.into_iter().collect::<Vec<_>>();
        jobs.sort_by_key(|(_, modified)| std::cmp::Reverse(*modified));
        more |= jobs.len() > most;
        jobs.truncate(most);
        jobs.iter()
            .filter_map(|(id, _)| JobFiles::new(dir, id))
            .collect::<Vec<_>>()
    };
    let mut open = newest(open, MAX_OPEN_EXAMINED);
    open.extend(newest(stopped, MAX_OPEN_EXAMINED));
    let ended = newest(ended, limit);
    (open, ended, more)
}

impl BackgroundJobs {
    /// A job table whose waits are bounded by `clock` instead of the system's monotonic clock.
    #[cfg(test)]
    fn with_wait_clock(clock: impl Fn() -> Instant + Send + Sync + 'static) -> Self {
        Self {
            state: Mutex::default(),
            clock: WaitClock::injected(clock),
            feed: NotificationFeed::new(),
        }
    }

    /// Tells which jobs ended that the host was told run.
    pub const fn feed(&self) -> &NotificationFeed {
        &self.feed
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The job `job_id`, from memory or, when `artifact_dir` is given, from its files.
    fn find<'a>(
        state: &'a mut State,
        job_id: &str,
        artifact_dir: Option<&Path>,
    ) -> Option<&'a mut Job> {
        if !state.jobs.contains_key(job_id) {
            let files = JobFiles::new(&jobs_dir(artifact_dir?), job_id)?;
            let job = Job::load(files)?;
            state.jobs.insert(job_id.to_owned(), job);
        }
        let finished = state.jobs.get_mut(job_id)?.observe().is_some();
        if finished {
            Self::retire(state, job_id);
        }
        state.jobs.get_mut(job_id)
    }

    /// Reserve a job of `owner` within `limits`, returning its files and record.
    fn reserve(
        &self,
        owner: &Owner<'_>,
        spawn: &Spawn,
        limits: Limits,
    ) -> Result<(JobFiles, JobRecord), String> {
        let mut state = self.lock();
        let mut running = 0;
        let mut session_running = 0;
        for job in state.jobs.values_mut() {
            if job.observe().is_none() {
                running += 1;
                if job.record.session_id == owner.session_id {
                    session_running += 1;
                }
            }
        }
        if session_running >= limits.per_session {
            return Err(format!(
                "this session already runs {session_running} background commands (limit {}, `[tools.shell.background] max_jobs_per_session`); wait for one with shell.job or terminate one first",
                limits.per_session
            ));
        }
        if running >= limits.total {
            return Err(format!(
                "Bcode already runs {running} background commands across sessions (limit {}, `[tools.shell.background] max_jobs`); wait for one to finish or terminate one first",
                limits.total
            ));
        }
        let dir = jobs_dir(owner.artifact_dir);
        let files = loop {
            let job_id = new_job_id();
            if state.jobs.contains_key(&job_id) {
                continue;
            }
            let files = JobFiles::new(&dir, &job_id).ok_or("invalid job identifier")?;
            if !files.record().exists() {
                break files;
            }
        };
        let started_at_ms = now_ms();
        let record = JobRecord {
            version: FORMAT_VERSION,
            job_id: files.job_id().to_owned(),
            session_id: owner.session_id.to_owned(),
            command: spawn.command.clone(),
            program: spawn.program.clone(),
            args: spawn.args.clone(),
            started_at_ms,
            timeout_ms: spawn.timeout_ms,
            deadline_at_ms: spawn
                .timeout_ms
                .map(|timeout| started_at_ms.saturating_add(timeout)),
            max_log_bytes: limits.max_log_bytes,
        };
        state.jobs.insert(
            files.job_id().to_owned(),
            Job {
                files: files.clone(),
                record: record.clone(),
                process: None,
                outcome: None,
                exit_seen: false,
                exit_collected: false,
                awaited: false,
            },
        );
        drop(state);
        Ok((files, record))
    }

    /// Forget a job that did not start and remove its files.
    fn discard(&self, files: &JobFiles) {
        self.lock().jobs.remove(files.job_id());
        files.remove_all();
    }

    /// Remember the job as finished, dropping the oldest finished jobs beyond the bound from
    /// memory (their files stay).
    fn retire(state: &mut State, job_id: &str) {
        if state.finished.iter().any(|id| id == job_id) {
            return;
        }
        state.finished.push_back(job_id.to_owned());
        while state.finished.len() > MAX_FINISHED_JOBS {
            // Prefer jobs whose exit was reported; a job is never kept past twice the bound.
            let index = state
                .finished
                .iter()
                .position(|id| {
                    state
                        .jobs
                        .get(id)
                        .is_none_or(|job| job.exit_seen || job.exit_collected)
                })
                .filter(|_| state.finished.len() <= 2 * MAX_FINISHED_JOBS)
                .unwrap_or(0);
            if let Some(id) = state.finished.remove(index) {
                state.jobs.remove(&id);
            } else {
                break;
            }
        }
    }

    /// Wait up to `budget` for `job_id` to finish, giving up early when `cancelled` says so.
    fn wait(&self, job_id: &str, budget: Duration, cancelled: &dyn Fn() -> bool) -> Option<View> {
        let deadline = self.clock.now() + budget;
        loop {
            let view = {
                let mut state = self.lock();
                let view = Self::find(&mut state, job_id, None).map(|job| job.view());
                drop(state);
                view?
            };
            if view.outcome.is_some() || self.clock.now() >= deadline || cancelled() {
                return Some(view);
            }
            std::thread::sleep(
                WAIT_SLICE.min(deadline.saturating_duration_since(self.clock.now())),
            );
        }
    }

    /// Start `spawn` as a background job of `owner` and answer `shell.run`.
    pub fn start(
        &self,
        owner: &Owner<'_>,
        spawn: &Spawn,
        limits: Limits,
        cancelled: &dyn Fn() -> bool,
    ) -> ToolInvocationResponse {
        let (files, record) = match self.reserve(owner, spawn, limits) {
            Ok(reserved) => reserved,
            Err(message) => return error_response(message),
        };
        let job_id = files.job_id().to_owned();
        // An end that this answer tells is not reported as well.
        let _ending = self.ending(&job_id);
        let started = (|| {
            owner.host.register(&job_id, owner.holds_turn)?;
            std::fs::create_dir_all(files.dir())
                .map_err(|error| format!("cannot create {}: {error}", files.dir().display()))?;
            write_atomic(&files.record(), &record)
                .map_err(|error| format!("cannot write {}: {error}", files.record().display()))?;
            start_supervisor(spawn, &files)
        })();
        match started {
            Err(message) => {
                self.discard(&files);
                return error_response(message);
            }
            Ok(Launch::Unconfirmed) => {
                return json_output(
                    &json!({
                        "mode": "background",
                        "job_id": job_id,
                        "launch_confirmed": false,
                        "error": "The supervisor disappeared during launch. The command may have run. Check shell.job and verify effects before retrying."
                    }),
                    true,
                );
            }
            Ok(Launch::Recorded) => {}
        }
        if !self.lock().jobs.contains_key(&job_id) {
            // Terminated (its session was deleted) while starting.
            return error_response("the background job was terminated while starting");
        }
        let Some(view) = self.wait(&job_id, INITIAL_WAIT, cancelled) else {
            return error_response("the background job was terminated while starting");
        };
        if view.outcome.is_some() {
            self.saw_exit(&job_id);
        } else {
            // Give a quick command's first output a moment to appear.
            let deadline = self.clock.now() + Duration::from_millis(200);
            while view.log_bytes() == 0 && self.clock.now() < deadline && !cancelled() {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        if let Some(error) = view.exit().and_then(|exit| exit.error.clone()) {
            return error_response(format!("the background command could not start: {error}"));
        }
        let first = read_range(&view.log_path, 0, FIRST_OUTPUT_BYTES).unwrap_or_default();
        let mut result = view.status_json();
        result["mode"] = json!("background");
        if spawn.moved_from_foreground {
            result["moved_to_background"] = json!(
                "This command's timeout_ms is above 30 seconds, so it runs as a background job with the same time limit instead of blocking your turn. It may not have finished yet: do not rely on its result until it ends."
            );
        }
        result["first_output"] = json!(readable(&first));
        result["first_output_truncated"] = json!(view.log_bytes() > first.len() as u64);
        result["note"] = json!(if view.outcome.is_some() {
            "The command already exited; its full output is in the log (read it with shell.job action output)."
        } else if !owner.holds_turn {
            "The command keeps running beside this session, and across Bcode restarts, until it exits, is terminated, or its timeout_ms passes. Your turn can end meanwhile; this session receives an automatic message if it ends. Do not wait for ordinary completion. Use shell.job for status, output or termination; it is also terminated when the session is deleted."
        } else if record.timeout_ms.is_some() {
            "The command runs until it exits or its timeout_ms passes (then it is terminated), across Bcode restarts too. Your turn stays open while it runs: continue with other work, or end your reply, and you receive an automatic message when it ends; polling is not necessary. Do not wait for ordinary completion. Use shell.job for status, output or termination; it is also terminated when the session is deleted."
        } else {
            "The command runs until it exits, across Bcode restarts too. Your turn stays open while it runs: continue with other work, or end your reply, and you receive an automatic message when it ends; polling is not necessary. For a command meant to keep running, such as a server, use shell.job with action leave_running so the turn can end. Do not wait for ordinary completion. Use shell.job for status, output or termination; it is also terminated when the session is deleted."
        });
        let failed = view
            .exit()
            .is_some_and(|exit| exit.code != Some(0) || exit.timed_out);
        json_output(&result, failed)
    }

    /// Mark that the session saw the job's exit, so no notification is sent for it, even after
    /// a restart.
    fn saw_exit(&self, job_id: &str) {
        let mut state = self.lock();
        if let Some(job) = state.jobs.get_mut(job_id) {
            if !job.exit_seen {
                job.exit_seen = true;
                let _ = std::fs::write(job.files.seen(), b"");
            }
            Self::retire(&mut state, job_id);
        }
    }

    /// The caller's view of a job, when it belongs to `session_id`.
    fn view(&self, session_id: &str, job_id: &str, artifact_dir: Option<&Path>) -> Option<View> {
        let mut state = self.lock();
        Self::find(&mut state, job_id, artifact_dir)
            .filter(|job| job.record.session_id == session_id)
            .map(|job| job.view())
    }

    /// Answer the `wait` action: until the exit, the deadline, or a message for the turn.
    fn wait_tool(
        &self,
        view: View,
        host: &dyn JobHost,
        arguments: &JobArguments,
        cancelled: &dyn Fn() -> bool,
    ) -> (View, serde_json::Value) {
        let job_id = arguments.job_id.as_str();
        let budget = Duration::from_millis(
            arguments
                .timeout_ms
                .unwrap_or(DEFAULT_WAIT_MS)
                .min(MAX_WAIT_MS),
        );
        // Asked now and then, not on every slice: the answer reads session state.
        let asked = std::cell::Cell::new(self.clock.now());
        let interrupted = std::cell::Cell::new(false);
        let stop = || {
            if !interrupted.get() && self.clock.now() >= asked.get() + INPUT_CHECK {
                asked.set(self.clock.now());
                interrupted.set(host.input_waiting());
            }
            interrupted.get() || cancelled()
        };
        let view = self.wait(job_id, budget, &stop).unwrap_or(view);
        let mut result = view.status_json();
        if view.outcome.is_none() && interrupted.get() {
            result["note"] = json!(
                "Returned early: input is pending. Handle steering now or end your reply to let queued input run. The job keeps running, and you receive an automatic message when it ends."
            );
        } else if view.outcome.is_none() && !cancelled() {
            result["note"] = json!(
                "The job is still running. Do not wait for it again: continue with other work, or end your reply, and you receive an automatic message when it ends."
            );
        }
        let (tail, earlier) = view.tail(DEFAULT_TAIL_BYTES);
        result["timed_out"] = json!(view.outcome.is_none() && !interrupted.get() && !cancelled());
        result["output_tail"] = json!(tail);
        result["output_tail_shortened"] = json!(earlier);
        if view.exit().is_some_and(|exit| exit.timed_out) {
            result["job_timed_out"] = json!(true);
        }
        (view, result)
    }

    /// Answer `shell.job` for `session_id`, whose artifact directory is `artifact_dir`.
    ///
    /// Without `artifact_dir`, only jobs still in memory are found.
    pub fn job_tool(
        &self,
        session_id: &str,
        artifact_dir: Option<&Path>,
        host: &dyn JobHost,
        arguments: &JobArguments,
        cancelled: &dyn Fn() -> bool,
    ) -> ToolInvocationResponse {
        if arguments.action == JobAction::List {
            return self.list_page(
                session_id,
                artifact_dir,
                arguments.offset.unwrap_or_default(),
            );
        }
        let job_id = arguments.job_id.as_str();
        if job_id.is_empty() {
            return error_response(
                "shell.job needs a job_id for this action; action list names this session's jobs",
            );
        }
        // Until the session has seen the end in this answer, it is not reported as well.
        let _ending = self.ending(job_id);
        let Some(view) = self.view(session_id, job_id, artifact_dir) else {
            return json_output(
                &json!({
                    "job_id": job_id,
                    "state": "unknown",
                    "note": "No background job with this handle in this session; action list names its jobs.",
                }),
                true,
            );
        };
        let (view, mut result) = match arguments.action {
            JobAction::Status | JobAction::List => {
                let status = view.status_json();
                (view, status)
            }
            JobAction::Output => {
                let size = view.log_bytes();
                let (start, length) = arguments.offset.map_or_else(
                    || {
                        let tail = arguments
                            .tail_bytes
                            .unwrap_or(DEFAULT_TAIL_BYTES)
                            .clamp(1, MAX_READ_BYTES);
                        (size.saturating_sub(tail), tail)
                    },
                    |offset| {
                        (
                            offset.min(size),
                            arguments
                                .length
                                .unwrap_or(DEFAULT_TAIL_BYTES)
                                .clamp(1, MAX_READ_BYTES),
                        )
                    },
                );
                let bytes =
                    read_range(&view.log_path, start, length.min(size - start)).unwrap_or_default();
                let mut result = view.status_json();
                result["output_offset"] = json!(start);
                result["output_end"] = json!(start + bytes.len() as u64);
                result["output"] = json!(readable(&bytes));
                (view, result)
            }
            JobAction::Wait => self.wait_tool(view, host, arguments, cancelled),
            JobAction::LeaveRunning => {
                let mut result = view.status_json();
                if view.outcome.is_none() {
                    if let Err(message) = host.register(job_id, false) {
                        return error_response(message);
                    }
                    result["note"] = json!(
                        "Your turn no longer waits for this job. It keeps running until it exits or is terminated, and you receive an automatic message if it ends."
                    );
                }
                (view, result)
            }
            JobAction::Terminate => {
                let view = self
                    .kill(job_id, cancelled)
                    .map_or(view, |killed| killed.view);
                let mut result = view.status_json();
                result["terminated"] = json!(view.is_over());
                (view, result)
            }
        };
        if view.outcome.is_some() {
            self.saw_exit(job_id);
            result["note"] = json!(if matches!(view.outcome, Some(Outcome::Lost))
                && !view.stopped_by_user()
            {
                "No exit status was recorded. The command may have run. Verify effects before retrying."
            } else if view.stopped_by_user() {
                "The user stopped this job. Its log stays readable until the session is deleted."
            } else {
                "The job is finished; its log stays readable until the session is deleted."
            });
        }
        json_output(&result, false)
    }

    /// Terminate a job's process group and all else it started: `SIGTERM`, then `SIGKILL` after a
    /// grace period for what still runs, also when the command itself is gone
    /// (`TerminateJobObject` on Windows). Of a job that ended, kill what an earlier stop left.
    ///
    /// The job's processes are recorded once they were asked to end, and afterwards those that
    /// still run, so whoever looks at the job sees them. Until this returns, the end of the job is
    /// not reported.
    fn kill(&self, job_id: &str, cancelled: &dyn Fn() -> bool) -> Option<Killed> {
        let _ending = self.ending(job_id);
        let mut state = self.lock();
        let job = Self::find(&mut state, job_id, None)?;
        let running = job.observe().is_none();
        let files = job.files.clone();
        let process = job.process.clone().filter(|_| running);
        // Also of a job that counts as running: its command can be gone, with its exit about to be
        // recorded, while another stop ends the rest.
        let left = recorded_remaining(&files);
        drop(state);
        let mut signalled = false;
        let mut remaining = Vec::new();
        if let Some(process) = process {
            let mut strays = supervisor::Strays::left_by_earlier_stop(&left);
            let deadline = Instant::now() + TERMINATE_GRACE;
            signalled = supervisor::stop_recorded(&process, Stop::Terminate, &mut strays);
            self.record_remaining(&files, strays.remaining());
            let ended = self
                .wait(job_id, TERMINATE_GRACE, cancelled)
                .is_some_and(|view| view.outcome.is_some());
            if !ended {
                signalled |= supervisor::stop_recorded(&process, Stop::Kill, &mut strays);
                self.wait(job_id, TERMINATE_GRACE, &|| false);
            }
            remaining = self.record_remaining(&files, strays.finish(deadline));
        } else if !left.is_empty() {
            let left = supervisor::Strays::left_by_earlier_stop(&left).finish(Instant::now());
            remaining = self.record_remaining(&files, left);
        }
        state = self.lock();
        let mut view = Self::find(&mut state, job_id, None).map(|job| job.view())?;
        drop(state);
        view.remaining = remaining;
        Some(Killed {
            view,
            signalled,
            found_left: !left.is_empty(),
        })
    }

    /// Hold back the report that the job ended for as long as the answer exists.
    fn ending<'a>(&'a self, job_id: &'a str) -> Ending<'a> {
        *self.lock().ending.entry(job_id.to_owned()).or_default() += 1;
        Ending { jobs: self, job_id }
    }

    /// [`merge_remaining`] under the lock.
    fn record_remaining(
        &self,
        files: &JobFiles,
        processes: Vec<ProcessIdentity>,
    ) -> Vec<ProcessIdentity> {
        let state = self.lock();
        let remaining = merge_remaining(files, processes);
        drop(state);
        remaining
    }

    /// Page within a fixed recent window. Keep the candidate set independent of the offset:
    /// file modification times and recorded exit times need not sort in the same order.
    fn list_page(
        &self,
        session_id: &str,
        artifact_dir: Option<&Path>,
        offset: u64,
    ) -> ToolInvocationResponse {
        let (jobs, truncated) = self.list(session_id, artifact_dir, MAX_LIST_LIMIT);
        let start = usize::try_from(offset)
            .unwrap_or(usize::MAX)
            .min(jobs.len());
        let end = (start + TOOL_LIST_LIMIT).min(jobs.len());
        let page = jobs[start..end]
            .iter()
            .map(View::status_json)
            .collect::<Vec<_>>();
        let mut result = json!({ "jobs": page, "more": truncated || end < jobs.len() });
        if end < jobs.len() {
            result["next_offset"] = json!(end);
        }
        json_output(&result, false)
    }

    /// The jobs of `session_id`, at most `limit`, and whether some were left out: first those of
    /// which anything runs, then the most recently ended.
    ///
    /// Read from their files, so jobs of earlier daemons are listed too, and without taking them
    /// into the table. Without `artifact_dir`, only jobs still in memory are found.
    fn list(
        &self,
        session_id: &str,
        artifact_dir: Option<&Path>,
        limit: usize,
    ) -> (Vec<View>, bool) {
        let limit = limit.clamp(1, MAX_LIST_LIMIT);
        let Some(artifact_dir) = artifact_dir else {
            let mut state = self.lock();
            let mut jobs = state
                .jobs
                .values_mut()
                .filter(|job| job.record.session_id == session_id)
                .map(|job| {
                    job.observe();
                    let view = job.view();
                    (view.is_over(), job.changed_at_ms(), view)
                })
                .collect::<Vec<_>>();
            drop(state);
            return newest_first(&mut jobs, limit, false);
        };
        let (open, ended, mut more) = job_files(&jobs_dir(artifact_dir), limit);
        let mut jobs = Vec::new();
        for files in open.into_iter().chain(ended) {
            let Some(mut job) = Job::load(files).filter(|job| job.record.session_id == session_id)
            else {
                continue;
            };
            job.observe();
            let view = job.view();
            jobs.push((view.is_over(), job.changed_at_ms(), view));
        }
        more |= jobs.len() > limit;
        newest_first(&mut jobs, limit, more)
    }

    /// Answer the host's `background-job-view/v1` list request.
    #[must_use]
    pub fn list_for_user(
        &self,
        request: &view_contract::ListRequest,
    ) -> view_contract::ListResponse {
        let (jobs, more) = self.list(
            &request.session_id,
            request.artifact_root.as_deref().map(Path::new),
            usize::try_from(request.limit).unwrap_or(usize::MAX),
        );
        view_contract::ListResponse {
            jobs: jobs.iter().map(View::job_view).collect(),
            more,
        }
    }

    /// Answer the host's `background-job-view/v1` read request.
    #[must_use]
    pub fn read_for_user(
        &self,
        request: &view_contract::ReadRequest,
    ) -> view_contract::ReadResponse {
        // Observed before the log is measured: the log of a job that ended is complete.
        let Some(view) = self.view(
            &request.session_id,
            &request.job_id,
            request.artifact_root.as_deref().map(Path::new),
        ) else {
            return view_contract::ReadResponse { output: None };
        };
        let job = view.job_view();
        let size = job.output_bytes;
        let length = u64::from(request.max_bytes).clamp(1, MAX_READ_BYTES);
        let mut start = request
            .offset
            .unwrap_or_else(|| size.saturating_sub(length))
            .min(size);
        let mut bytes =
            read_range(&view.log_path, start, length.min(size - start)).unwrap_or_default();
        if request.offset.is_none() && start > 0 {
            // The end of the output begins with a whole line, or at least a whole character.
            let skipped = bytes
                .iter()
                .position(|byte| *byte == b'\n')
                .map(|line| line + 1)
                .filter(|next| !bytes[*next..].trim_ascii().is_empty())
                .unwrap_or_else(|| {
                    bytes
                        .iter()
                        .take_while(|byte| (0x80..=0xbf).contains(*byte))
                        .count()
                });
            bytes.drain(..skipped);
            start += skipped as u64;
        }
        let read = bytes.len() as u64;
        if view.outcome.is_none() || start + read < size {
            let complete = complete_prefix(&bytes);
            // Never hold back a whole full-length read: it would not get further next time.
            if complete > 0 || read < length {
                bytes.truncate(complete);
            }
        }
        view_contract::ReadResponse {
            output: Some(view_contract::Output {
                job,
                offset: start,
                next_offset: start + bytes.len() as u64,
                text: readable(&bytes),
            }),
        }
    }

    /// Answer the host's `background-job-view/v1` stop request: record that a person asked, then
    /// kill the job. A job that a person already stopped is asked for what still runs of it.
    #[must_use]
    pub fn stop_for_user(
        &self,
        request: &view_contract::StopRequest,
    ) -> view_contract::StopResponse {
        let job_id = request.job_id.as_str();
        let artifact_dir = request.artifact_root.as_deref().map(Path::new);
        let look = || self.view(&request.session_id, job_id, artifact_dir);
        let answer = |view: &View, killed: Option<&Killed>| view_contract::StopResponse {
            job: Some(view.job_view()),
            stopped: view.outcome.is_some()
                && view.remaining.is_empty()
                && (view.stopped_by_user() || killed.is_some_and(|killed| killed.found_left)),
            refused: None,
        };
        let Some(view) = look() else {
            return view_contract::StopResponse {
                job: None,
                stopped: false,
                refused: None,
            };
        };
        let files = self.lock().jobs.get(job_id).map(|job| job.files.clone());
        let Some(files) = files else {
            return answer(&view, None);
        };
        if view.outcome.is_some() {
            let killed = self.kill(job_id, &|| false);
            return answer(&look().unwrap_or(view), killed.as_ref());
        }
        if let Err(error) = self.begin_user_stop(job_id, &files) {
            return view_contract::StopResponse {
                job: Some(view.job_view()),
                stopped: false,
                refused: Some(view_text(&format!(
                    "the job was not stopped, because the request could not be recorded: {error}"
                ))),
            };
        }
        // A job that is just starting cannot be signalled until its processes are recorded.
        let deadline = Instant::now() + TERMINATE_GRACE;
        while !files.process().exists() && !files.exit().exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        // Until this ends, whoever looks at the job sees which of its processes still run.
        let killed = self.kill(job_id, &|| false);
        let signalled = killed.as_ref().is_some_and(|killed| killed.signalled);
        self.end_user_stop(job_id, &files, signalled);
        answer(&look().unwrap_or(view), killed.as_ref())
    }

    /// Record that a person asked to stop the job, unless one already did: the earliest request
    /// counts. Pairs with [`Self::end_user_stop`].
    fn begin_user_stop(&self, job_id: &str, files: &JobFiles) -> std::io::Result<()> {
        let mut state = self.lock();
        let recorded = read_versioned::<UserStop>(&files.user_stop()).is_none();
        if recorded {
            let stop = UserStop {
                version: FORMAT_VERSION,
                asked_at_ms: now_ms(),
                processes: Vec::new(),
            };
            write_atomic(&files.user_stop(), &stop)?;
        }
        let stops = state.user_stops.entry(job_id.to_owned()).or_default();
        stops.under_way += 1;
        stops.recorded |= recorded;
        drop(state);
        Ok(())
    }

    /// End a request that may have `signalled` the job. When it was the last one under way and none
    /// of them signalled the job, its end is, or will be, its own: their record is removed. What is
    /// recorded in it as still running stays recorded.
    fn end_user_stop(&self, job_id: &str, files: &JobFiles, signalled: bool) {
        let mut state = self.lock();
        let Some(stops) = state.user_stops.get_mut(job_id) else {
            return;
        };
        stops.under_way -= 1;
        stops.signalled |= signalled;
        if stops.under_way > 0 {
            return;
        }
        let unused = stops.recorded && !stops.signalled;
        state.user_stops.remove(job_id);
        if unused {
            // Under the lock, so that a request that begins now records itself anew.
            let remaining = recorded_remaining(files);
            let _ = std::fs::remove_file(files.user_stop());
            merge_remaining(files, remaining);
        }
        drop(state);
    }

    /// Have the host told when the processes of a job are gone.
    fn tell_end(&self, job: &mut Job) {
        if job.awaited {
            return;
        }
        let (files, started_at_ms) = (job.files.clone(), job.record.started_at_ms);
        // Without the thread, the host finds out when it asks the next time.
        job.awaited = self.tell_after(job.files.job_id(), move || {
            let mut had_record = false;
            let process = loop {
                if let Some(process) = read_versioned::<ProcessRecord>(&files.process()) {
                    break Some(process);
                }
                let is_starting = now_ms().saturating_sub(started_at_ms) < STARTING_GRACE_MS;
                // A job that did not start loses its record, which it may not have got yet.
                let has_record = files.record().exists();
                if !is_starting || files.exit().exists() || had_record && !has_record {
                    break None;
                }
                had_record = has_record;
                std::thread::sleep(START_CHECK);
            };
            if let Some(process) = process {
                process.supervisor.wait_gone(None);
                // It goes on when only its supervisor was killed.
                process.command.wait_gone(None);
            }
        });
    }

    /// Have the host told of a job once `waits` returns. Whether that will be.
    fn tell_after(&self, job_id: &str, waits: impl FnOnce() + Send + 'static) -> bool {
        let (feed, job_id) = (self.feed.clone(), job_id.to_owned());
        let thread = std::thread::Builder::new().name("shell-job-end".to_owned());
        let begun = thread.spawn(move || {
            waits();
            feed.notify([job_id]);
        });
        begun.is_ok()
    }

    /// Answer the host's `background-job/v1` status request. Whenever that is
    /// [`StatusResponse::Running`], the [feed](Self::feed) names the job once it may be another.
    #[must_use]
    pub fn status(&self, request: &JobRequest) -> StatusResponse {
        let mut state = self.lock();
        let Some(job) = Self::find(
            &mut state,
            &request.job_id,
            request.artifact_root.as_deref().map(Path::new),
        ) else {
            return StatusResponse::Unknown;
        };
        // Whoever ends it still ends the rest, and may be about to tell the session.
        if job.observe().is_none() {
            self.tell_end(job);
            return StatusResponse::Running;
        }
        if state.ending.contains_key(&request.job_id) {
            return StatusResponse::Running;
        }
        let Some(job) = state.jobs.get_mut(&request.job_id) else {
            return StatusResponse::Unknown;
        };
        let view = job.view();
        let stopping = (view.stop_asked_at_ms)
            .map(|asked| STOPPING_MS.saturating_sub(now_ms().saturating_sub(asked)))
            .filter(|left| *left > 0 && !view.remaining.is_empty());
        if let Some(left) = stopping {
            let until = Instant::now() + Duration::from_millis(left);
            self.tell_after(&request.job_id, move || {
                for process in &view.remaining {
                    process.wait_gone(Some(until));
                }
            });
            return StatusResponse::Running;
        }
        job.exit_collected = true;
        let send = !job.exit_seen;
        drop(state);
        // Worded every time the host asks: the host delivers it at most once (keyed by job) and
        // stops asking once it has.
        StatusResponse::Exited {
            notification: send.then(|| notification(&view)),
        }
    }

    /// Answer the host's terminate request for a job whose session ended: kill it, then forget
    /// it and remove its files.
    #[must_use]
    pub fn terminate(&self, request: &JobRequest) -> TerminateResponse {
        let files = {
            let mut state = self.lock();
            Self::find(
                &mut state,
                &request.job_id,
                request.artifact_root.as_deref().map(Path::new),
            )
            .map(|job| job.files.clone())
        };
        let Some(files) = files else {
            return TerminateResponse { known: false };
        };
        self.kill(&request.job_id, &|| false);
        let mut state = self.lock();
        state.finished.retain(|id| id != &request.job_id);
        state.jobs.remove(&request.job_id);
        // Under the lock, so that a stop that still goes on records nothing afterwards.
        files.remove_all();
        drop(state);
        TerminateResponse { known: true }
    }

    /// Kill every job's process group, so tests leave nothing running.
    #[cfg(test)]
    pub fn terminate_all(&self) {
        let processes = {
            let mut state = self.lock();
            state
                .jobs
                .values_mut()
                .filter_map(|job| {
                    job.observe();
                    job.process
                        .clone()
                        .or_else(|| read_versioned(&job.files.process()))
                })
                .collect::<Vec<_>>()
        };
        for process in processes {
            let _ =
                supervisor::stop_recorded(&process, Stop::Kill, &mut supervisor::Strays::default());
        }
    }
}

#[cfg(all(test, unix))]
#[path = "background_tests.rs"]
mod tests;

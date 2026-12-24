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
//! [`bcode_plugin_sdk::background_job::HOST_INTERFACE_ID`]; the host binds it to the session
//! that owns the invocation, keeps the registration across daemon restarts and asks
//! [`BackgroundJobs::status`] about it until it exits. The exit notification is worded here and
//! sent only when the session has not already seen the exit in a tool result.
//!
//! Jobs survive daemon restarts: everything the plugin knows about a job is read from its files,
//! so a job started by an earlier daemon is resumed the first time the host or `shell.job` names
//! it with the session's artifact directory. A job whose processes are gone without an exit
//! record (the computer restarted, or the supervisor was killed) is reported `lost`. Turn
//! cancellation and daemon restarts do not touch jobs; `shell.job` terminate and the session's
//! deletion (through [`BackgroundJobs::terminate`]) kill the process group.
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
    JobRequest, MAX_NOTIFICATION_TEXT_BYTES, Notification, RegisterRequest, StatusResponse,
    TerminateResponse, contract, host_contract,
};
use bcode_plugin_sdk::{ServiceBridge, ServiceBridgeRequest, ServiceBridgeResponse};
use bcode_tool::{ToolInvocationResponse, ToolInvocationServiceRequest};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::job_supervisor::{
    self as supervisor, ExitRecord, FORMAT_VERSION, JobFiles, JobRecord, ProcessRecord, Stop,
    TERMINATE_GRACE, now_ms, read_range, read_versioned, write_atomic,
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
/// Default and largest `shell.job` wait.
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
/// How often a wait asks whether the user sent a message.
const INPUT_CHECK: Duration = Duration::from_secs(1);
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
        View {
            job_id: self.record.job_id.clone(),
            command: self.record.command.clone(),
            log_path: self.files.log(),
            started_at_ms: self.record.started_at_ms,
            timeout_ms: self.record.timeout_ms,
            max_log_bytes: self.record.max_log_bytes,
            outcome: self.outcome.clone(),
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
    /// The invocation starting the command.
    pub invocation_id: &'a str,
    /// The invocation's host bridge, used to register the job.
    pub bridge: &'a ServiceBridge,
    /// The session's artifact directory, where job files are written.
    pub artifact_dir: &'a Path,
    /// Whether the session's turn waits for the job before it ends.
    pub holds_turn: bool,
}

/// The invocation asking about a job.
pub struct Caller<'a> {
    /// The invocation.
    pub invocation_id: &'a str,
    /// Its host bridge.
    pub bridge: &'a ServiceBridge,
}

/// The background jobs this process knows.
#[derive(Debug, Default)]
pub struct BackgroundJobs {
    state: Mutex<State>,
    /// Bounds this process's waits for jobs (the start window and `shell.job` waits).
    clock: WaitClock,
}

#[derive(Debug, Default)]
struct State {
    jobs: BTreeMap<String, Job>,
    finished: VecDeque<String>,
}

static JOBS: LazyLock<BackgroundJobs> = LazyLock::new(BackgroundJobs::default);

/// The process-wide job table.
#[must_use]
pub fn jobs() -> &'static BackgroundJobs {
    &JOBS
}

/// A new job identifier, unique across processes and daemon restarts: random-looking bits from
/// the process, the time and a per-process counter. A collision with an existing job of the
/// session is also refused when its record is created.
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

/// Model-readable text of raw log bytes: escape sequences and control characters removed,
/// carriage returns read as line breaks.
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

/// Register `job_id` with the host for the invocation; `Err` explains a refusal.
fn register(
    bridge: &ServiceBridge,
    invocation_id: &str,
    job_id: &str,
    holds_turn: bool,
) -> Result<(), String> {
    let response = bridge
        .request(&ServiceBridgeRequest::InvokeService(
            ToolInvocationServiceRequest {
                invocation_id: invocation_id.to_owned(),
                request_id: format!("background-job-{job_id}"),
                route_id: None,
                interface_id: host_contract::INTERFACE_ID_STR.to_owned(),
                operation: host_contract::OP_REGISTER.as_str().to_owned(),
                // The invocation bridge carries JSON: the generated request frame's.
                payload: serde_json::to_value(host_contract::client::RegisterRequest {
                    request: RegisterRequest {
                        job_id: job_id.to_owned(),
                        holds_turn: Some(holds_turn),
                    },
                })
                .map_err(|error| error.to_string())?,
            },
        ))
        .map_err(|error| format!("the host did not accept the background job: {error}"))?;
    match response {
        ServiceBridgeResponse::Service(
            bcode_tool::ToolInvocationServiceResolution::Responded { .. },
        ) => Ok(()),
        ServiceBridgeResponse::Service(bcode_tool::ToolInvocationServiceResolution::Failed {
            message,
            ..
        }) => Err(format!("the host refused the background job: {message}")),
        _ => Err("the host does not run background jobs for this invocation".into()),
    }
}

/// Whether any message waits for the invoking turn. A host that cannot say has
/// none.
#[must_use]
pub fn input_waiting(bridge: &ServiceBridge, invocation_id: &str) -> bool {
    let response = bridge.request(&ServiceBridgeRequest::InvokeService(
        ToolInvocationServiceRequest {
            invocation_id: invocation_id.to_owned(),
            request_id: "background-job-input-waiting".to_owned(),
            route_id: None,
            interface_id: host_contract::INTERFACE_ID_STR.to_owned(),
            operation: host_contract::OP_INPUT_WAITING.as_str().to_owned(),
            payload: json!({}),
        },
    ));
    let Ok(ServiceBridgeResponse::Service(
        bcode_tool::ToolInvocationServiceResolution::Responded { payload },
    )) = response
    else {
        return false;
    };
    serde_json::from_value::<host_contract::InputWaitingResponse>(payload)
        .is_ok_and(|response| response.waiting)
}

/// Start the supervisor of the job whose record is written, and wait until it has started the
/// command (or recorded why it could not).
fn start_supervisor(spawn: &Spawn, files: &JobFiles) -> Result<(), String> {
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
            break Ok(());
        }
        if let Ok(Some(status)) = child.try_wait() {
            break if recorded() {
                Ok(())
            } else {
                Err(format!(
                    "`{}` did not start the background command ({status}); it may be a Bcode build without background command support",
                    spawn.supervisor.display()
                ))
            };
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            break Err("the background command's supervisor did not start it in time".to_owned());
        }
        std::thread::sleep(Duration::from_millis(5));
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
    /// Handle `shell.run` returned.
    pub job_id: String,
    /// What to do; `status` when absent.
    #[serde(default)]
    pub action: JobAction,
    /// `output`: bytes from the end of the log (default 4 KiB).
    #[serde(default)]
    pub tail_bytes: Option<u64>,
    /// `output`: start of a byte range of the log, instead of the tail.
    #[serde(default)]
    pub offset: Option<u64>,
    /// `output`: length of the range (default 4 KiB).
    #[serde(default)]
    pub length: Option<u64>,
    /// `wait`: longest wait in milliseconds (default 30 s).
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
    /// Whether the action changes anything.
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
        "required": ["job_id"],
        "additionalProperties": false,
        "properties": {
            "job_id": { "type": "string", "description": "Handle returned by shell.run with background: true." },
            "action": {
                "type": "string",
                "enum": ["status", "output", "wait", "leave_running", "terminate"],
                "description": "status (default): state, exit status, log size. output: bounded log output (tail by default, or offset/length). wait: wait for the exit up to timeout_ms, then report status and the output tail (it returns early when any message arrives for you, so a long wait is safe). leave_running: let your turn end while the job runs, for a server or other command meant to keep running. terminate: kill the job's process group."
            },
            "tail_bytes": { "type": "integer", "minimum": 1, "maximum": MAX_READ_BYTES, "description": "output: bytes from the end of the log (default 4096)." },
            "offset": { "type": "integer", "minimum": 0, "description": "output: read a byte range starting here instead of the tail." },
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

    fn status_json(&self) -> serde_json::Value {
        let exit = self.exit();
        let runtime_ms = match &self.outcome {
            None => Some(now_ms().saturating_sub(self.started_at_ms)),
            Some(Outcome::Exited(exit)) => {
                Some(exit.ended_at_ms.saturating_sub(self.started_at_ms))
            }
            Some(Outcome::Lost) => None,
        };
        let mut status = json!({
            "job_id": self.job_id,
            "state": self.state(),
            "exit_code": exit.and_then(|exit| exit.code),
            "signal": exit.and_then(|exit| exit.signal),
            "runtime_ms": runtime_ms,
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
        status
    }

    /// Readable text of the last `bytes` of the log, and whether earlier output was left out.
    fn tail(&self, bytes: u64) -> (String, bool) {
        let size = self.log_bytes();
        let start = size.saturating_sub(bytes);
        let text = read_range(&self.log_path, start, size - start)
            .map(|bytes| readable(&bytes))
            .unwrap_or_default();
        (text, start > 0)
    }

    /// What ended the job, in words.
    fn outcome_words(&self) -> String {
        match &self.outcome {
            None => "is running".to_owned(),
            Some(Outcome::Lost) => "was lost: it stopped without recording an exit status (for example the computer restarted or its supervisor was killed), so its log may be incomplete".to_owned(),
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
                } else {
                    format!("{ended} after {runtime} s")
                }
            }
        }
    }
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

impl BackgroundJobs {
    /// A job table whose waits are bounded by `clock` instead of the system's monotonic clock.
    #[cfg(test)]
    fn with_wait_clock(clock: impl Fn() -> Instant + Send + Sync + 'static) -> Self {
        Self {
            state: Mutex::default(),
            clock: WaitClock::injected(clock),
        }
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
        let started = (|| {
            register(owner.bridge, owner.invocation_id, &job_id, owner.holds_turn)?;
            std::fs::create_dir_all(files.dir())
                .map_err(|error| format!("cannot create {}: {error}", files.dir().display()))?;
            write_atomic(&files.record(), &record)
                .map_err(|error| format!("cannot write {}: {error}", files.record().display()))?;
            start_supervisor(spawn, &files)
        })();
        if let Err(message) = started {
            self.discard(&files);
            return error_response(message);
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
                "This command's timeout_ms is above 10 minutes, so it runs as a background job with the same time limit instead of blocking your turn. It may not have finished yet: do not rely on its result until it ends."
            );
        }
        result["first_output"] = json!(readable(&first));
        result["first_output_truncated"] = json!(view.log_bytes() > first.len() as u64);
        result["note"] = json!(if view.outcome.is_some() {
            "The command already exited; its full output is in the log (read it with shell.job action output)."
        } else if !owner.holds_turn {
            "The command keeps running beside this session, and across Bcode restarts, until it exits, is terminated, or its timeout_ms passes. Your turn can end meanwhile; this session receives an automatic message if it ends. Use shell.job to check status, read output, wait, or terminate it; it is also terminated when the session is deleted."
        } else if record.timeout_ms.is_some() {
            "The command runs until it exits or its timeout_ms passes (then it is terminated), across Bcode restarts too. Your turn stays open while it runs: continue with other work, or end your reply, and you receive an automatic message when it ends; polling is not necessary. Use shell.job to check status, read output, wait, or terminate it; it is also terminated when the session is deleted."
        } else {
            "The command runs until it exits, across Bcode restarts too. Your turn stays open while it runs: continue with other work, or end your reply, and you receive an automatic message when it ends; polling is not necessary. For a command meant to keep running, such as a server, use shell.job with action leave_running so the turn can end. Use shell.job to check status, read output, wait, or terminate it; it is also terminated when the session is deleted."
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
        caller: &Caller<'_>,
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
                interrupted.set(input_waiting(caller.bridge, caller.invocation_id));
            }
            interrupted.get() || cancelled()
        };
        let view = self.wait(job_id, budget, &stop).unwrap_or(view);
        let mut result = view.status_json();
        if view.outcome.is_none() && interrupted.get() {
            result["note"] = json!(
                "Returned early: a message for you follows. Handle it first. The job keeps running, and you receive an automatic message when it ends."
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
    pub fn job_tool(
        &self,
        session_id: &str,
        artifact_dir: Option<&Path>,
        caller: &Caller<'_>,
        arguments: &JobArguments,
        cancelled: &dyn Fn() -> bool,
    ) -> ToolInvocationResponse {
        let job_id = arguments.job_id.as_str();
        let Some(view) = self.view(session_id, job_id, artifact_dir) else {
            return json_output(
                &json!({
                    "job_id": job_id,
                    "state": "unknown",
                    "note": "No background job with this handle in this session.",
                }),
                true,
            );
        };
        let (view, mut result) = match arguments.action {
            JobAction::Status => {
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
            JobAction::Wait => self.wait_tool(view, caller, arguments, cancelled),
            JobAction::LeaveRunning => {
                let mut result = view.status_json();
                if view.outcome.is_none() {
                    if let Err(message) =
                        register(caller.bridge, caller.invocation_id, job_id, false)
                    {
                        return error_response(message);
                    }
                    result["note"] = json!(
                        "Your turn no longer waits for this job. It keeps running until it exits or is terminated, and you receive an automatic message if it ends."
                    );
                }
                (view, result)
            }
            JobAction::Terminate => {
                let view = self.kill(job_id, cancelled).unwrap_or(view);
                let mut result = view.status_json();
                result["terminated"] = json!(true);
                (view, result)
            }
        };
        if view.outcome.is_some() {
            self.saw_exit(job_id);
            result["note"] =
                json!("The job is finished; its log stays readable until the session is deleted.");
        }
        json_output(&result, false)
    }

    /// The job's process record, while it runs.
    fn running_process(&self, job_id: &str) -> Option<ProcessRecord> {
        let mut state = self.lock();
        let process = Self::find(&mut state, job_id, None)
            .and_then(|job| job.observe().is_none().then(|| job.process.clone()))
            .flatten();
        drop(state);
        process
    }

    /// Terminate a job's process group and what it started outside it: `SIGTERM`, then `SIGKILL` after a grace period
    /// (`TerminateJobObject` on Windows). Returns the job's view afterwards.
    fn kill(&self, job_id: &str, cancelled: &dyn Fn() -> bool) -> Option<View> {
        if let Some(process) = self.running_process(job_id) {
            let mut strays = supervisor::Strays::default();
            let deadline = Instant::now() + TERMINATE_GRACE;
            let _ = supervisor::stop_recorded(&process, Stop::Terminate, &mut strays);
            let ended = self
                .wait(job_id, TERMINATE_GRACE, cancelled)
                .is_some_and(|view| view.outcome.is_some());
            if !ended {
                let _ = supervisor::stop_recorded(&process, Stop::Kill, &mut strays);
                self.wait(job_id, TERMINATE_GRACE, &|| false);
            }
            strays.finish(deadline);
        }
        let mut state = self.lock();
        Self::find(&mut state, job_id, None).map(|job| job.view())
    }

    /// Answer the host's `background-job/v1` status request.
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
        if job.observe().is_none() {
            return StatusResponse::Running;
        }
        job.exit_collected = true;
        let send = !job.exit_seen;
        let view = job.view();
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
        {
            let mut state = self.lock();
            state.finished.retain(|id| id != &request.job_id);
            state.jobs.remove(&request.job_id);
        }
        files.remove_all();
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

    /// Answer one `background-job/v1` call with the generated client's checked frames.
    #[must_use]
    pub fn respond(
        &self,
        request: &bcode_plugin_sdk::ServiceRequest,
    ) -> bcode_plugin_sdk::ServiceResponse {
        use bcode_plugin_sdk::{decode_endpoint_request, endpoint_response};
        use contract::client::{StatusEndpoint, TerminateEndpoint};
        let operation = request.operation.as_str();
        if operation == contract::OP_STATUS.as_str() {
            return match decode_endpoint_request::<StatusEndpoint>(request) {
                Ok(call) => endpoint_response::<StatusEndpoint>(&self.status(&call.request)),
                Err(response) => response,
            };
        }
        if operation == contract::OP_TERMINATE.as_str() {
            return match decode_endpoint_request::<TerminateEndpoint>(request) {
                Ok(call) => endpoint_response::<TerminateEndpoint>(&self.terminate(&call.request)),
                Err(response) => response,
            };
        }
        bcode_plugin_sdk::ServiceResponse::error(
            "unsupported_operation",
            format!("background jobs do not support {operation}"),
        )
    }
}

#[cfg(all(test, unix))]
#[path = "background_tests.rs"]
mod tests;

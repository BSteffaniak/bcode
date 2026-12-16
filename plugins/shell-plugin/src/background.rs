//! Background shell commands: `shell.run` with `background: true`, the `shell.job` tool, and
//! the `bcode.background-job/v1` service the host follows jobs through.
//!
//! A background command is a job this plugin owns. It runs in its own process group with stdin
//! closed and stdout and stderr written to a log file under the session's artifact directory,
//! `shell-jobs/<job>.log`, kept up to `[tools.shell.background] max_log_bytes`; later output is
//! discarded after a truncation note. Like a foreground command's terminal hanging up, the
//! command's process group receives `SIGHUP` when the command exits.
//!
//! Before the command starts, the job is registered with the host through
//! [`bcode_plugin_sdk::background_job::HOST_INTERFACE_ID`]; the host binds it to the session
//! that owns the invocation and asks [`BackgroundJobs::status`] about it until it exits. The
//! exit notification is worded here and sent only when the session has not already seen the
//! exit in a tool result. Turn cancellation does not touch jobs; `shell.job` terminate, the
//! session's deletion (through [`BackgroundJobs::terminate`]) and plugin deactivation kill the
//! process group.
//!
//! Jobs live in the daemon process: after a restart a handle is unknown. Finished jobs are
//! remembered for a while ([`MAX_FINISHED_JOBS`]) so their status and output stay readable.

use std::collections::{BTreeMap, VecDeque};
use std::fmt::Write as _;
use std::io::{Read as _, Seek as _, SeekFrom, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, LazyLock, Mutex, PoisonError};
use std::time::{Duration, Instant};

use bcode_plugin_sdk::background_job::{
    HOST_INTERFACE_ID, JobRequest, MAX_NOTIFICATION_TEXT_BYTES, Notification, OP_REGISTER,
    OP_STATUS, OP_TERMINATE, RegisterRequest, StatusResponse, TerminateResponse,
};
use bcode_plugin_sdk::{ServiceBridge, ServiceBridgeRequest, ServiceBridgeResponse};
use bcode_tool::{ToolInvocationResponse, ToolInvocationServiceRequest};
use serde::{Deserialize, Serialize};
use serde_json::json;

/// Model-callable tool that inspects, waits for and terminates background commands.
pub const SHELL_JOB_TOOL_NAME: &str = "shell.job";
/// How long starting a background command waits for its first output or exit.
const INITIAL_WAIT: Duration = Duration::from_secs(1);
/// Bytes of first output returned when a background command starts.
const FIRST_OUTPUT_BYTES: u64 = 4 * 1024;
/// Bytes of output `shell.job` returns by default.
const DEFAULT_TAIL_BYTES: u64 = 4 * 1024;
/// Most bytes of output one `shell.job` call returns.
pub const MAX_READ_BYTES: u64 = 64 * 1024;
/// Default and largest `shell.job` wait.
const DEFAULT_WAIT_MS: u64 = 30_000;
/// Largest `shell.job` wait.
pub const MAX_WAIT_MS: u64 = 600_000;
/// Finished jobs remembered for status and output.
pub const MAX_FINISHED_JOBS: usize = 64;
/// Bytes of the log's end quoted in an exit notification.
const NOTIFICATION_TAIL_BYTES: u64 = 1024;
/// Characters of the command quoted in results and notifications.
const COMMAND_PREVIEW_CHARS: usize = 200;
/// How long terminate waits after `SIGTERM` before `SIGKILL`.
const TERMINATE_GRACE: Duration = Duration::from_secs(2);
/// How long a finished command's output may take to reach the log.
const DRAIN_WAIT: Duration = Duration::from_millis(250);
/// How often waits check for turn cancellation.
const WAIT_SLICE: Duration = Duration::from_millis(50);
/// Display label of exit notifications.
const NOTIFICATION_LABEL: &str = "Background command";

/// How a job's command ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Exit {
    code: Option<i32>,
    signal: Option<i32>,
    finished: Instant,
}

/// State a job shares with its threads.
#[derive(Debug, Default)]
struct Shared {
    exit: Mutex<Option<Exit>>,
    exited: Condvar,
    log_bytes: AtomicU64,
    log_truncated: AtomicBool,
    output_done: AtomicBool,
}

impl Shared {
    fn exit(&self) -> Option<Exit> {
        *self.exit.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Wait up to `budget` for the command to exit, giving up early when `cancelled` says so.
    fn wait(&self, budget: Duration, cancelled: &dyn Fn() -> bool) -> Option<Exit> {
        let deadline = Instant::now() + budget;
        let mut exit = self.exit.lock().unwrap_or_else(PoisonError::into_inner);
        loop {
            if let Some(exit) = *exit {
                return Some(exit);
            }
            let now = Instant::now();
            if now >= deadline || cancelled() {
                return None;
            }
            exit = self
                .exited
                .wait_timeout(exit, WAIT_SLICE.min(deadline - now))
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }

    /// Give the log reader a moment to write what the exited command printed.
    fn drain(&self) {
        let deadline = Instant::now() + DRAIN_WAIT;
        while !self.output_done.load(Ordering::Acquire) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

/// One background command.
#[derive(Debug)]
struct Job {
    session_id: String,
    command: String,
    log_path: PathBuf,
    started: Instant,
    /// Process group leader, once spawned.
    pid: Option<u32>,
    shared: Arc<Shared>,
    /// The session saw the exit in a tool result, so no notification is sent.
    exit_seen: bool,
    /// The host collected the exit.
    exit_collected: bool,
}

impl Job {
    fn running(&self) -> bool {
        self.shared.exit().is_none()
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
}

/// Where and for whom a background command starts.
pub struct Owner<'a> {
    /// Session that owns the invocation.
    pub session_id: &'a str,
    /// The invocation starting the command.
    pub invocation_id: &'a str,
    /// The invocation's host bridge, used to register the job.
    pub bridge: &'a ServiceBridge,
    /// The session's artifact directory, where logs are written.
    pub artifact_dir: &'a Path,
}

/// The background jobs of this process.
#[derive(Debug, Default)]
pub struct BackgroundJobs {
    state: Mutex<State>,
}

#[derive(Debug, Default)]
struct State {
    jobs: BTreeMap<String, Job>,
    finished: VecDeque<String>,
    next: u64,
}

static JOBS: LazyLock<BackgroundJobs> = LazyLock::new(BackgroundJobs::default);

/// The process-wide job table.
#[must_use]
pub fn jobs() -> &'static BackgroundJobs {
    &JOBS
}

/// A per-process prefix that keeps job identifiers unique across daemon restarts.
fn process_nonce() -> &'static str {
    static NONCE: LazyLock<String> = LazyLock::new(|| {
        use sha2::Digest as _;
        let mut digest = sha2::Sha256::new();
        digest.update(std::process::id().to_le_bytes());
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default();
        digest.update(now.as_nanos().to_le_bytes());
        hex::encode(&digest.finalize()[..4])
    });
    &NONCE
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

fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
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

/// Read up to `length` bytes of `path` from `offset`.
fn read_range(path: &Path, offset: u64, length: u64) -> std::io::Result<Vec<u8>> {
    let mut file = std::fs::File::open(path)?;
    file.seek(SeekFrom::Start(offset))?;
    let mut bytes = Vec::new();
    file.take(length).read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// Copy the command's output to its log, keeping at most `limit` bytes.
fn copy_output(
    mut output: impl std::io::Read,
    mut log: std::fs::File,
    limit: u64,
    shared: &Shared,
) {
    let mut buffer = [0_u8; 16 * 1024];
    let mut kept = 0_u64;
    loop {
        let read = match output.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => read,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        };
        if shared.log_truncated.load(Ordering::Relaxed) {
            continue;
        }
        let room = usize::try_from(limit.saturating_sub(kept)).unwrap_or(usize::MAX);
        let take = read.min(room);
        if take > 0 && log.write_all(&buffer[..take]).is_ok() {
            kept += take as u64;
            shared.log_bytes.store(kept, Ordering::Release);
        }
        if take < read {
            let note =
                format!("\n[bcode: log truncated at {limit} bytes; later output was discarded]\n");
            if log.write_all(note.as_bytes()).is_ok() {
                kept += note.len() as u64;
                shared.log_bytes.store(kept, Ordering::Release);
            }
            shared.log_truncated.store(true, Ordering::Release);
        }
    }
    let _ = log.flush();
    shared.output_done.store(true, Ordering::Release);
}

#[cfg(unix)]
fn signal_group(pid: u32, signal: i32) {
    if let Ok(group) = i32::try_from(pid) {
        // SAFETY: `kill` takes plain integers and only signals the process group the job's
        // command leads.
        unsafe {
            libc::kill(-group, signal);
        }
    }
}

#[cfg(unix)]
fn spawn_process(
    spawn: &Spawn,
    log: std::fs::File,
    limit: u64,
    shared: &Arc<Shared>,
) -> Result<u32, String> {
    use std::os::unix::process::{CommandExt as _, ExitStatusExt};
    let (reader, writer) = std::io::pipe().map_err(|error| error.to_string())?;
    let error_writer = writer.try_clone().map_err(|error| error.to_string())?;
    let mut command = std::process::Command::new(&spawn.program);
    command
        .args(&spawn.args)
        .stdin(std::process::Stdio::null())
        .stdout(writer)
        .stderr(error_writer)
        // Its own process group, so terminate reaches everything the command started.
        .process_group(0);
    if let Some(cwd) = &spawn.cwd {
        command.current_dir(cwd);
    }
    for name in &spawn.remove_env {
        command.env_remove(name);
    }
    for (name, value) in &spawn.set_env {
        command.env(name, value);
    }
    let mut child = command
        .spawn()
        .map_err(|error| format!("cannot start `{}`: {error}", spawn.program))?;
    // Only the command holds the pipe's write ends now.
    drop(command);
    let pid = child.id();
    let output_shared = Arc::clone(shared);
    std::thread::spawn(move || copy_output(reader, log, limit, &output_shared));
    let wait_shared = Arc::clone(shared);
    std::thread::spawn(move || {
        let status = child.wait();
        // The command is gone; hang up on what it left behind, as a closing terminal does.
        signal_group(pid, libc::SIGHUP);
        let exit = Exit {
            code: status
                .as_ref()
                .ok()
                .and_then(std::process::ExitStatus::code),
            signal: status.as_ref().ok().and_then(ExitStatusExt::signal),
            finished: Instant::now(),
        };
        *wait_shared
            .exit
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(exit);
        wait_shared.exited.notify_all();
    });
    Ok(pid)
}

#[cfg(not(unix))]
fn spawn_process(
    _spawn: &Spawn,
    _log: std::fs::File,
    _limit: u64,
    _shared: &Arc<Shared>,
) -> Result<u32, String> {
    Err("background commands are supported on Unix only".into())
}

/// Register `job_id` with the host for the invocation; `Err` explains a refusal.
fn register(owner: &Owner<'_>, job_id: &str) -> Result<(), String> {
    let response = owner
        .bridge
        .request(&ServiceBridgeRequest::InvokeService(
            ToolInvocationServiceRequest {
                invocation_id: owner.invocation_id.to_owned(),
                request_id: format!("background-job-{job_id}"),
                route_id: None,
                interface_id: HOST_INTERFACE_ID.to_owned(),
                operation: OP_REGISTER.to_owned(),
                payload: serde_json::to_value(RegisterRequest {
                    job_id: job_id.to_owned(),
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
                "enum": ["status", "output", "wait", "terminate"],
                "description": "status (default): state, exit status, log size. output: bounded log output (tail by default, or offset/length). wait: wait for the exit up to timeout_ms, then report status and the output tail. terminate: kill the job's process group."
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
    command: String,
    log_path: PathBuf,
    started: Instant,
    shared: Arc<Shared>,
}

impl View {
    fn of(job: &Job) -> Self {
        Self {
            command: job.command.clone(),
            log_path: job.log_path.clone(),
            started: job.started,
            shared: Arc::clone(&job.shared),
        }
    }

    fn log_bytes(&self) -> u64 {
        self.shared.log_bytes.load(Ordering::Acquire)
    }

    fn status_json(&self, job_id: &str) -> serde_json::Value {
        let exit = self.shared.exit();
        let runtime = exit.map_or_else(
            || self.started.elapsed(),
            |exit| exit.finished.duration_since(self.started),
        );
        json!({
            "job_id": job_id,
            "state": if exit.is_some() { "exited" } else { "running" },
            "exit_code": exit.and_then(|exit| exit.code),
            "signal": exit.and_then(|exit| exit.signal),
            "runtime_ms": millis(runtime),
            "command": command_preview(&self.command),
            "log_path": self.log_path,
            "log_bytes": self.log_bytes(),
            "log_truncated": self.shared.log_truncated.load(Ordering::Acquire),
        })
    }

    /// Readable text of the last `bytes` of the log, and whether earlier output was left out.
    fn tail(&self, bytes: u64) -> (String, u64, bool) {
        let size = self.log_bytes();
        let start = size.saturating_sub(bytes);
        let text = read_range(&self.log_path, start, size - start)
            .map(|bytes| readable(&bytes))
            .unwrap_or_default();
        (text, start, start > 0)
    }
}

fn outcome(exit: Exit) -> String {
    match (exit.code, exit.signal) {
        (Some(code), _) => format!("exited with status {code}"),
        (None, Some(signal)) => format!("was killed by signal {signal}"),
        (None, None) => "exited".to_owned(),
    }
}

/// The exit notification for a job the session has not seen exit.
fn notification(job_id: &str, view: &View, exit: Exit) -> Notification {
    let (tail, _, earlier) = view.tail(NOTIFICATION_TAIL_BYTES);
    let tail = tail.trim_end();
    let mut text = format!(
        "Background command update (automatic message from Bcode, not from the user): job {job_id} {} after {} s.\nCommand: {}\nLog: {} ({} bytes{})",
        outcome(exit),
        exit.finished.duration_since(view.started).as_secs(),
        command_preview(&view.command),
        view.log_path.display(),
        view.log_bytes(),
        if view.shared.log_truncated.load(Ordering::Acquire) {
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
    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Reserve a job for `session_id` within `limits`, returning its identifier.
    fn reserve(
        &self,
        owner: &Owner<'_>,
        command: &str,
        limits: Limits,
        shared: &Arc<Shared>,
    ) -> Result<(String, PathBuf), String> {
        let mut state = self.lock();
        let running = state.jobs.values().filter(|job| job.running()).count();
        let session_running = state
            .jobs
            .values()
            .filter(|job| job.running() && job.session_id == owner.session_id)
            .count();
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
        state.next += 1;
        let job_id = format!("job-{}-{}", process_nonce(), state.next);
        let log_path = owner
            .artifact_dir
            .join("shell-jobs")
            .join(format!("{job_id}.log"));
        state.jobs.insert(
            job_id.clone(),
            Job {
                session_id: owner.session_id.to_owned(),
                command: command.to_owned(),
                log_path: log_path.clone(),
                started: Instant::now(),
                pid: None,
                shared: Arc::clone(shared),
                exit_seen: false,
                exit_collected: false,
            },
        );
        drop(state);
        Ok((job_id, log_path))
    }

    fn forget(&self, job_id: &str) {
        self.lock().jobs.remove(job_id);
    }

    /// Remember the job as finished, forgetting the oldest finished jobs beyond the bound.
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

    /// Start `spawn` as a background job of `owner` and answer `shell.run`.
    pub fn start(
        &self,
        owner: &Owner<'_>,
        spawn: &Spawn,
        limits: Limits,
        cancelled: &dyn Fn() -> bool,
    ) -> ToolInvocationResponse {
        let shared = Arc::new(Shared::default());
        let (job_id, log_path) = match self.reserve(owner, &spawn.command, limits, &shared) {
            Ok(reserved) => reserved,
            Err(message) => return error_response(message),
        };
        let started = (|| {
            register(owner, &job_id)?;
            let directory = log_path
                .parent()
                .ok_or_else(|| "the job log has no directory".to_owned())?;
            std::fs::create_dir_all(directory)
                .map_err(|error| format!("cannot create {}: {error}", directory.display()))?;
            let log = std::fs::File::create(&log_path)
                .map_err(|error| format!("cannot create {}: {error}", log_path.display()))?;
            spawn_process(spawn, log, limits.max_log_bytes, &shared)
        })();
        let pid = match started {
            Ok(pid) => pid,
            Err(message) => {
                self.forget(&job_id);
                return error_response(message);
            }
        };
        let view = {
            let mut state = self.lock();
            let view = state.jobs.get_mut(&job_id).map(|job| {
                job.pid = Some(pid);
                View::of(job)
            });
            drop(state);
            let Some(view) = view else {
                // Terminated (its session was deleted) while starting.
                signal_group_kill(pid);
                return error_response("the background job was terminated while starting");
            };
            view
        };
        let exit = shared.wait(INITIAL_WAIT, cancelled);
        if exit.is_some() {
            shared.drain();
            self.saw_exit(&job_id);
        } else {
            // Give a quick command's first output a moment to appear.
            let deadline = Instant::now() + Duration::from_millis(200);
            while view.log_bytes() == 0 && Instant::now() < deadline && !cancelled() {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        let first = read_range(&view.log_path, 0, FIRST_OUTPUT_BYTES).unwrap_or_default();
        let mut result = view.status_json(&job_id);
        result["mode"] = json!("background");
        result["first_output"] = json!(readable(&first));
        result["first_output_truncated"] = json!(view.log_bytes() > first.len() as u64);
        result["note"] = json!(if exit.is_some() {
            "The command already exited; its full output is in the log (read it with shell.job action output)."
        } else {
            "The command keeps running after this turn ends. This session receives an automatic message when it exits. Use shell.job to check status, read output, wait, or terminate it; it is also terminated when the session is deleted. Jobs do not survive a Bcode restart."
        });
        let failed = exit.is_some_and(|exit| exit.code != Some(0));
        json_output(&result, failed)
    }

    /// Mark that the session saw the job's exit, so no notification is sent for it.
    fn saw_exit(&self, job_id: &str) {
        let mut state = self.lock();
        if let Some(job) = state.jobs.get_mut(job_id) {
            job.exit_seen = true;
            Self::retire(&mut state, job_id);
        }
    }

    /// The caller's view of a job, when it belongs to `session_id`.
    fn view(&self, session_id: &str, job_id: &str) -> Option<View> {
        self.lock()
            .jobs
            .get(job_id)
            .filter(|job| job.session_id == session_id)
            .map(View::of)
    }

    /// Answer `shell.job` for `session_id`.
    pub fn job_tool(
        &self,
        session_id: &str,
        arguments: &JobArguments,
        cancelled: &dyn Fn() -> bool,
    ) -> ToolInvocationResponse {
        let job_id = arguments.job_id.as_str();
        let Some(view) = self.view(session_id, job_id) else {
            return json_output(
                &json!({
                    "job_id": job_id,
                    "state": "unknown",
                    "note": "No background job with this handle in this session. Jobs do not survive a Bcode restart, and finished jobs are forgotten after a while.",
                }),
                true,
            );
        };
        let mut result = match arguments.action {
            JobAction::Status => view.status_json(job_id),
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
                let mut result = view.status_json(job_id);
                result["output_offset"] = json!(start);
                result["output_end"] = json!(start + bytes.len() as u64);
                result["output"] = json!(readable(&bytes));
                result
            }
            JobAction::Wait => {
                let budget = Duration::from_millis(
                    arguments
                        .timeout_ms
                        .unwrap_or(DEFAULT_WAIT_MS)
                        .min(MAX_WAIT_MS),
                );
                let exit = view.shared.wait(budget, cancelled);
                if exit.is_some() {
                    view.shared.drain();
                }
                let mut result = view.status_json(job_id);
                let (tail, _, earlier) = view.tail(DEFAULT_TAIL_BYTES);
                result["timed_out"] = json!(exit.is_none() && !cancelled());
                result["output_tail"] = json!(tail);
                result["output_tail_shortened"] = json!(earlier);
                result
            }
            JobAction::Terminate => {
                self.kill(job_id, cancelled);
                let mut result = view.status_json(job_id);
                result["terminated"] = json!(true);
                result
            }
        };
        if view.shared.exit().is_some() {
            self.saw_exit(job_id);
            result["note"] = json!("The job is finished; its log stays readable for a while.");
        }
        json_output(&result, false)
    }

    /// Terminate a job's process group: `SIGTERM`, then `SIGKILL` after a grace period.
    fn kill(&self, job_id: &str, cancelled: &dyn Fn() -> bool) {
        let Some((pid, shared)) = self
            .lock()
            .jobs
            .get(job_id)
            .map(|job| (job.pid, Arc::clone(&job.shared)))
        else {
            return;
        };
        let Some(pid) = pid else {
            return;
        };
        #[cfg(unix)]
        {
            signal_group(pid, libc::SIGTERM);
            if shared.wait(TERMINATE_GRACE, cancelled).is_none() {
                signal_group(pid, libc::SIGKILL);
                shared.wait(TERMINATE_GRACE, &|| false);
            }
            // Descendants that outlived the command are part of the job too.
            signal_group(pid, libc::SIGKILL);
        }
        #[cfg(not(unix))]
        let _ = (pid, shared, cancelled);
    }

    /// Answer the host's `bcode.background-job/v1` status request.
    #[must_use]
    pub fn status(&self, request: &JobRequest) -> StatusResponse {
        let mut state = self.lock();
        let Some(job) = state.jobs.get_mut(&request.job_id) else {
            return StatusResponse::Unknown;
        };
        let Some(exit) = job.shared.exit() else {
            return StatusResponse::Running;
        };
        let first_collection = !job.exit_collected;
        job.exit_collected = true;
        let send = first_collection && !job.exit_seen;
        let view = View::of(job);
        Self::retire(&mut state, &request.job_id);
        drop(state);
        if send {
            view.shared.drain();
        }
        StatusResponse::Exited {
            notification: send.then(|| notification(&request.job_id, &view, exit)),
        }
    }

    /// Answer the host's terminate request for a job whose session ended: kill it and forget it.
    #[must_use]
    pub fn terminate(&self, request: &JobRequest) -> TerminateResponse {
        let known = self.lock().jobs.contains_key(&request.job_id);
        if known {
            self.kill(&request.job_id, &|| false);
            self.lock().finished.retain(|id| id != &request.job_id);
            self.forget(&request.job_id);
        }
        TerminateResponse { known }
    }

    /// Kill every job's process group, as when the plugin is deactivated.
    pub fn terminate_all(&self) {
        let pids = self
            .lock()
            .jobs
            .values()
            .filter_map(|job| job.pid)
            .collect::<Vec<_>>();
        for pid in pids {
            signal_group_kill(pid);
        }
    }

    /// Answer one `bcode.background-job/v1` call.
    ///
    /// # Errors
    /// Returns a code and message for an unknown operation or an undecodable request.
    pub fn respond(
        &self,
        operation: &str,
        payload: &[u8],
    ) -> Result<serde_json::Value, (String, String)> {
        let request: JobRequest = serde_json::from_slice(payload)
            .map_err(|error| ("invalid_request".to_owned(), error.to_string()))?;
        let encoded = match operation {
            OP_STATUS => serde_json::to_value(self.status(&request)),
            OP_TERMINATE => serde_json::to_value(self.terminate(&request)),
            other => {
                return Err((
                    "unsupported_operation".to_owned(),
                    format!("background jobs do not support {other}"),
                ));
            }
        };
        encoded.map_err(|error| ("encode_failed".to_owned(), error.to_string()))
    }
}

fn signal_group_kill(pid: u32) {
    #[cfg(unix)]
    signal_group(pid, libc::SIGKILL);
    #[cfg(not(unix))]
    let _ = pid;
}

#[cfg(all(test, unix))]
#[path = "background_tests.rs"]
mod tests;

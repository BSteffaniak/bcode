//! Bounded JSON-RPC 2.0 stdio transport for `agy acp --stdio --disable-telemetry`.
//!
//! * Dedicated stdout and stderr reader threads drain pipes continuously.
//! * A supervisor thread owns the child process and sets `reaped` only after physical `wait()`.
//! * Inbound notifications, inbound server->client requests (e.g. `session/request_permission`),
//!   and RPC replies are bounded; queue overflow fences the entire transport rather than silently
//!   dropping a permission callback.
use crate::store;
use serde_json::{Value, json};
use std::collections::{BTreeMap, VecDeque};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::RecvTimeoutError;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};
use thiserror::Error;
use zeroize::Zeroize;

/// Maximum UTF-8 bytes accepted for one JSON-RPC line, read from stdout or written to stdin.
pub const MAX_FRAME_BYTES: usize = 4 * 1024 * 1024;
/// Maximum queued inbound events (notifications + server requests) before overflow fencing.
pub const MAX_EVENT_QUEUE: usize = 512;
/// Maximum total bytes of queued inbound events before overflow fencing.
pub const MAX_EVENT_BYTES: usize = 8 * 1024 * 1024;
/// Maximum stderr bytes read from a short-lived CLI run. The ACP server's stderr is instead
/// drained continuously and discarded.
const MAX_STDERR_BYTES: usize = 64 * 1024;
/// Grace between a termination request and a forced kill, so the native CLI can finish
/// `session/close` and flush its own state after stdin closes.
const KILL_GRACE: Duration = Duration::from_secs(1);
/// Time allowed for a prompt reply after requesting cancellation.
const CANCEL_GRACE: Duration = Duration::from_secs(2);
/// After the child is reaped, how long the stdout reader may keep draining frames that were
/// already written before the transport is marked closed.
const READER_DRAIN_GRACE: Duration = Duration::from_millis(500);
/// Host environment variables forwarded to native processes.
///
/// None of these carry Antigravity credentials: locale/terminal identity, user directories,
/// network proxy and trust-store selection, and the session bus that platform keyrings require.
/// API-key variables such as `GEMINI_API_KEY` and `GOOGLE_API_KEY` are never forwarded.
pub const FORWARDED_ENV: [&str; 29] = [
    "HOME",
    "USER",
    "LOGNAME",
    "PATH",
    "SHELL",
    "TMPDIR",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "TERM",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "XDG_CACHE_HOME",
    "XDG_STATE_HOME",
    "XDG_RUNTIME_DIR",
    "DBUS_SESSION_BUS_ADDRESS",
    "HTTPS_PROXY",
    "HTTP_PROXY",
    "ALL_PROXY",
    "NO_PROXY",
    "https_proxy",
    "http_proxy",
    "all_proxy",
    "no_proxy",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "NODE_EXTRA_CA_CERTS",
    "REQUESTS_CA_BUNDLE",
    "CURL_CA_BUNDLE",
];

/// Transport and adapter error categories; never carry raw native diagnostics or secrets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum AcpError {
    #[error("stale owner or generation")]
    Stale,
    #[error("unsupported native capability or request")]
    Unsupported,
    #[error("invalid or mismatched adapter configuration")]
    Configuration,
    #[error("payload or queue bounds exceeded")]
    Bounds,
    #[error("malformed or unexpected native protocol frame")]
    Protocol,
    #[error("native agent is busy")]
    Busy,
    #[error("native rejected the requested operation")]
    Rejected,
    #[error("native process disconnected")]
    Disconnected,
    #[error("native delivery or state is uncertain")]
    Uncertain,
}

/// The monotonic clock a transport judges its deadlines by: request timeouts, cancellation
/// and kill graces, the reader drain grace, and the subagent bridge's discovery grace.
///
/// The system's, or one a test holds, so that how slowly a loaded machine starts the native
/// process cannot decide whether a deadline passed first. Waits re-read the clock at least
/// every 100 ms (the subagent bridge's port discovery about every 500 ms), so moving an injected
/// clock takes effect without waking anything.
#[derive(Clone, Default)]
pub struct Clock(Option<Arc<dyn Fn() -> Instant + Send + Sync>>);

impl Clock {
    /// The system's monotonic clock.
    #[must_use]
    pub const fn system() -> Self {
        Self(None)
    }

    /// A clock that reads `now`.
    #[must_use]
    pub fn injected(now: impl Fn() -> Instant + Send + Sync + 'static) -> Self {
        Self(Some(Arc::new(now)))
    }

    /// The current instant.
    #[must_use]
    pub fn now(&self) -> Instant {
        self.0.as_ref().map_or_else(Instant::now, |now| now())
    }
}

impl std::fmt::Debug for Clock {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(if self.0.is_some() {
            "Clock::injected"
        } else {
            "Clock::system"
        })
    }
}

/// How often a wait re-reads its [`Clock`], so an injected clock's moves are noticed.
const CLOCK_SLICE: Duration = Duration::from_millis(100);

/// Launch specification for one `agy` process.
#[derive(Debug, Clone)]
pub struct Launch {
    pub executable: PathBuf,
    /// Native configuration and credential namespace, passed to `agy acp` as `--gemini-dir`.
    /// [`run_bounded_cli`] does not use it; [`run_models`] does.
    pub gemini_dir: PathBuf,
    pub working_directory: PathBuf,
    /// Time allowed for each synchronous RPC reply, or for a whole short-lived CLI run. A value
    /// too large to add to the current instant panics the request or run.
    pub timeout: Duration,
    /// The clock [`Self::timeout`] and the transport's other deadlines are judged by.
    pub clock: Clock,
    /// Bcode's instructions for this process. ACP has no system-prompt field, so they are
    /// sent once, as a separate text block before the first prompt after the session is
    /// created or resumed.
    pub instructions: Option<String>,
}

impl Launch {
    /// Validate absolute paths before spawning.
    ///
    /// # Errors
    /// * Returns `Configuration` for relative paths, or blank or oversized instructions. Whether
    ///   the paths exist is not checked.
    pub fn validate(&self) -> Result<(), AcpError> {
        if !self.executable.is_absolute()
            || !self.gemini_dir.is_absolute()
            || !self.working_directory.is_absolute()
            || self.instructions.as_ref().is_some_and(|text| {
                text.trim().is_empty() || text.len() > bcode_harness_models::MAX_HARNESS_TEXT_BYTES
            })
        {
            return Err(AcpError::Configuration);
        }
        Ok(())
    }

    /// [`Self::base_command`], for what uses the account.
    fn account_command(&self) -> Result<Command, AcpError> {
        let mut command = self.base_command()?;
        store::of(self).select(&mut command);
        Ok(command)
    }

    fn base_command(&self) -> Result<Command, AcpError> {
        self.validate()?;
        let mut cmd = Command::new(&self.executable);
        cmd.current_dir(&self.working_directory);
        cmd.env_clear();
        for key in FORWARDED_ENV {
            if let Ok(value) = std::env::var(key) {
                cmd.env(key, value);
            }
        }
        Ok(cmd)
    }
}

/// Probe `agy --version` with a bounded timeout and sanitized environment.
///
/// # Errors
/// * Returns `Disconnected` if the executable fails to run, times out or exits non-zero,
///   or `Protocol` if stdout is empty or malformed.
/// * Returns `Configuration` for an invalid launch specification, or `Bounds` if stdout is
///   oversized.
///
/// # Panics
/// * As [`run_bounded_cli`].
pub fn probe_version(launch: &Launch) -> Result<String, AcpError> {
    let output = run_bounded_cli(launch, &["--version"])?;
    let version = output
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .ok_or(AcpError::Protocol)?;
    if version.len() > bcode_harness_models::MAX_HARNESS_ID_BYTES
        || version.chars().any(char::is_control)
    {
        return Err(AcpError::Protocol);
    }
    Ok(version.to_owned())
}

/// Run `agy models` for the account in the launch's native namespace.
///
/// Unlike `agy acp`, `agy models` accepts no `--gemini-dir`: it always reads `.gemini` in the home
/// directory. For any other namespace it gets a temporary home directory whose `.gemini` links to
/// it, so it never lists the models of another account. On macOS that directory also links the
/// user's keychains, where `agy` can keep its login.
///
/// # Errors
/// * As [`run_bounded_cli`].
/// * Returns `Disconnected` if the temporary home directory cannot be created, or `Unsupported` if
///   it is needed on a platform other than Unix.
///
/// # Panics
/// * As [`run_bounded_cli`].
pub fn run_models(launch: &Launch) -> Result<String, AcpError> {
    // Kept until the run is over.
    let (mut command, _home) = home_command(launch, std::env::home_dir().as_deref())?;
    command.arg("models");
    store::of(launch).select(&mut command);
    let models = run_bounded(launch, command);
    if models.is_err() {
        store::forget(launch);
    }
    models
}

/// `agy` for a command that accepts no `--gemini-dir`, for a user with home directory `user_home`, with
/// the temporary home directory it runs in, if it needs one.
pub(crate) fn home_command(
    launch: &Launch,
    user_home: Option<&Path>,
) -> Result<(Command, Option<tempfile::TempDir>), AcpError> {
    let mut command = launch.base_command()?;
    if let Some(user_home) = user_home
        && user_home.join(".gemini") == launch.gemini_dir
    {
        if cfg!(unix) {
            command.env("HOME", user_home);
        }
        return Ok((command, None));
    }
    let keychains = user_home
        .filter(|_| cfg!(target_os = "macos"))
        .map(|home| home.join(KEYCHAINS))
        .filter(|keychains| keychains.is_dir());
    let home = linked_home(&launch.gemini_dir, keychains.as_deref())?;
    command.env("HOME", home.path());
    Ok((command, Some(home)))
}

/// Where macOS keeps a user's keychains, below the home directory.
const KEYCHAINS: &str = "Library/Keychains";

/// A temporary home directory whose `.gemini` is `gemini_dir` and whose keychains are `keychains`.
#[cfg(unix)]
fn linked_home(gemini_dir: &Path, keychains: Option<&Path>) -> Result<tempfile::TempDir, AcpError> {
    let home = tempfile::tempdir().map_err(|_| AcpError::Disconnected)?;
    let link = |target: &Path, name: &str| {
        let link = home.path().join(name);
        link.parent()
            .map_or(Ok(()), std::fs::create_dir_all)
            .and_then(|()| std::os::unix::fs::symlink(target, link))
            .map_err(|_| AcpError::Disconnected)
    };
    link(gemini_dir, ".gemini")?;
    if let Some(keychains) = keychains {
        link(keychains, KEYCHAINS)?;
    }
    Ok(home)
}

#[cfg(not(unix))]
fn linked_home(
    _gemini_dir: &Path,
    _keychains: Option<&Path>,
) -> Result<tempfile::TempDir, AcpError> {
    Err(AcpError::Unsupported)
}

/// Run a short-lived `agy` command (such as `--version`) with bounded stdout/stderr and a hard
/// timeout.
///
/// The timeout covers the output too: a process that `agy` started may hold the pipes open after
/// `agy` itself ended. Such a run fails, and its reader threads end when the pipes close.
///
/// # Errors
/// * Returns `Disconnected` on spawn/timeout/non-zero exit, or `Bounds` if stdout is oversized.
/// * Returns `Configuration` for an invalid launch specification, or `Protocol` if stdout is not
///   UTF-8.
///
/// # Panics
/// * Panics if a pipe reader thread cannot be created, or if `launch.timeout` is too large to
///   add to the current instant.
pub fn run_bounded_cli(launch: &Launch, args: &[&str]) -> Result<String, AcpError> {
    let mut command = launch.base_command()?;
    command.args(args);
    run_bounded(launch, command)
}

fn run_bounded(launch: &Launch, mut command: Command) -> Result<String, AcpError> {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn().map_err(|_| AcpError::Disconnected)?;
    let stdout = child.stdout.take().ok_or(AcpError::Disconnected)?;
    let stderr = child.stderr.take().ok_or(AcpError::Disconnected)?;

    let (out_tx, out_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = out_tx.send(read_bounded_bytes(stdout, 256 * 1024));
    });
    std::thread::spawn(move || read_bounded_bytes(stderr, MAX_STDERR_BYTES));

    let deadline = launch.clock.now() + launch.timeout;
    if !wait_until(&mut child, &launch.clock, deadline)?.success() {
        return Err(AcpError::Disconnected);
    }
    let out_bytes = loop {
        match out_rx.recv_timeout(CLOCK_SLICE) {
            Ok(output) => break output.map_err(|()| AcpError::Bounds)?,
            Err(RecvTimeoutError::Timeout) if launch.clock.now() < deadline => {}
            Err(_) => return Err(AcpError::Disconnected),
        }
    };
    String::from_utf8(out_bytes).map_err(|_| AcpError::Protocol)
}

/// Wait for a short-lived process, and end it when it takes longer.
fn wait_until(
    child: &mut Child,
    clock: &Clock,
    deadline: Instant,
) -> Result<std::process::ExitStatus, AcpError> {
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Ok(status),
            Ok(None) if clock.now() < deadline => std::thread::sleep(Duration::from_millis(10)),
            Ok(None) | Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(AcpError::Disconnected);
            }
        }
    }
}

/// Whether a short-lived command, whose output is of no interest, ends with success.
///
/// # Errors
/// * Returns `Disconnected` when it cannot be started or takes longer than the launch allows.
pub(crate) fn ends_well(launch: &Launch, mut command: Command) -> Result<bool, AcpError> {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let mut child = command.spawn().map_err(|_| AcpError::Disconnected)?;
    let deadline = launch.clock.now() + launch.timeout;
    wait_until(&mut child, &launch.clock, deadline).map(|status| status.success())
}

fn read_bounded_bytes<R: Read>(reader: R, limit: usize) -> Result<Vec<u8>, ()> {
    let mut buf = Vec::new();
    let mut limited = reader.take((limit as u64) + 1);
    if limited.read_to_end(&mut buf).is_err() {
        return Err(());
    }
    if buf.len() > limit {
        return Err(());
    }
    Ok(buf)
}

/// Condition-variable wake handle shared with waiting `observe` invocations.
#[derive(Clone)]
pub struct Wake {
    inner: Arc<(Mutex<u64>, Condvar)>,
}

impl Default for Wake {
    fn default() -> Self {
        Self {
            inner: Arc::new((Mutex::new(0), Condvar::new())),
        }
    }
}

impl Wake {
    /// Current monotonic wake generation.
    #[must_use]
    pub fn seen(&self) -> u64 {
        self.inner.0.lock().map_or(0, |guard| *guard)
    }

    /// Increment generation and wake all waiters.
    pub fn notify(&self) {
        if let Ok(mut guard) = self.inner.0.lock() {
            *guard = guard.saturating_add(1);
            self.inner.1.notify_all();
        }
    }

    /// Wait up to `timeout` until generation differs from `seen`.
    #[must_use]
    pub fn wait_changed(&self, seen: u64, timeout: Duration) -> bool {
        let Ok(guard) = self.inner.0.lock() else {
            return true;
        };
        if *guard != seen {
            return true;
        }
        let Ok((guard, _)) = self.inner.1.wait_timeout(guard, timeout) else {
            return true;
        };
        *guard != seen
    }
}

/// Readiness of the transport queue for a waiting `observe`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Readiness {
    /// Durable events, callbacks, replies, or disconnect are ready now.
    Ready,
    /// Only streaming text/thought chunks are queued.
    DeltasOnly,
    /// Queue is empty and transport is healthy.
    Idle,
}

/// Inbound frame classified by the reader thread.
#[derive(Debug)]
pub enum InboundEvent {
    /// Server -> client JSON-RPC notification (`session/update`, etc.).
    Notification { method: String, params: Value },
    /// Server -> client JSON-RPC request (`session/request_permission`).
    ServerRequest {
        id: Value,
        method: String,
        params: Value,
    },
    /// Completed asynchronous RPC reply (used for `session/prompt`).
    AsyncReply { id: u64, message: Value },
    /// Non-fatal frame error (oversized or unparseable line); reported once as a notice.
    MalformedFrame(&'static str),
}

/// ACP session capabilities advertised by the agent during `initialize`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AgentCapabilities {
    /// `session/resume` (restore without history replay) is supported.
    pub resume: bool,
    /// `session/close` is supported.
    pub close: bool,
}

impl AgentCapabilities {
    fn from_initialize(result: &Value) -> Self {
        let session = result.get("agentCapabilities").and_then(|caps| {
            caps.get("sessionCapabilities")
                .or_else(|| caps.get("session_capabilities"))
        });
        let advertised = |name: &str| {
            session
                .and_then(|caps| caps.get(name))
                .is_some_and(|v| !v.is_null())
        };
        Self {
            resume: advertised("resume"),
            close: advertised("close"),
        }
    }
}

type Shared = Arc<(Mutex<SharedState>, Condvar)>;

struct SharedState {
    events: VecDeque<(InboundEvent, usize)>,
    event_bytes: usize,
    pending_sync: BTreeMap<u64, Option<Value>>,
    pending_async: BTreeMap<u64, Option<Instant>>,
    closed: bool,
    overflowed: bool,
    /// The stdout reader reached end of stream (every written frame was read).
    reader_done: bool,
}

impl SharedState {
    const fn new() -> Self {
        Self {
            events: VecDeque::new(),
            event_bytes: 0,
            pending_sync: BTreeMap::new(),
            pending_async: BTreeMap::new(),
            closed: false,
            overflowed: false,
            reader_done: false,
        }
    }

    fn push_event(&mut self, event: InboundEvent, bytes: usize) -> bool {
        if self.closed || self.overflowed {
            return false;
        }
        if self.events.len() >= MAX_EVENT_QUEUE
            || self.event_bytes.saturating_add(bytes) > MAX_EVENT_BYTES
        {
            self.overflowed = true;
            self.closed = true;
            return false;
        }
        self.event_bytes = self.event_bytes.saturating_add(bytes);
        self.events.push_back((event, bytes));
        true
    }
}

/// Running `agy acp --stdio --disable-telemetry` process with bounded framing and reaping.
pub struct AcpServer {
    stdin: Option<std::process::ChildStdin>,
    shared: Shared,
    wake: Wake,
    next_id: u64,
    timeout: Duration,
    clock: Clock,
    reaped: Arc<AtomicBool>,
    kill_tx: Option<std::sync::mpsc::Sender<()>>,
    native_version: Option<String>,
    capabilities: AgentCapabilities,
    pid: u32,
}

/// A synchronous JSON-RPC request that was written and awaits its reply. Waiting needs no
/// access to the server, so callers can wait without holding plugin state.
pub struct PendingCall {
    id: u64,
    shared: Shared,
    deadline: Instant,
    clock: Clock,
    wake: Wake,
    kill_tx: Option<std::sync::mpsc::Sender<()>>,
}

impl PendingCall {
    /// Wait for the reply and return its `result` (mapping a JSON-RPC `error` to `Rejected`).
    ///
    /// # Errors
    /// * Returns `Rejected` on JSON-RPC error, `Disconnected` on closed pipe, `Uncertain` on
    ///   timeout or overflow, or `Protocol` if the reply has no `result`. A timeout also closes
    ///   the transport.
    pub fn wait(self) -> Result<Value, AcpError> {
        let msg = self.wait_raw()?;
        if msg.get("error").is_some() {
            return Err(AcpError::Rejected);
        }
        msg.get("result").cloned().ok_or(AcpError::Protocol)
    }

    /// Wait for the full JSON-RPC reply object.
    ///
    /// # Errors
    /// * Returns `Disconnected` on closed pipe or `Uncertain` on timeout/overflow. A timeout
    ///   also closes the transport.
    pub fn wait_raw(self) -> Result<Value, AcpError> {
        let mut state = self.shared.0.lock().map_err(|_| AcpError::Uncertain)?;
        loop {
            if let Some(Some(reply)) = state.pending_sync.get_mut(&self.id).map(Option::take) {
                state.pending_sync.remove(&self.id);
                return Ok(reply);
            }
            if state.overflowed {
                state.pending_sync.remove(&self.id);
                return Err(AcpError::Uncertain);
            }
            if state.closed {
                state.pending_sync.remove(&self.id);
                return Err(AcpError::Disconnected);
            }
            let now = self.clock.now();
            if now >= self.deadline {
                state.pending_sync.remove(&self.id);
                state.closed = true;
                self.shared.1.notify_all();
                drop(state);
                self.wake.notify();
                if let Some(tx) = &self.kill_tx {
                    let _ = tx.send(());
                }
                return Err(AcpError::Uncertain);
            }
            let wait = (self.deadline - now).min(CLOCK_SLICE);
            let Ok((next_state, _)) = self.shared.1.wait_timeout(state, wait) else {
                return Err(AcpError::Uncertain);
            };
            state = next_state;
        }
    }
}

impl Drop for PendingCall {
    fn drop(&mut self) {
        if let Ok(mut state) = self.shared.0.lock() {
            state.pending_sync.remove(&self.id);
        }
    }
}

impl AcpServer {
    /// Spawn a fresh `agy acp --stdio --disable-telemetry` child process.
    ///
    /// # Errors
    /// * Returns `Configuration` for an invalid launch specification or `Disconnected` if
    ///   spawning fails.
    ///
    /// # Panics
    /// * Panics if a supervisor or pipe reader thread cannot be created.
    pub fn spawn(launch: &Launch) -> Result<Self, AcpError> {
        let mut cmd = launch.account_command()?;
        cmd.args(["acp", "--stdio", "--disable-telemetry", "--gemini-dir"])
            .arg(&launch.gemini_dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let mut child = cmd.spawn().map_err(|_| AcpError::Disconnected)?;
        let pid = child.id();
        let stdin = child.stdin.take().ok_or(AcpError::Disconnected)?;
        let stdout = child.stdout.take().ok_or(AcpError::Disconnected)?;
        let stderr = child.stderr.take().ok_or(AcpError::Disconnected)?;

        let shared = Arc::new((Mutex::new(SharedState::new()), Condvar::new()));
        let wake = Wake::default();
        let reaped = Arc::new(AtomicBool::new(false));
        let (kill_tx, kill_rx) = std::sync::mpsc::channel::<()>();

        // Supervisor thread owns child reaping.
        let sup_reaped = Arc::clone(&reaped);
        let sup_shared = Arc::clone(&shared);
        let sup_wake = wake.clone();
        let sup_clock = launch.clock.clone();
        std::thread::spawn(move || {
            supervise_child(
                child,
                &kill_rx,
                &sup_reaped,
                &sup_shared,
                &sup_wake,
                &sup_clock,
            );
        });

        // Continuous stderr drainer so child never deadlocks on stderr pipe.
        std::thread::spawn(move || {
            let mut reader = BufReader::new(stderr);
            let mut discard = [0u8; 4096];
            while let Ok(n) = reader.read(&mut discard) {
                if n == 0 {
                    break;
                }
            }
        });

        // Continuous stdout JSON-RPC reader.
        let reader_shared = Arc::clone(&shared);
        let reader_wake = wake.clone();
        let reader_kill = kill_tx.clone();
        std::thread::spawn(move || {
            read_stdout(stdout, &reader_shared, &reader_wake, &reader_kill);
        });

        Ok(Self {
            stdin: Some(stdin),
            shared,
            wake,
            next_id: 1,
            timeout: launch.timeout,
            clock: launch.clock.clone(),
            reaped,
            kill_tx: Some(kill_tx),
            native_version: None,
            capabilities: AgentCapabilities::default(),
            pid,
        })
    }

    /// Operating-system process id of the spawned `agy` child.
    #[must_use]
    pub const fn pid(&self) -> u32 {
        self.pid
    }

    /// Perform the ACP `initialize` handshake and return the reported server version.
    ///
    /// # Errors
    /// * Returns `Protocol` if `agentInfo.version` is missing/invalid. The reply's
    ///   `protocolVersion` is not checked.
    /// * Returns the errors of [`Self::call`] if the request fails.
    pub fn initialize(&mut self, _launch: &Launch) -> Result<String, AcpError> {
        let result = self.call(
            "initialize",
            &json!({
                "protocolVersion": 1,
                "clientCapabilities": {
                    "fs": {
                        "readTextFile": false,
                        "writeTextFile": false
                    },
                    "terminal": false
                }
            }),
        )?;
        let version = result
            .get("agentInfo")
            .and_then(|info| info.get("version"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|v| !v.is_empty() && v.len() <= bcode_harness_models::MAX_HARNESS_ID_BYTES)
            .ok_or(AcpError::Protocol)?
            .to_owned();
        self.native_version = Some(version.clone());
        self.capabilities = AgentCapabilities::from_initialize(&result);
        Ok(version)
    }

    /// Session capabilities advertised during `initialize`.
    #[must_use]
    pub const fn capabilities(&self) -> AgentCapabilities {
        self.capabilities
    }

    /// Whether inbound frames are still queued for draining.
    #[must_use]
    pub fn has_queued_events(&self) -> bool {
        self.shared
            .0
            .lock()
            .is_ok_and(|state| !state.events.is_empty())
    }

    /// Return the native version reported during `initialize`, if any.
    #[must_use]
    pub fn native_version(&self) -> Option<&str> {
        self.native_version.as_deref()
    }

    /// Return the supervisor's physical reap flag.
    #[must_use]
    pub fn reap_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.reaped)
    }

    /// Return the wake handle for waiting `observe` calls.
    #[must_use]
    pub fn wake(&self) -> Wake {
        self.wake.clone()
    }

    /// Whether the transport is closed or overflowed.
    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.shared
            .0
            .lock()
            .map_or(true, |state| state.closed || state.overflowed)
    }

    /// Whether the transport fenced due to inbound queue overflow.
    #[must_use]
    pub fn is_overflowed(&self) -> bool {
        self.shared.0.lock().is_ok_and(|state| state.overflowed)
    }

    /// Inspect current queue readiness without draining.
    #[must_use]
    pub fn readiness(&self) -> Readiness {
        let Ok(state) = self.shared.0.lock() else {
            return Readiness::Ready;
        };
        if state.closed || state.overflowed {
            return Readiness::Ready;
        }
        if state.events.is_empty() {
            return Readiness::Idle;
        }
        let all_deltas = state.events.iter().all(|(event, _)| is_live_delta(event));
        if all_deltas {
            Readiness::DeltasOnly
        } else {
            Readiness::Ready
        }
    }

    /// Drain up to `limit` queued inbound events.
    pub fn drain_events(&mut self, limit: usize) -> Vec<InboundEvent> {
        let Ok(mut state) = self.shared.0.lock() else {
            return Vec::new();
        };
        let count = limit.min(state.events.len());
        let mut out = Vec::with_capacity(count);
        for _ in 0..count {
            if let Some((event, bytes)) = state.events.pop_front() {
                state.event_bytes = state.event_bytes.saturating_sub(bytes);
                out.push(event);
            }
        }
        out
    }

    /// Send a synchronous JSON-RPC request and wait for its `result` (mapping `error` to `Rejected`).
    ///
    /// # Errors
    /// * Returns `Rejected` on JSON-RPC error, `Disconnected` on closed pipe, `Uncertain` on
    ///   timeout or overflow, `Protocol` if the reply has no `result`, or `Bounds` if the request
    ///   exceeds [`MAX_FRAME_BYTES`].
    pub fn call(&mut self, method: &str, params: &Value) -> Result<Value, AcpError> {
        self.begin_call(method, params)?.wait()
    }

    /// Send a synchronous JSON-RPC request and return the full JSON-RPC reply object.
    ///
    /// # Errors
    /// * Returns `Disconnected` on closed pipe, `Uncertain` on timeout/overflow, or `Bounds` if
    ///   the request exceeds [`MAX_FRAME_BYTES`].
    pub fn call_raw(&mut self, method: &str, params: &Value) -> Result<Value, AcpError> {
        self.begin_call(method, params)?.wait_raw()
    }

    /// Write a JSON-RPC request whose reply is awaited separately through [`PendingCall`].
    ///
    /// # Errors
    /// * Returns `Disconnected` if the transport is closed or writing fails, or `Bounds` if the
    ///   request exceeds [`MAX_FRAME_BYTES`].
    ///
    /// # Panics
    /// * Panics if [`Launch::timeout`] is too large to add to the current instant.
    pub fn begin_call(&mut self, method: &str, params: &Value) -> Result<PendingCall, AcpError> {
        let id = self.next_rpc_id()?;
        {
            let mut state = self.shared.0.lock().map_err(|_| AcpError::Uncertain)?;
            if state.closed || state.overflowed {
                return Err(AcpError::Disconnected);
            }
            state.pending_sync.insert(id, None);
        }
        let pending = PendingCall {
            id,
            shared: Arc::clone(&self.shared),
            deadline: self.clock.now() + self.timeout,
            clock: self.clock.clone(),
            wake: self.wake.clone(),
            kill_tx: self.kill_tx.clone(),
        };
        self.write_json(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        }))?;
        Ok(pending)
    }

    /// Send a JSON-RPC request whose reply is not awaited (it is discarded when it arrives).
    ///
    /// # Errors
    /// * Returns `Disconnected` after [`Self::close`] or if writing fails, or `Bounds` if the
    ///   request exceeds [`MAX_FRAME_BYTES`].
    pub fn send_request_detached(&mut self, method: &str, params: &Value) -> Result<(), AcpError> {
        let id = self.next_rpc_id()?;
        self.write_json(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        }))
    }

    /// Send an asynchronous JSON-RPC request (used for `session/prompt`); its reply arrives later
    /// as `InboundEvent::AsyncReply { id, message }`.
    ///
    /// # Errors
    /// * Returns `Disconnected` if the transport is closed or writing fails, or `Bounds` if the
    ///   request exceeds [`MAX_FRAME_BYTES`].
    pub fn send_async_request(&mut self, method: &str, params: &Value) -> Result<u64, AcpError> {
        let id = self.next_rpc_id()?;
        {
            let mut state = self.shared.0.lock().map_err(|_| AcpError::Uncertain)?;
            if state.closed || state.overflowed {
                return Err(AcpError::Disconnected);
            }
            state.pending_async.insert(id, None);
        }
        if let Err(err) = self.write_json(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        })) {
            if let Ok(mut state) = self.shared.0.lock() {
                state.pending_async.remove(&id);
            }
            return Err(err);
        }
        Ok(id)
    }

    /// Arm before writing so even a stalled cancel write has a supervisor. The reader
    /// removes this deadline on reply, without waiting for the host to observe it.
    pub(crate) fn arm_cancel(&self, id: u64) -> Result<(), AcpError> {
        let mut state = self.shared.0.lock().map_err(|_| AcpError::Disconnected)?;
        if let Some(deadline) = state.pending_async.get_mut(&id) {
            deadline.get_or_insert_with(|| self.clock.now() + CANCEL_GRACE);
        }
        drop(state);
        Ok(())
    }

    /// Send a JSON-RPC notification (no `id`, no reply expected).
    ///
    /// # Errors
    /// * Returns `Disconnected` after [`Self::close`] or if writing fails, or `Bounds` if the
    ///   notification exceeds [`MAX_FRAME_BYTES`].
    pub fn notify(&mut self, method: &str, params: &Value) -> Result<(), AcpError> {
        self.write_json(&json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        }))
    }

    /// Send a JSON-RPC reply to an inbound server->client request (e.g. `session/request_permission`).
    ///
    /// # Errors
    /// * Returns `Disconnected` after [`Self::close`] or if writing fails, or `Bounds` if the
    ///   reply exceeds [`MAX_FRAME_BYTES`].
    pub fn reply_result(&mut self, id: &Value, result: &Value) -> Result<(), AcpError> {
        self.write_json(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": result,
        }))
    }

    /// Send a JSON-RPC error reply to an unsupported inbound server->client request.
    ///
    /// # Errors
    /// * Returns `Disconnected` after [`Self::close`] or if writing fails, or `Bounds` if the
    ///   reply exceeds [`MAX_FRAME_BYTES`].
    pub fn reply_error(&mut self, id: &Value, code: i64, message: &str) -> Result<(), AcpError> {
        self.write_json(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {
                "code": code,
                "message": message,
            },
        }))
    }

    /// Gracefully close stdin and ask the supervisor to terminate and reap the child.
    pub fn close(&mut self) {
        self.stdin.take();
        if let Ok(mut state) = self.shared.0.lock() {
            state.closed = true;
            self.shared.1.notify_all();
        }
        self.wake.notify();
        self.request_kill();
    }

    fn next_rpc_id(&mut self) -> Result<u64, AcpError> {
        let id = self.next_id;
        self.next_id = self.next_id.checked_add(1).ok_or(AcpError::Bounds)?;
        Ok(id)
    }

    fn write_json(&mut self, payload: &Value) -> Result<(), AcpError> {
        let stdin = self.stdin.as_mut().ok_or(AcpError::Disconnected)?;
        let encoded = serde_json::to_string(payload).map_err(|_| AcpError::Bounds)?;
        if encoded.len() > MAX_FRAME_BYTES {
            return Err(AcpError::Bounds);
        }
        stdin
            .write_all(encoded.as_bytes())
            .and_then(|()| stdin.write_all(b"\n"))
            .and_then(|()| stdin.flush())
            .map_err(|_| AcpError::Disconnected)
    }

    fn request_kill(&self) {
        if let Some(tx) = &self.kill_tx {
            let _ = tx.send(());
        }
    }
}

impl Drop for AcpServer {
    fn drop(&mut self) {
        self.close();
    }
}

fn is_live_delta(event: &InboundEvent) -> bool {
    let InboundEvent::Notification { method, params } = event else {
        return false;
    };
    if method != "session/update" {
        return false;
    }
    matches!(
        params
            .get("update")
            .and_then(|u| u.get("sessionUpdate"))
            .and_then(Value::as_str),
        Some("agent_message_chunk" | "agent_thought_chunk")
    )
}

fn read_stdout(
    stdout: std::process::ChildStdout,
    shared: &Arc<(Mutex<SharedState>, Condvar)>,
    wake: &Wake,
    kill_tx: &std::sync::mpsc::Sender<()>,
) {
    let mut reader = BufReader::new(stdout);
    let mut line = Vec::new();
    loop {
        line.clear();
        let Ok(n) = read_bounded_line(&mut reader, &mut line, MAX_FRAME_BYTES) else {
            break;
        };
        if n == 0 {
            break;
        }
        if n > MAX_FRAME_BYTES {
            push_or_fence(
                shared,
                wake,
                kill_tx,
                InboundEvent::MalformedFrame("oversized_frame"),
                64,
            );
            continue;
        }
        let Ok(text) = std::str::from_utf8(&line) else {
            push_or_fence(
                shared,
                wake,
                kill_tx,
                InboundEvent::MalformedFrame("invalid_utf8_frame"),
                64,
            );
            continue;
        };
        let trimmed = text.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(msg) = serde_json::from_str::<Value>(trimmed) else {
            push_or_fence(
                shared,
                wake,
                kill_tx,
                InboundEvent::MalformedFrame("unparseable_frame"),
                64,
            );
            continue;
        };
        let frame_bytes = trimmed.len();
        dispatch_inbound(msg, frame_bytes, shared, wake, kill_tx);
    }
    if let Ok(mut state) = shared.0.lock() {
        state.reader_done = true;
        state.closed = true;
        shared.1.notify_all();
    }
    wake.notify();
}

fn dispatch_inbound(
    msg: Value,
    frame_bytes: usize,
    shared: &Arc<(Mutex<SharedState>, Condvar)>,
    wake: &Wake,
    kill_tx: &std::sync::mpsc::Sender<()>,
) {
    let has_method = msg.get("method").and_then(Value::as_str).is_some();
    let has_id = msg.get("id").is_some_and(|v| !v.is_null());

    if has_method && has_id {
        // Server -> client JSON-RPC request (e.g. session/request_permission)
        let method = msg["method"].as_str().unwrap_or_default().to_owned();
        let id = msg["id"].clone();
        let params = msg.get("params").cloned().unwrap_or(Value::Null);
        push_or_fence(
            shared,
            wake,
            kill_tx,
            InboundEvent::ServerRequest { id, method, params },
            frame_bytes,
        );
        return;
    }

    if has_method {
        // Notification
        let method = msg["method"].as_str().unwrap_or_default().to_owned();
        let params = msg.get("params").cloned().unwrap_or(Value::Null);
        push_or_fence(
            shared,
            wake,
            kill_tx,
            InboundEvent::Notification { method, params },
            frame_bytes,
        );
        return;
    }

    if let Some(id) = msg.get("id").and_then(Value::as_u64) {
        let mut overflow = false;
        if let Ok(mut state) = shared.0.lock() {
            if let Some(slot) = state.pending_sync.get_mut(&id) {
                *slot = Some(msg);
                shared.1.notify_all();
                return;
            }
            if state.pending_async.remove(&id).is_some() {
                overflow =
                    !state.push_event(InboundEvent::AsyncReply { id, message: msg }, frame_bytes);
                shared.1.notify_all();
            }
        }
        if overflow {
            let _ = kill_tx.send(());
        }
        wake.notify();
    }
}

fn push_or_fence(
    shared: &Arc<(Mutex<SharedState>, Condvar)>,
    wake: &Wake,
    kill_tx: &std::sync::mpsc::Sender<()>,
    event: InboundEvent,
    bytes: usize,
) {
    let overflow = shared.0.lock().map_or(true, |mut state| {
        let ok = state.push_event(event, bytes);
        shared.1.notify_all();
        !ok
    });
    if overflow {
        let _ = kill_tx.send(());
    }
    wake.notify();
}

/// Read up to `max_bytes` until `\n`. If a line exceeds `max_bytes`, drain the remainder of that
/// line without storing it and return `max_bytes + 1` so the caller can emit a bounded notice.
fn read_bounded_line<R: BufRead>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    max_bytes: usize,
) -> std::io::Result<usize> {
    let mut total = 0usize;
    let mut oversized = false;
    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            return Ok(if oversized { max_bytes + 1 } else { total });
        }
        if let Some(pos) = available.iter().position(|&b| b == b'\n') {
            let take = pos + 1;
            if !oversized && total + take <= max_bytes {
                buf.extend_from_slice(&available[..take]);
            } else {
                oversized = true;
            }
            total = total.saturating_add(take);
            reader.consume(take);
            return Ok(if oversized { max_bytes + 1 } else { total });
        }
        let len = available.len();
        if !oversized && total + len <= max_bytes {
            buf.extend_from_slice(available);
        } else {
            oversized = true;
        }
        total = total.saturating_add(len);
        reader.consume(len);
    }
}

fn supervise_child(
    mut child: Child,
    kill_rx: &std::sync::mpsc::Receiver<()>,
    reaped: &Arc<AtomicBool>,
    shared: &Arc<(Mutex<SharedState>, Condvar)>,
    wake: &Wake,
    clock: &Clock,
) {
    let mut kill_requested_at: Option<Instant> = None;
    let did_reap = loop {
        match child.try_wait() {
            Ok(Some(_)) => break true,
            Err(_) => break false,
            Ok(None) => {}
        }
        // Serialize expiry with receipt of the matching reply. Fence this transport
        // before killing only the child owned by this supervisor.
        if let Ok(mut state) = shared.0.lock()
            && state
                .pending_async
                .values()
                .flatten()
                .any(|deadline| clock.now() >= *deadline)
        {
            state.closed = true;
            shared.1.notify_all();
            drop(state);
            wake.notify();
            let _ = child.kill();
            break child.wait().is_ok();
        }
        if kill_requested_at.is_none() && kill_rx.try_recv().is_ok() {
            kill_requested_at = Some(clock.now());
        }
        if let Some(since) = kill_requested_at
            && clock.now().saturating_duration_since(since) >= KILL_GRACE
        {
            let _ = child.kill();
            break child.wait().is_ok();
        }
        std::thread::sleep(Duration::from_millis(15));
    };
    reaped.store(did_reap, Ordering::SeqCst);
    // Frames written before exit may still sit in the pipe; let the reader drain them before
    // the transport is closed, otherwise a final reply could be rejected as post-close input.
    // A bounded grace covers descendants that keep the pipe open after the child exits.
    let deadline = clock.now() + READER_DRAIN_GRACE;
    let Ok(mut state) = shared.0.lock() else {
        wake.notify();
        return;
    };
    while !state.reader_done && !state.closed {
        let now = clock.now();
        if now >= deadline {
            break;
        }
        let Ok((next, _)) = shared
            .1
            .wait_timeout(state, (deadline - now).min(CLOCK_SLICE))
        else {
            wake.notify();
            return;
        };
        state = next;
    }
    state.closed = true;
    shared.1.notify_all();
    drop(state);
    wake.notify();
}

/// Zeroize every string value inside a `serde_json::Value` in place; object keys are left as
/// they are.
pub fn wipe_value(value: &mut Value) {
    match value {
        Value::String(s) => s.zeroize(),
        Value::Array(items) => {
            for item in items {
                wipe_value(item);
            }
        }
        Value::Object(map) => {
            for (_, v) in map {
                wipe_value(v);
            }
        }
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn models_launch(gemini_dir: PathBuf) -> Launch {
        Launch {
            executable: "/usr/bin/agy".into(),
            gemini_dir,
            working_directory: "/".into(),
            timeout: Duration::from_secs(1),
            clock: Clock::system(),
            instructions: None,
        }
    }

    fn home_of(command: &Command) -> PathBuf {
        command
            .get_envs()
            .find_map(|(name, value)| (name == "HOME").then_some(value).flatten())
            .expect("HOME")
            .into()
    }

    #[test]
    fn models_of_the_default_directory_run_in_the_users_own_home() {
        let user = tempfile::tempdir().expect("user home");
        let launch = models_launch(user.path().join(".gemini"));
        let (command, temporary) = home_command(&launch, Some(user.path())).expect("command");
        assert!(temporary.is_none());
        assert_eq!(home_of(&command), user.path());
    }

    #[test]
    fn models_of_another_directory_run_in_a_home_with_the_users_keychains_on_macos() {
        let user = tempfile::tempdir().expect("user home");
        std::fs::create_dir_all(user.path().join(KEYCHAINS)).expect("keychains");
        let launch = models_launch(user.path().join("other"));
        let (command, temporary) = home_command(&launch, Some(user.path())).expect("command");
        let home = temporary.expect("temporary home");
        assert_eq!(home_of(&command), home.path());
        assert_eq!(
            std::fs::read_link(home.path().join(".gemini")).expect("account link"),
            launch.gemini_dir
        );
        let keychains = std::fs::read_link(home.path().join(KEYCHAINS)).ok();
        let expected = cfg!(target_os = "macos").then(|| user.path().join(KEYCHAINS));
        assert_eq!(keychains, expected);
    }

    #[test]
    fn removing_a_linked_home_keeps_the_keychains() {
        let user = tempfile::tempdir().expect("user home");
        let keychain = user.path().join("login.keychain-db");
        std::fs::write(&keychain, "kept").expect("keychain");
        let home = linked_home(Path::new("/other"), Some(user.path())).expect("home");
        let linked = home.path().join(KEYCHAINS).join("login.keychain-db");
        assert_eq!(std::fs::read_to_string(&linked).expect("linked"), "kept");
        home.close().expect("remove");
        assert!(!linked.exists());
        assert!(keychain.exists());
    }
}

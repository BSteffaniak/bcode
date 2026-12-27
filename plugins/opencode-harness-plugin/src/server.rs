//! One private `opencode serve` process: launch, HTTP requests, event stream and end.
//!
//! The server listens on a loopback port that the system picks, with a password made for it. It is
//! told to end when its standard input closes, so it also ends when Bcode dies. The shared
//! background server of `OpenCode` and any server that the user started are never contacted.
use reqwest::Method;
use reqwest::blocking::{Client, Response};
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use zeroize::Zeroizing;

/// Oldest `OpenCode` version this adapter works with: the one whose API it was checked against.
pub const MINIMUM_VERSION: semver::Version = semver::Version::new(2, 6, 7);
/// Major version whose API this adapter speaks.
const API_MAJOR: u64 = 2;
/// User name that `OpenCode` expects next to the password.
const USER_NAME: &str = "opencode";
/// How long the server may take to end by itself before it is killed.
const END_GRACE: Duration = Duration::from_secs(2);
/// How often the process is checked while it runs.
const PROCESS_POLL: Duration = Duration::from_millis(100);
/// Wait between two looks at something that `OpenCode` loads after its start.
const SETTLE_POLL: Duration = Duration::from_millis(50);
/// Largest reply or event that is read.
const MAX_BODY_BYTES: u64 = 16 * 1024 * 1024;
/// Events waiting to be observed.
const MAX_QUEUED_EVENTS: usize = 8 * 1024;
/// Bytes of events waiting to be observed.
const MAX_QUEUED_BYTES: usize = 32 * 1024 * 1024;

/// Environment that `OpenCode` gets from Bcode's own. Provider keys are not in it: `OpenCode` uses
/// the accounts it keeps itself, and Bcode never hands it another one unasked.
pub const FORWARDED_ENV: [&str; 27] = [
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
    "CURL_CA_BUNDLE",
];

/// Adapter error categories. They never carry native text or secrets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum OpenCodeError {
    /// The request names a session, generation or request that is not the current one.
    #[error("stale OpenCode session identity")]
    Stale,
    /// `OpenCode` or its version cannot do this.
    #[error("unsupported by OpenCode")]
    Unsupported,
    /// A turn is running.
    #[error("OpenCode is busy")]
    Busy,
    /// The configured instance is not usable.
    #[error("invalid OpenCode configuration")]
    Configuration,
    /// A bound was exceeded.
    #[error("OpenCode bounds exceeded")]
    Bounds,
    /// `OpenCode` answered something that its API does not describe.
    #[error("OpenCode protocol mismatch")]
    Protocol,
    /// `OpenCode` refused the request. Nothing was done.
    #[error("OpenCode refused the request")]
    Rejected,
    /// The program is missing, does not start, or its server is gone. Nothing was sent.
    #[error("OpenCode is not available")]
    Disconnected,
    /// It is not known whether `OpenCode` did what was asked.
    #[error("OpenCode outcome is uncertain")]
    Uncertain,
}

/// How to start `OpenCode` for one instance.
#[derive(Debug, Clone)]
pub struct Launch {
    /// Program to run.
    pub executable: PathBuf,
    /// `OpenCode`'s data directory (accounts and conversations). Its last component is `opencode`.
    pub data_directory: PathBuf,
    /// Project directory.
    pub working_directory: PathBuf,
    /// Limit of the start and of one request.
    pub timeout: Duration,
    /// When the start and every request must be over, however much of `timeout` is left.
    pub deadline: Option<Instant>,
    /// Use a database of Bcode's own instead of the one that the user's `OpenCode` opens.
    pub own_database: bool,
    /// Load the project's own configuration.
    pub project_config: bool,
    /// Where Bcode's plugin for the server is kept. No server starts without it.
    pub state_root: Option<PathBuf>,
}

/// `timeout`, or less if `deadline` comes first.
fn time_left(timeout: Duration, deadline: Option<Instant>) -> Duration {
    deadline.map_or(timeout, |deadline| {
        timeout.min(deadline.saturating_duration_since(Instant::now()))
    })
}

impl Launch {
    /// The directory in which `OpenCode` looks for its data directory.
    ///
    /// A database of Bcode's own is in a data directory of its own. In the user's, `OpenCode` would
    /// fill a new database with the accounts of an old `auth.json`.
    ///
    /// # Errors
    /// * `Configuration` if the data directory is relative or not called `opencode`.
    pub fn data_home(&self) -> Result<PathBuf, OpenCodeError> {
        self.data_directory
            .parent()
            .filter(|_| self.data_directory.is_absolute())
            .filter(|_| self.data_directory.ends_with("opencode"))
            .map(|home| {
                if self.own_database {
                    self.data_directory.join(OWN_DATA_HOME)
                } else {
                    home.to_path_buf()
                }
            })
            .ok_or(OpenCodeError::Configuration)
    }

    /// The same program for questions that belong to no project. `OpenCode` needs some directory
    /// that exists.
    #[must_use]
    pub fn somewhere(mut self) -> Self {
        if let Some(directory) = self.data_directory.ancestors().find(|path| path.is_dir()) {
            self.working_directory = directory.to_path_buf();
        }
        self
    }

    fn command(&self) -> Result<Command, OpenCodeError> {
        let data_home = self.data_home()?;
        if !self.executable.is_absolute() || !self.working_directory.is_absolute() {
            return Err(OpenCodeError::Configuration);
        }
        let mut command = Command::new(&self.executable);
        command.env_clear().current_dir(&self.working_directory);
        for key in FORWARDED_ENV {
            if let Some(value) = std::env::var_os(key) {
                command.env(key, value);
            }
        }
        command.env("XDG_DATA_HOME", data_home);
        // Bcode's plugin gives the commands of the agent the user's value back.
        command.env(
            USER_DATA_HOME,
            std::env::var_os("XDG_DATA_HOME").unwrap_or_default(),
        );
        if !self.project_config {
            command.env("OPENCODE_CONFIG_PROJECT_DISABLE", "1");
        }
        Ok(command)
    }

    /// The project's instruction files. `OpenCode` finds them itself, but not without the project's
    /// configuration. Like `OpenCode`, this looks in every directory up to the user's home, or else
    /// to the root of the repository, and takes `CLAUDE.md` where there is no `AGENTS.md`.
    fn instructions(&self) -> Vec<PathBuf> {
        if self.project_config {
            return Vec::new();
        }
        let home = std::env::var_os("HOME").map(PathBuf::from);
        let directory = self.working_directory.as_path();
        let root = home
            .as_deref()
            .filter(|home| directory.starts_with(home))
            .or_else(|| {
                directory
                    .ancestors()
                    .find(|path| path.join(".git").exists())
            })
            .unwrap_or(directory);
        directory
            .ancestors()
            .take_while(|path| path.starts_with(root))
            .filter_map(|path| {
                ["AGENTS.md", "CLAUDE.md"]
                    .map(|name| path.join(name))
                    .into_iter()
                    .find(|file| file.is_file())
            })
            .collect()
    }

    /// The installed version, from `opencode --version`.
    ///
    /// # Errors
    /// * `Disconnected` if the program is missing, fails or does not answer in time.
    /// * `Protocol` if it answers no version, and `Configuration` for unusable paths.
    pub fn version(&self) -> Result<semver::Version, OpenCodeError> {
        let mut child = self
            .command()?
            .arg("--version")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|_| OpenCodeError::Disconnected)?;
        let stdout = child.stdout.take().ok_or(OpenCodeError::Disconnected)?;
        let (sender, output) = mpsc::channel();
        thread::spawn(move || {
            let mut text = String::new();
            let _ = stdout.take(4096).read_to_string(&mut text);
            let _ = sender.send(text);
        });
        // The output ends with the process, or with the last program that holds its pipe.
        let text = output.recv_timeout(time_left(self.timeout, self.deadline));
        if text.is_err() {
            let _ = child.kill();
        }
        let status = child.wait().map_err(|_| OpenCodeError::Disconnected)?;
        let text = text.map_err(|_| OpenCodeError::Disconnected)?;
        if !status.success() {
            return Err(OpenCodeError::Disconnected);
        }
        parse_version(&text).ok_or(OpenCodeError::Protocol)
    }

    /// The installed version, if this adapter works with it.
    ///
    /// # Errors
    /// * `Unsupported` for a version that is too old or has another API.
    /// * Otherwise fails as [`Self::version`] does.
    pub fn supported_version(&self) -> Result<semver::Version, OpenCodeError> {
        let version = self.version()?;
        if is_supported(&version) {
            Ok(version)
        } else {
            Err(OpenCodeError::Unsupported)
        }
    }
}

/// Whether this adapter works with `version`.
#[must_use]
pub fn is_supported(version: &semver::Version) -> bool {
    version.major == API_MAJOR && *version >= MINIMUM_VERSION
}

/// The version in the output of `opencode --version`, such as `opencode v2.6.7` or `1.19.0`.
fn parse_version(text: &str) -> Option<semver::Version> {
    text.split_whitespace()
        .find_map(|word| semver::Version::parse(word.strip_prefix('v').unwrap_or(word)).ok())
}

/// Wakes waiting `observe` calls when the server says something or ends.
#[derive(Clone, Default)]
pub struct Wake(Arc<(Mutex<u64>, Condvar)>);

impl Wake {
    /// Number of changes so far.
    #[must_use]
    pub fn seen(&self) -> u64 {
        self.0.0.lock().map_or(0, |count| *count)
    }

    fn notify(&self) {
        if let Ok(mut count) = self.0.0.lock() {
            *count = count.wrapping_add(1);
            self.0.1.notify_all();
        }
    }

    /// Wait up to `timeout` for a change after `seen`. Returns whether there was one.
    #[must_use]
    pub fn wait_changed(&self, seen: u64, timeout: Duration) -> bool {
        let Ok(count) = self.0.0.lock() else {
            return true;
        };
        self.0
            .1
            .wait_timeout_while(count, timeout, |count| *count == seen)
            .map_or(true, |(count, _)| *count != seen)
    }
}

#[derive(Default)]
struct EventQueue {
    events: VecDeque<(Value, usize)>,
    bytes: usize,
    /// No event follows the queued ones: the stream ended, or more came than is kept.
    ended: bool,
}

/// Failure of one HTTP request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallError {
    /// The server refused the request with this status.
    Refused(u16),
    /// No complete, well-formed answer came. The request may have been carried out.
    Lost,
}

impl CallError {
    /// The category for a request that changes nothing.
    #[must_use]
    pub const fn read(self) -> OpenCodeError {
        match self {
            Self::Refused(_) => OpenCodeError::Rejected,
            Self::Lost => OpenCodeError::Disconnected,
        }
    }

    /// The category for a request that changes something.
    #[must_use]
    pub const fn mutation(self) -> OpenCodeError {
        match self {
            Self::Refused(_) => OpenCodeError::Rejected,
            Self::Lost => OpenCodeError::Uncertain,
        }
    }
}

/// A running private `OpenCode` server. Dropping it ends the process.
pub struct Server {
    client: Client,
    events_client: Client,
    url: String,
    password: Zeroizing<String>,
    timeout: Duration,
    deadline: Option<Instant>,
    version: semver::Version,
    queue: Arc<Mutex<EventQueue>>,
    wake: Wake,
    /// Held open for as long as the server may run.
    stdin: Option<ChildStdin>,
    stop: Sender<()>,
    reaped: Arc<AtomicBool>,
}

impl Server {
    /// Start a server for `launch` with `config` on top of the user's configuration.
    ///
    /// # Errors
    /// * `Unsupported` for a version this adapter does not work with.
    /// * `Disconnected` if the program is missing or its server does not start in time.
    /// * `Protocol` if the server does not answer as `OpenCode`'s API says, and `Configuration` for
    ///   unusable paths.
    pub fn start(launch: &Launch, config: &Value) -> Result<Self, OpenCodeError> {
        let version = launch.supported_version()?;
        let state = launch.state_root.as_ref();
        let plugin = shell_plugin(state.ok_or(OpenCodeError::Configuration)?)
            .map_err(|_| OpenCodeError::Disconnected)?;
        let mut config = config.clone();
        config["plugins"] = json!([plugin]);
        let password = Zeroizing::new(format!(
            "{}{}",
            uuid::Uuid::new_v4().simple(),
            uuid::Uuid::new_v4().simple()
        ));
        let mut child = launch
            .command()?
            .args(["serve", "--stdio", "--hostname", "127.0.0.1", "--port", "0"])
            .env("OPENCODE_PASSWORD", password.as_str())
            .env("OPENCODE_CONFIG_CONTENT", config.to_string())
            .env("OPENCODE_DISABLE_AUTOUPDATE", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|_| OpenCodeError::Disconnected)?;
        let stdin = child.stdin.take();
        let stdout = child.stdout.take();
        let wake = Wake::default();
        let reaped = Arc::new(AtomicBool::new(false));
        let stop = supervise(child, Arc::clone(&reaped), wake.clone());
        let client = |timeout: Option<Duration>| {
            Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .connect_timeout(launch.timeout)
                .timeout(timeout)
                .build()
                .map_err(|_| OpenCodeError::Disconnected)
        };
        // From here on, every return ends the process.
        let mut server = Self {
            client: client(Some(launch.timeout))?,
            events_client: client(None)?,
            url: String::new(),
            password,
            timeout: launch.timeout,
            deadline: launch.deadline,
            version,
            queue: Arc::default(),
            wake,
            stdin,
            stop,
            reaped,
        };
        let stdout = stdout.ok_or(OpenCodeError::Disconnected)?;
        server.url = announced_url(stdout, server.time_left())?;
        let info = server
            .get("/api/info", &[])
            .map_err(|_| OpenCodeError::Protocol)?;
        if info["version"].as_str().and_then(parse_version).as_ref() != Some(&server.version) {
            return Err(OpenCodeError::Protocol);
        }
        Ok(server)
    }

    fn time_left(&self) -> Duration {
        time_left(self.timeout, self.deadline)
    }

    /// Let the following requests together end by `deadline`, or each by its own limit only.
    pub const fn end_by(&mut self, deadline: Option<Instant>) {
        self.deadline = deadline;
    }

    /// Follow the events of this server from now on.
    ///
    /// # Errors
    /// * `Disconnected` if the stream does not start in time.
    pub fn follow_events(&self) -> Result<(), OpenCodeError> {
        let request = self
            .events_client
            .get(format!("{}/api/event", self.url))
            .basic_auth(USER_NAME, Some(self.password.as_str()));
        let (sender, connected) = mpsc::channel();
        let queue = Arc::clone(&self.queue);
        let wake = self.wake.clone();
        thread::spawn(move || {
            if let Ok(response) = request.send().and_then(Response::error_for_status) {
                read_events(response, &queue, &wake, &sender);
            }
            if let Ok(mut queue) = queue.lock() {
                queue.ended = true;
            }
            wake.notify();
        });
        connected
            .recv_timeout(self.time_left())
            .map_err(|_| OpenCodeError::Disconnected)
    }

    /// The version that runs.
    #[must_use]
    pub const fn version(&self) -> &semver::Version {
        &self.version
    }

    /// Wakes when an event is queued or the server is gone.
    #[must_use]
    pub fn wake(&self) -> Wake {
        self.wake.clone()
    }

    /// Set once the process ended and was reaped.
    #[must_use]
    pub fn reap_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.reaped)
    }

    /// The oldest queued event.
    #[must_use]
    pub fn next_event(&self) -> Option<Value> {
        let mut queue = self.queue.lock().ok()?;
        let (event, bytes) = queue.events.pop_front()?;
        queue.bytes = queue.bytes.saturating_sub(bytes);
        drop(queue);
        Some(event)
    }

    /// Whether the events ended and all of them were taken.
    #[must_use]
    pub fn events_ended(&self) -> bool {
        self.queue
            .lock()
            .map_or(true, |queue| queue.ended && queue.events.is_empty())
    }

    /// Whether the server can still be asked.
    #[must_use]
    pub fn is_running(&self) -> bool {
        self.stdin.is_some()
            && !self.reaped.load(Ordering::SeqCst)
            && self.queue.lock().is_ok_and(|queue| !queue.ended)
    }

    /// Whether requests can still arrive, also if the events have ended.
    #[must_use]
    pub fn can_be_asked(&self) -> bool {
        self.stdin.is_some() && !self.reaped.load(Ordering::SeqCst) && !self.time_left().is_zero()
    }

    /// `GET path`.
    ///
    /// # Errors
    /// See [`CallError`].
    pub fn get(&self, path: &str, query: &[(&str, &str)]) -> Result<Value, CallError> {
        self.call(Method::GET, path, query, None)
    }

    /// `POST path`.
    ///
    /// # Errors
    /// See [`CallError`].
    pub fn post(&self, path: &str, body: &Value) -> Result<Value, CallError> {
        self.call(Method::POST, path, &[], Some(body))
    }

    /// Any other request.
    ///
    /// # Errors
    /// See [`CallError`].
    pub fn call(
        &self,
        method: Method,
        path: &str,
        query: &[(&str, &str)],
        body: Option<&Value>,
    ) -> Result<Value, CallError> {
        let mut request = self
            .client
            .request(method, format!("{}{path}", self.url))
            .query(query)
            .timeout(self.time_left())
            .basic_auth(USER_NAME, Some(self.password.as_str()));
        if let Some(body) = body {
            request = request.json(body);
        }
        let response = request.send().map_err(|_| CallError::Lost)?;
        let status = response.status();
        if status.is_client_error() || status == reqwest::StatusCode::SERVICE_UNAVAILABLE {
            return Err(CallError::Refused(status.as_u16()));
        }
        if !status.is_success() {
            return Err(CallError::Lost);
        }
        if status == reqwest::StatusCode::NO_CONTENT {
            return Ok(Value::Null);
        }
        let mut bytes = Vec::new();
        response
            .take(MAX_BODY_BYTES)
            .read_to_end(&mut bytes)
            .map_err(|_| CallError::Lost)?;
        // An unknown route answers with a web page.
        serde_json::from_slice(&bytes).map_err(|_| CallError::Lost)
    }

    /// `GET path` for the project in `directory` until `ready` finds what it looks for. `OpenCode`
    /// loads providers, agents and MCP servers of a project only after its first request.
    ///
    /// # Errors
    /// * `Disconnected` if the server is gone.
    /// * `Rejected` if it refuses, or `ready` finds nothing within `patience`.
    pub fn settled<T>(
        &self,
        path: &str,
        directory: &str,
        patience: Duration,
        mut ready: impl FnMut(&[Value]) -> Option<T>,
    ) -> Result<T, OpenCodeError> {
        let deadline = Instant::now() + time_left(patience, self.deadline);
        loop {
            let value = self
                .get(path, &[("location[directory]", directory)])
                .map_err(CallError::read)?;
            let list = value["data"].as_array().ok_or(OpenCodeError::Protocol)?;
            if let Some(found) = ready(list) {
                return Ok(found);
            }
            if Instant::now() >= deadline {
                return Err(OpenCodeError::Rejected);
            }
            thread::sleep(SETTLE_POLL);
        }
    }

    /// The agents of the project in `directory`, with the user's configuration applied.
    ///
    /// # Errors
    /// * `Disconnected` if `OpenCode` does not load them in time or is gone.
    pub fn agents(&self, directory: &str) -> Result<Vec<Value>, OpenCodeError> {
        self.settled("/api/agent", directory, self.timeout, |agents| {
            agents.iter().any(is_configured).then(|| agents.to_vec())
        })
        .map_err(|error| match error {
            OpenCodeError::Rejected => OpenCodeError::Disconnected,
            error => error,
        })
    }

    /// Whether Bcode's own plugin runs for the project in `directory`. `OpenCode` starts all plugins
    /// together, so that its providers and models are final by then too.
    ///
    /// # Errors
    /// * `Disconnected` if the server is gone.
    pub fn asks_for_shell(&self, directory: &str) -> Result<bool, OpenCodeError> {
        let found = self.settled("/api/plugin", directory, PLUGIN_PATIENCE, |plugins| {
            let own = plugins.iter().find(|plugin| plugin["id"] == PLUGIN_ID)?;
            Some(own["state"]["status"] == "active")
        });
        match found {
            Err(OpenCodeError::Rejected) => Ok(false),
            found => found,
        }
    }

    /// Whether nothing in the project in `directory` can reach a model.
    ///
    /// # Errors
    /// * `Disconnected` if the server is gone.
    pub fn offers_no_model(&self, directory: &str) -> Result<bool, OpenCodeError> {
        if !self.asks_for_shell(directory)? {
            // Not known.
            return Ok(false);
        }
        let models = self
            .get("/api/model", &[("location[directory]", directory)])
            .map_err(CallError::read)?;
        let models = models["data"].as_array().ok_or(OpenCodeError::Protocol)?;
        Ok(models.iter().all(|model| model["enabled"] == false))
    }

    /// End the server: it may end by itself, and is killed if it does not in time.
    pub fn end(&mut self) {
        self.stdin = None;
        let _ = self.stop.send(());
        if let Ok(mut queue) = self.queue.lock() {
            queue.ended = true;
        }
        self.wake.notify();
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.end();
    }
}

/// Own the process until it ended. A message on the returned channel, or its end, asks for it.
fn supervise(mut child: Child, reaped: Arc<AtomicBool>, wake: Wake) -> Sender<()> {
    let (stop, stopped) = mpsc::channel();
    thread::spawn(move || {
        let mut deadline = None;
        let mut killed = false;
        loop {
            if !matches!(child.try_wait(), Ok(None)) {
                break;
            }
            match deadline {
                None => match stopped.recv_timeout(PROCESS_POLL) {
                    Err(RecvTimeoutError::Timeout) => {}
                    Ok(()) | Err(RecvTimeoutError::Disconnected) => {
                        deadline = Some(Instant::now() + END_GRACE);
                    }
                },
                Some(deadline) => {
                    if !killed && Instant::now() >= deadline {
                        let _ = child.kill();
                        killed = true;
                    }
                    thread::sleep(Duration::from_millis(10));
                }
            }
        }
        reaped.store(true, Ordering::SeqCst);
        wake.notify();
    });
    stop
}

/// The address in the first line of output. Later output is read and dropped, so that the process
/// never waits for a reader.
fn announced_url(
    stdout: impl Read + Send + 'static,
    timeout: Duration,
) -> Result<String, OpenCodeError> {
    let (sender, line) = mpsc::channel();
    thread::spawn(move || {
        let mut reader = BufReader::new(stdout);
        let mut line = Vec::new();
        let _ = reader.by_ref().take(4096).read_until(b'\n', &mut line);
        let _ = sender.send(line);
        let _ = std::io::copy(&mut reader, &mut std::io::sink());
    });
    let line = line
        .recv_timeout(timeout)
        .map_err(|_| OpenCodeError::Disconnected)?;
    if line.is_empty() {
        return Err(OpenCodeError::Disconnected);
    }
    let announced: Value = serde_json::from_slice(&line).map_err(|_| OpenCodeError::Protocol)?;
    announced["url"]
        .as_str()
        .map(|url| url.trim_end_matches('/'))
        .filter(|url| {
            url.strip_prefix("http://127.0.0.1:")
                .is_some_and(|port| port.parse::<u16>().is_ok())
        })
        .map(str::to_owned)
        .ok_or(OpenCodeError::Protocol)
}

/// Queue the events of `response` until it ends or more come than are kept.
fn read_events(response: Response, queue: &Mutex<EventQueue>, wake: &Wake, connected: &Sender<()>) {
    let mut reader = BufReader::new(response);
    let mut line = Vec::new();
    loop {
        line.clear();
        let read = reader
            .by_ref()
            .take(MAX_BODY_BYTES)
            .read_until(b'\n', &mut line);
        if !matches!(read, Ok(1..)) || line.last() != Some(&b'\n') {
            return;
        }
        let Some(data) = line.strip_prefix(b"data:") else {
            continue;
        };
        let Ok(event) = serde_json::from_slice::<Value>(data) else {
            return;
        };
        let kind = event["type"].as_str().unwrap_or_default();
        if kind == "server.connected" {
            let _ = connected.send(());
        }
        if !["session.", "permission.", "form."]
            .iter()
            .any(|prefix| kind.starts_with(prefix))
        {
            continue;
        }
        let Ok(mut queue) = queue.lock() else {
            return;
        };
        if queue.events.len() >= MAX_QUEUED_EVENTS || queue.bytes + data.len() > MAX_QUEUED_BYTES {
            return;
        }
        queue.bytes += data.len();
        queue.events.push_back((event, data.len()));
        drop(queue);
        wake.notify();
    }
}

/// Action of a rule that forbids nothing: `OpenCode` lists its own agents before it has read the
/// user's configuration, and this rule, which comes with that configuration, tells the difference.
const CONFIGURED_ACTION: &str = "bcode-configured";

/// Where `OpenCode` keeps everything of its own for Bcode, in the user's data directory.
const OWN_DATA_HOME: &str = "bcode";

/// How long `OpenCode` may take to start its plugins.
const PLUGIN_PATIENCE: Duration = Duration::from_secs(5);
/// ID of Bcode's plugin in `OpenCode`.
pub const PLUGIN_ID: &str = "bcode-shell-asks";
/// Holds the user's own `XDG_DATA_HOME`, or nothing if there is none. Bcode's plugin names it too.
const USER_DATA_HOME: &str = "BCODE_USER_XDG_DATA_HOME";

/// `OpenCode` asks for the programs in a command line, and `cd . > FILE` has none for it. The
/// command `:` does nothing, and every command line has it then. Its hook runs before the
/// permission check. On Windows, where a shell may not know `:`, no command runs.
///
/// `OpenCode`'s experimental tool `cd` moves the directory that relative paths start from. Bcode
/// would not learn of it and judge them by another place, so it does not run.
const SHELL_PLUGIN: &str = r#"export default {
  id: "bcode-shell-asks",
  setup: async (context) => {
    await context.shell.hook("create.before", (shell) => {
      if (process.platform === "win32") throw new Error("Bcode runs no commands in OpenCode on Windows")
      shell.command = `:; ${shell.command}`
      const home = shell.env.BCODE_USER_XDG_DATA_HOME
      if (home === undefined) return
      shell.env.XDG_DATA_HOME = home || undefined
      shell.env.BCODE_USER_XDG_DATA_HOME = undefined
    })
    await context.tool.hook("execute.before", (call) => {
      if (call.tool === "cd") throw new Error("The working directory cannot be changed in Bcode; use absolute paths")
    })
  },
}
"#;

/// The directory of Bcode's plugin below `state_root`. `OpenCode` takes a plugin only as a package. All
/// servers share it, and may read it again at any time, so a file is only replaced as a whole.
fn shell_plugin(state_root: &Path) -> std::io::Result<PathBuf> {
    let directory = state_root.join("opencode-plugin");
    std::fs::create_dir_all(&directory)?;
    let package = json!({ "name": PLUGIN_ID, "type": "module", "exports": "./index.js" });
    for (name, content) in [
        ("package.json", package.to_string().as_str()),
        ("index.js", SHELL_PLUGIN),
    ] {
        let path = directory.join(name);
        if std::fs::read_to_string(&path).is_ok_and(|current| current == content) {
            continue;
        }
        let mut file = tempfile::NamedTempFile::new_in(&directory)?;
        file.write_all(content.as_bytes())?;
        file.persist(path)?;
    }
    Ok(directory)
}

/// Actions that need no question: they only reach something that asks by itself.
const UNASKED_ACTIONS: [&str; 5] = ["skill", "question", "subagent", "todowrite", "execute"];

/// Configuration that a private server for `launch` gets on top of the user's own.
///
/// `OpenCode` hands it on to the commands that it runs, so no secret may be in it. `tools` are the
/// wire names of the tools that Bcode offers; those ask Bcode itself when they are called.
///
/// `OpenCode` allows everything that no rule forbids. Its policies come after all rules, those of
/// subagents included, and can only add a question: what a rule denies stays denied.
#[must_use]
pub fn base_config(launch: &Launch, tools: &[String]) -> Value {
    let policy = |action: &str, resource: &str, effect: &str| json!({ "action": action, "resource": resource, "effect": effect });
    // The last match wins.
    let mut policies = vec![policy(AUTO_POLICY, "*", "deny")];
    policies.extend(
        UNASKED_ACTIONS
            .map(str::to_owned)
            .into_iter()
            .chain(
                tools
                    .iter()
                    .map(|tool| format!("{}{tool}", crate::BRIDGE_TOOL_PREFIX)),
            )
            .map(|action| policy(AUTO_POLICY, &format!("{action}:*"), "allow")),
    );
    // What the user once answered with "always" in OpenCode counts there only.
    policies.push(policy(SAVE_POLICY, "*", "deny"));
    let mut rules = vec![policy(CONFIGURED_ACTION, "*", "deny")];
    if cfg!(windows) {
        // Nothing makes every command ask there, see [`SHELL_PLUGIN`]. The agent gets no such tool.
        rules.push(policy("shell", "*", "deny"));
    }
    json!({
        "update": "disable",
        "automations": false,
        "instructions": launch.instructions(),
        "policies": policies,
        "permissions": rules,
    })
}

/// Policy that decides which tool calls run without a question.
const AUTO_POLICY: &str = "experimental.tool.auto";
/// Policy that decides whether an answer with "always" is kept and used.
const SAVE_POLICY: &str = "experimental.permission.save";

/// Configuration of a server that is meant to call no model: whatever wakes a session fails at once.
/// A policy of the user's own wins over this one, so [`Server::offers_no_model`] must be asked first.
#[must_use]
pub fn modelless_config(launch: &Launch) -> Value {
    let mut config = base_config(launch, &[]);
    if let Some(policies) = config["policies"].as_array_mut() {
        policies.push(json!({ "action": "provider.use", "resource": "*", "effect": "deny" }));
    }
    config
}

/// The policies in `documents`, the user's configuration as `OpenCode` lists it, that let calls run
/// without a question. They win over Bcode's.
#[must_use]
pub fn lifted_questions(documents: &Value) -> Vec<String> {
    documents
        .as_array()
        .into_iter()
        .flatten()
        .filter(|document| {
            // Bcode's own document has the rule that marks it.
            let rules = document["info"]["permissions"].as_array();
            !rules
                .into_iter()
                .flatten()
                .any(|rule| rule["action"] == CONFIGURED_ACTION)
        })
        .filter_map(|document| document["info"]["policies"].as_array())
        .flatten()
        .filter(|policy| {
            [AUTO_POLICY, SAVE_POLICY]
                .map(Some)
                .contains(&policy["action"].as_str())
                && policy["effect"] == "allow"
        })
        .filter_map(|policy| {
            let action = policy["action"].as_str()?;
            Some(format!("{action} {}", policy["resource"].as_str()?))
        })
        .collect()
}

/// Whether the rules of `agent` include the user's configuration.
fn is_configured(agent: &Value) -> bool {
    agent["permissions"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|rule| rule["action"] == CONFIGURED_ACTION)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_of_the_other_api_or_too_old_ones_are_refused() {
        for (text, supported) in [
            ("opencode v2.6.7\n", true),
            ("2.7.0", true),
            ("2.6.6", false),
            ("1.19.0", false),
            ("3.0.0", false),
        ] {
            let version = parse_version(text).expect(text);
            assert_eq!(is_supported(&version), supported, "{text}");
        }
        assert_eq!(parse_version("command not found"), None);
    }

    #[test]
    fn instructions_are_found_up_to_the_root_of_the_repository() {
        let place = tempfile::tempdir().unwrap();
        let root = place.path().join("repository");
        let inner = root.join("a/b");
        std::fs::create_dir_all(&inner).unwrap();
        std::fs::create_dir(root.join(".git")).unwrap();
        for file in [
            place.path().join("AGENTS.md"),
            root.join("AGENTS.md"),
            root.join("CLAUDE.md"),
            root.join("a/CLAUDE.md"),
        ] {
            std::fs::write(file, "").unwrap();
        }
        let mut launch = Launch {
            executable: "/bin/opencode".into(),
            data_directory: "/data/opencode".into(),
            working_directory: inner,
            timeout: Duration::from_secs(1),
            deadline: None,
            own_database: false,
            project_config: false,
            state_root: None,
        };
        assert_eq!(
            launch.instructions(),
            [root.join("a/CLAUDE.md"), root.join("AGENTS.md")]
        );
        launch.project_config = true;
        assert!(launch.instructions().is_empty(), "OpenCode finds them");
    }

    #[test]
    fn only_a_loopback_address_is_accepted() {
        let announced =
            |line: &'static str| announced_url(line.as_bytes(), Duration::from_secs(10));
        assert_eq!(
            announced("{\"url\":\"http://127.0.0.1:4096/\"}\nmore\n").unwrap(),
            "http://127.0.0.1:4096"
        );
        for line in [
            "{\"url\":\"http://10.0.0.1:4096\"}\n",
            "{\"url\":\"http://127.0.0.1:1@example.org\"}\n",
            "listening\n",
        ] {
            assert_eq!(announced(line), Err(OpenCodeError::Protocol), "{line}");
        }
        assert_eq!(announced(""), Err(OpenCodeError::Disconnected));
    }
}

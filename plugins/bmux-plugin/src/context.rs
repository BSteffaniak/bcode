//! BMUX environment detection and bounded read-only CLI inspection.
//!
//! Environment detection reads only process (or injected) environment variables, never runs
//! subprocesses, and never exposes the secret `BMUX_SHELL_MARKER` token. Live CLI inspection
//! runs `bmux` with bounded output and timeouts, degrading gracefully when `bmux` is missing or
//! no BMUX server is running.

use std::collections::BTreeMap;
use std::io::Read as _;
#[cfg(test)]
use std::path::Path;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use serde::Deserialize;

use crate::contract::{
    BmuxPaneAgent, BmuxSession, BmuxTab, Capabilities, ContextResponse, EnvironmentContext,
    ListPaneAgentsResponse, ListSessionsResponse, ListTabsResponse, ServerAvailability,
};

/// The variable in which BMUX gives each program in a pane the pane's execution marker.
pub const MARKER_ENV: &str = "BMUX_SHELL_MARKER";

/// Environment variable set to `1` by BMUX's pane runtime.
pub const PANE_ENV: &str = "BMUX_PANE";
/// Environment variable carrying the pane UUID inside a BMUX pane.
pub const PANE_ID_ENV: &str = "BMUX_PANE_ID";
/// Terminal program identifier set by BMUX's pane runtime (`bmux`).
const TERM_PROGRAM_ENV: &str = "TERM_PROGRAM";
/// Terminal program version set by BMUX's pane runtime.
const TERM_PROGRAM_VERSION_ENV: &str = "TERM_PROGRAM_VERSION";
/// Named BMUX runtime instance.
const RUNTIME_NAME_ENV: &str = "BMUX_RUNTIME_NAME";
/// BMUX runtime directory.
const RUNTIME_DIR_ENV: &str = "BMUX_RUNTIME_DIR";
/// BMUX socket override.
const SOCKET_ENV: &str = "BMUX_SOCKET";
/// BMUX target override.
const TARGET_ENV: &str = "BMUX_TARGET";
/// BMUX slot name.
const SLOT_NAME_ENV: &str = "BMUX_SLOT_NAME";

/// Default per-command CLI timeout so inspection never hangs a session or tool call.
pub const DEFAULT_PROBE_TIMEOUT: Duration = Duration::from_millis(1_500);
/// Poll interval while waiting for a bounded CLI subprocess.
const POLL_INTERVAL: Duration = Duration::from_millis(10);
/// Maximum bytes read from a single CLI command's stdout or stderr.
const MAX_CLI_OUTPUT_BYTES: usize = 256 * 1024;
/// Maximum number of BMUX sessions returned in one response.
pub const MAX_SESSIONS: usize = 128;
/// Maximum number of BMUX tabs returned in one response.
pub const MAX_TABS: usize = 256;
/// Maximum number of BMUX pane agent entries returned in one response.
pub const MAX_PANE_AGENTS: usize = 256;
/// Maximum character length of normalized identifier/metadata fields.
const MAX_FIELD_CHARS: usize = 256;
/// Maximum character length of normalized agent status messages or error diagnostics.
const MAX_MESSAGE_CHARS: usize = 512;
/// Maximum length of user/caller-supplied selector inputs (`session`, `target`).
const MAX_SELECTOR_CHARS: usize = 128;

/// Whether `marker` is a valid non-empty BMUX shell marker token.
#[must_use]
pub fn is_valid_marker(marker: &str) -> bool {
    !marker.is_empty()
        && marker
            .bytes()
            .all(|byte| byte.is_ascii_graphic() && byte != b';')
}

/// Capabilities exposed by this `bmux/v1` service instance.
#[must_use]
pub const fn plugin_capabilities() -> Capabilities {
    Capabilities {
        context_detection: true,
        list_sessions: true,
        list_tabs: true,
        list_pane_agents: true,
        tui_status_reporting: cfg!(feature = "tui"),
    }
}

/// Detect BMUX environment context from the current process environment.
#[must_use]
pub fn detect_environment() -> EnvironmentContext {
    detect_environment_from(|key| std::env::var(key).ok())
}

/// Detect BMUX environment context from an environment lookup function.
///
/// Never includes the raw `BMUX_SHELL_MARKER` value in the returned snapshot.
#[must_use]
pub fn detect_environment_from<F>(mut lookup: F) -> EnvironmentContext
where
    F: FnMut(&str) -> Option<String>,
{
    let raw_pane = non_empty_trimmed(lookup(PANE_ENV));
    let pane_flag = raw_pane.as_deref().is_some_and(is_truthy_flag);
    let pane_id =
        non_empty_trimmed(lookup(PANE_ID_ENV)).map(|value| sanitize(&value, MAX_FIELD_CHARS));
    let has_shell_marker = lookup(MARKER_ENV).as_deref().is_some_and(is_valid_marker);

    let term_program_raw = non_empty_trimmed(lookup(TERM_PROGRAM_ENV));
    let is_bmux_term = term_program_raw
        .as_deref()
        .is_some_and(|value| value.eq_ignore_ascii_case("bmux"));
    let term_program = is_bmux_term.then(|| {
        sanitize(
            term_program_raw.as_deref().unwrap_or("bmux"),
            MAX_FIELD_CHARS,
        )
    });
    let term_program_version = if is_bmux_term {
        non_empty_trimmed(lookup(TERM_PROGRAM_VERSION_ENV))
            .map(|value| sanitize(&value, MAX_FIELD_CHARS))
    } else {
        None
    };

    let runtime_name =
        non_empty_trimmed(lookup(RUNTIME_NAME_ENV)).map(|value| sanitize(&value, MAX_FIELD_CHARS));
    let runtime_dir =
        non_empty_trimmed(lookup(RUNTIME_DIR_ENV)).map(|value| sanitize(&value, MAX_FIELD_CHARS));
    let socket =
        non_empty_trimmed(lookup(SOCKET_ENV)).map(|value| sanitize(&value, MAX_FIELD_CHARS));
    let target =
        non_empty_trimmed(lookup(TARGET_ENV)).map(|value| sanitize(&value, MAX_FIELD_CHARS));
    let slot_name =
        non_empty_trimmed(lookup(SLOT_NAME_ENV)).map(|value| sanitize(&value, MAX_FIELD_CHARS));

    let in_pane = pane_flag || pane_id.is_some() || has_shell_marker || is_bmux_term;
    let has_runtime_routing = runtime_name.is_some()
        || runtime_dir.is_some()
        || socket.is_some()
        || target.is_some()
        || slot_name.is_some();
    let detected = in_pane || has_runtime_routing;

    let nested_multiplexer = if detected {
        detect_nested_multiplexer(&mut lookup)
    } else {
        None
    };

    EnvironmentContext {
        detected,
        in_pane,
        pane_id,
        has_shell_marker,
        term_program,
        term_program_version,
        runtime_name,
        runtime_dir,
        socket,
        target,
        slot_name,
        nested_multiplexer,
    }
}

fn detect_nested_multiplexer<F>(lookup: &mut F) -> Option<String>
where
    F: FnMut(&str) -> Option<String>,
{
    for (env_name, label) in [
        ("TMUX", "tmux"),
        ("STY", "screen"),
        ("ZELLIJ", "zellij"),
        ("ZELLIJ_SESSION_NAME", "zellij"),
    ] {
        if non_empty_trimmed(lookup(env_name)).is_some() {
            return Some(label.to_owned());
        }
    }
    None
}

fn is_truthy_flag(value: &str) -> bool {
    !matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "" | "0" | "false" | "no" | "off"
    )
}

fn non_empty_trimmed(value: Option<String>) -> Option<String> {
    value
        .map(|text| text.trim().to_owned())
        .filter(|text| !text.is_empty())
}

/// Validate a caller-supplied BMUX selector (`session` or `target`) before passing it to the CLI.
///
/// Rejects blank strings, leading `-` (preventing option injection), control characters, and
/// oversized inputs.
///
/// # Errors
///
/// Returns an error message describing why `value` is not a valid selector.
pub fn validate_selector(field: &str, value: &str) -> Result<String, String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(format!("{field} must not be empty"));
    }
    if trimmed.chars().count() > MAX_SELECTOR_CHARS {
        return Err(format!(
            "{field} exceeds maximum length of {MAX_SELECTOR_CHARS} characters"
        ));
    }
    if trimmed.starts_with('-') {
        return Err(format!("{field} must not start with '-'"));
    }
    if trimmed.chars().any(char::is_control) {
        return Err(format!("{field} must not contain control characters"));
    }
    Ok(trimmed.to_owned())
}

/// Runtime source for BMUX environment detection and CLI inspection.
///
/// Production uses the host process environment and `bmux` from `PATH`. Tests can inject a
/// deterministic environment map and executable path.
#[derive(Debug, Clone)]
pub struct BmuxRuntime {
    environment: EnvironmentSource,
    program: PathBuf,
    timeout: Duration,
}

#[derive(Debug, Clone)]
enum EnvironmentSource {
    Process,
    Fixed(BTreeMap<String, String>),
}

impl Default for BmuxRuntime {
    fn default() -> Self {
        Self {
            environment: EnvironmentSource::Process,
            program: PathBuf::from("bmux"),
            timeout: DEFAULT_PROBE_TIMEOUT,
        }
    }
}

impl BmuxRuntime {
    /// Construct a runtime backed by a fixed environment map and explicit `bmux` executable path.
    #[must_use]
    pub fn fixed(
        env: BTreeMap<String, String>,
        program: impl Into<PathBuf>,
        timeout: Duration,
    ) -> Self {
        Self {
            environment: EnvironmentSource::Fixed(env),
            program: program.into(),
            timeout,
        }
    }

    /// Detect BMUX environment context without spawning any subprocesses.
    #[must_use]
    pub fn detect_environment(&self) -> EnvironmentContext {
        match &self.environment {
            EnvironmentSource::Process => detect_environment(),
            EnvironmentSource::Fixed(env) => detect_environment_from(|key| env.get(key).cloned()),
        }
    }

    /// Detect BMUX environment context and optionally probe the local BMUX CLI/server.
    ///
    /// # Errors
    ///
    /// Returns an error when `target` is invalid.
    pub fn detect_context(
        &self,
        probe_server: bool,
        target: Option<&str>,
    ) -> Result<ContextResponse, String> {
        let validated_target = target
            .map(|value| validate_selector("target", value))
            .transpose()?;
        let environment = self.detect_environment();
        let availability = if probe_server {
            Some(self.probe_server_availability(validated_target.as_deref()))
        } else {
            None
        };
        Ok(ContextResponse {
            environment,
            availability,
            capabilities: plugin_capabilities(),
        })
    }

    /// Probe BMUX CLI and server availability via `bmux server status --json`.
    #[must_use]
    pub fn probe_server_availability(&self, target: Option<&str>) -> ServerAvailability {
        let mut args = target_args(target);
        args.extend(["server", "status", "--json"]);
        match self.run_cli(&args) {
            CliOutcome::Missing => ServerAvailability {
                cli_available: false,
                server_running: false,
                cli_build: None,
                unavailable_reason: Some("bmux CLI is not installed or not in PATH".to_owned()),
            },
            CliOutcome::TimedOut => ServerAvailability {
                cli_available: true,
                server_running: false,
                cli_build: None,
                unavailable_reason: Some("bmux server status timed out".to_owned()),
            },
            CliOutcome::SpawnError(message) => ServerAvailability {
                cli_available: false,
                server_running: false,
                cli_build: None,
                unavailable_reason: Some(sanitize(&message, MAX_MESSAGE_CHARS)),
            },
            CliOutcome::Exited {
                success,
                stdout,
                stderr,
            } => {
                if let Ok(parsed) = serde_json::from_slice::<RawServerStatus>(&stdout) {
                    let unavailable_reason = if parsed.running {
                        None
                    } else {
                        Some("BMUX server is not running".to_owned())
                    };
                    return ServerAvailability {
                        cli_available: true,
                        server_running: parsed.running,
                        cli_build: parsed
                            .cli_build
                            .map(|value| sanitize(&value, MAX_FIELD_CHARS))
                            .filter(|value| !value.is_empty()),
                        unavailable_reason,
                    };
                }
                let reason = if success {
                    "bmux server status returned unrecognized JSON".to_owned()
                } else {
                    cli_failure_reason("bmux server status failed", &stderr, &stdout)
                };
                ServerAvailability {
                    cli_available: true,
                    server_running: false,
                    cli_build: None,
                    unavailable_reason: Some(reason),
                }
            }
        }
    }

    /// List live BMUX sessions via `bmux list-sessions --json`.
    ///
    /// # Errors
    ///
    /// Returns an error when `target` is invalid.
    pub fn list_sessions(&self, target: Option<&str>) -> Result<ListSessionsResponse, String> {
        let validated_target = target
            .map(|value| validate_selector("target", value))
            .transpose()?;
        let availability = self.probe_server_availability(validated_target.as_deref());
        if !availability.server_running {
            return Ok(ListSessionsResponse {
                availability,
                sessions: Vec::new(),
                truncated: false,
            });
        }
        Ok(self.list_sessions_with_availability(validated_target.as_deref(), availability))
    }

    /// List live BMUX sessions assuming `availability` already verified `server_running`.
    #[must_use]
    pub fn list_sessions_with_availability(
        &self,
        target: Option<&str>,
        mut availability: ServerAvailability,
    ) -> ListSessionsResponse {
        let mut args = target_args(target);
        args.extend(["list-sessions", "--json"]);
        match self.run_cli(&args) {
            CliOutcome::Exited {
                success: true,
                stdout,
                ..
            } => match parse_sessions_json(&stdout) {
                Ok((sessions, truncated)) => ListSessionsResponse {
                    availability,
                    sessions,
                    truncated,
                },
                Err(reason) => {
                    availability.unavailable_reason = Some(reason);
                    ListSessionsResponse {
                        availability,
                        sessions: Vec::new(),
                        truncated: false,
                    }
                }
            },
            other => {
                apply_cli_failure(&mut availability, "bmux list-sessions", other);
                ListSessionsResponse {
                    availability,
                    sessions: Vec::new(),
                    truncated: false,
                }
            }
        }
    }

    /// List live BMUX tabs via `bmux list-tabs --json`.
    ///
    /// # Errors
    ///
    /// Returns an error when `session` or `target` is invalid.
    pub fn list_tabs(
        &self,
        session: Option<&str>,
        target: Option<&str>,
    ) -> Result<ListTabsResponse, String> {
        let validated_session = session
            .map(|value| validate_selector("session", value))
            .transpose()?;
        let validated_target = target
            .map(|value| validate_selector("target", value))
            .transpose()?;
        let availability = self.probe_server_availability(validated_target.as_deref());
        if !availability.server_running {
            return Ok(ListTabsResponse {
                availability,
                tabs: Vec::new(),
                truncated: false,
            });
        }
        Ok(self.list_tabs_with_availability(
            validated_session.as_deref(),
            validated_target.as_deref(),
            availability,
        ))
    }

    /// List live BMUX tabs assuming `availability` already verified `server_running`.
    #[must_use]
    pub fn list_tabs_with_availability(
        &self,
        session: Option<&str>,
        target: Option<&str>,
        mut availability: ServerAvailability,
    ) -> ListTabsResponse {
        let mut args = target_args(target);
        args.push("list-tabs");
        if let Some(session) = session {
            args.extend(["--session", session]);
        }
        args.push("--json");
        match self.run_cli(&args) {
            CliOutcome::Exited {
                success: true,
                stdout,
                ..
            } => match parse_tabs_json(&stdout) {
                Ok((tabs, truncated)) => ListTabsResponse {
                    availability,
                    tabs,
                    truncated,
                },
                Err(reason) => {
                    availability.unavailable_reason = Some(reason);
                    ListTabsResponse {
                        availability,
                        tabs: Vec::new(),
                        truncated: false,
                    }
                }
            },
            other => {
                apply_cli_failure(&mut availability, "bmux list-tabs", other);
                ListTabsResponse {
                    availability,
                    tabs: Vec::new(),
                    truncated: false,
                }
            }
        }
    }

    /// List live BMUX pane agent states via `bmux agents status --json`.
    ///
    /// # Errors
    ///
    /// Returns an error when `target` is invalid.
    pub fn list_pane_agents(&self, target: Option<&str>) -> Result<ListPaneAgentsResponse, String> {
        let validated_target = target
            .map(|value| validate_selector("target", value))
            .transpose()?;
        let availability = self.probe_server_availability(validated_target.as_deref());
        if !availability.server_running {
            return Ok(ListPaneAgentsResponse {
                availability,
                panes: Vec::new(),
                truncated: false,
            });
        }
        Ok(self.list_pane_agents_with_availability(validated_target.as_deref(), availability))
    }

    /// List live BMUX pane agent states assuming `availability` already verified `server_running`.
    #[must_use]
    pub fn list_pane_agents_with_availability(
        &self,
        target: Option<&str>,
        mut availability: ServerAvailability,
    ) -> ListPaneAgentsResponse {
        let mut args = target_args(target);
        args.extend(["agents", "status", "--json"]);
        match self.run_cli(&args) {
            CliOutcome::Exited {
                success: true,
                stdout,
                ..
            } => match parse_pane_agents_json(&stdout) {
                Ok((panes, truncated)) => ListPaneAgentsResponse {
                    availability,
                    panes,
                    truncated,
                },
                Err(reason) => {
                    availability.unavailable_reason = Some(reason);
                    ListPaneAgentsResponse {
                        availability,
                        panes: Vec::new(),
                        truncated: false,
                    }
                }
            },
            other => {
                apply_cli_failure(&mut availability, "bmux agents status", other);
                ListPaneAgentsResponse {
                    availability,
                    panes: Vec::new(),
                    truncated: false,
                }
            }
        }
    }

    fn run_cli(&self, args: &[&str]) -> CliOutcome {
        let mut command = Command::new(&self.program);
        command
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let EnvironmentSource::Fixed(env) = &self.environment {
            command.env_clear();
            if let Some(path) = std::env::var_os("PATH") {
                command.env("PATH", path);
            }
            for (key, value) in env {
                command.env(key, value);
            }
        }
        run_bounded_command(&mut command, self.timeout)
    }
}

fn target_args(target: Option<&str>) -> Vec<&str> {
    target.map_or_else(Vec::new, |target| vec!["--target", target])
}

fn apply_cli_failure(availability: &mut ServerAvailability, operation: &str, outcome: CliOutcome) {
    match outcome {
        CliOutcome::Missing => {
            availability.cli_available = false;
            availability.server_running = false;
            availability.unavailable_reason =
                Some("bmux CLI is not installed or not in PATH".to_owned());
        }
        CliOutcome::TimedOut => {
            availability.unavailable_reason = Some(format!("{operation} timed out"));
        }
        CliOutcome::SpawnError(message) => {
            availability.cli_available = false;
            availability.server_running = false;
            availability.unavailable_reason = Some(sanitize(&message, MAX_MESSAGE_CHARS));
        }
        CliOutcome::Exited { stderr, stdout, .. } => {
            availability.unavailable_reason = Some(cli_failure_reason(
                &format!("{operation} failed"),
                &stderr,
                &stdout,
            ));
        }
    }
}

enum CliOutcome {
    Missing,
    TimedOut,
    SpawnError(String),
    Exited {
        success: bool,
        stdout: Vec<u8>,
        stderr: Vec<u8>,
    },
}

fn run_bounded_command(command: &mut Command, timeout: Duration) -> CliOutcome {
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return CliOutcome::Missing,
        Err(error) => return CliOutcome::SpawnError(format!("failed to invoke bmux: {error}")),
    };

    let stdout_rx = spawn_bounded_reader(child.stdout.take());
    let stderr_rx = spawn_bounded_reader(child.stderr.take());
    let deadline = Instant::now() + timeout;

    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                let wait = remaining.max(Duration::from_millis(100));
                let stdout = stdout_rx.recv_timeout(wait).unwrap_or_default();
                let stderr = stderr_rx.recv_timeout(wait).unwrap_or_default();
                return CliOutcome::Exited {
                    success: status.success(),
                    stdout,
                    stderr,
                };
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return CliOutcome::TimedOut;
                }
                thread::sleep(POLL_INTERVAL);
            }
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                return CliOutcome::SpawnError(format!("failed waiting for bmux: {error}"));
            }
        }
    }
}

fn spawn_bounded_reader<R>(stream: Option<R>) -> mpsc::Receiver<Vec<u8>>
where
    R: std::io::Read + Send + 'static,
{
    let (tx, rx) = mpsc::channel();
    let Some(stream) = stream else {
        let _ = tx.send(Vec::new());
        return rx;
    };
    thread::spawn(move || {
        let mut buffer = Vec::new();
        let _ = stream
            .take(MAX_CLI_OUTPUT_BYTES as u64)
            .read_to_end(&mut buffer);
        let _ = tx.send(buffer);
    });
    rx
}

fn cli_failure_reason(fallback: &str, stderr: &[u8], stdout: &[u8]) -> String {
    let raw = if stderr.is_empty() {
        String::from_utf8_lossy(stdout)
    } else {
        String::from_utf8_lossy(stderr)
    };
    let clean = sanitize(&raw, MAX_MESSAGE_CHARS);
    if clean.is_empty() {
        fallback.to_owned()
    } else {
        clean
    }
}

/// Normalize untrusted text to a single control-free line bounded to `max_chars`.
#[must_use]
pub fn sanitize(text: &str, max_chars: usize) -> String {
    text.chars()
        .map(|character| {
            if character.is_control() {
                ' '
            } else {
                character
            }
        })
        .take(max_chars)
        .collect::<String>()
        .trim()
        .to_owned()
}

/// Raw JSON shape from `bmux server status --json`.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct RawServerStatus {
    running: bool,
    cli_build: Option<String>,
}

/// Raw JSON shape from `bmux list-sessions --json`.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct RawSession {
    id: String,
    name: Option<String>,
    client_count: u32,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum RawSessionsPayload {
    List(Vec<RawSession>),
    Wrapped { sessions: Vec<RawSession> },
}

fn parse_sessions_json(stdout: &[u8]) -> Result<(Vec<BmuxSession>, bool), String> {
    let payload: RawSessionsPayload = serde_json::from_slice(stdout)
        .map_err(|_| "bmux list-sessions returned unrecognized JSON".to_owned())?;
    let raw = match payload {
        RawSessionsPayload::List(list) | RawSessionsPayload::Wrapped { sessions: list } => list,
    };
    let truncated = raw.len() > MAX_SESSIONS;
    let sessions = raw
        .into_iter()
        .take(MAX_SESSIONS)
        .filter_map(|item| {
            let id = sanitize(&item.id, MAX_FIELD_CHARS);
            if id.is_empty() {
                return None;
            }
            Some(BmuxSession {
                id,
                name: item
                    .name
                    .map(|name| sanitize(&name, MAX_FIELD_CHARS))
                    .filter(|name| !name.is_empty()),
                client_count: item.client_count,
            })
        })
        .collect();
    Ok((sessions, truncated))
}

/// Raw JSON shape from `bmux list-tabs --json`.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct RawTab {
    id: String,
    name: String,
    active: bool,
    workspace: String,
    workspace_id: String,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum RawTabsPayload {
    Wrapped { tabs: Vec<RawTab> },
    List(Vec<RawTab>),
}

fn parse_tabs_json(stdout: &[u8]) -> Result<(Vec<BmuxTab>, bool), String> {
    let payload: RawTabsPayload = serde_json::from_slice(stdout)
        .map_err(|_| "bmux list-tabs returned unrecognized JSON".to_owned())?;
    let raw = match payload {
        RawTabsPayload::Wrapped { tabs } | RawTabsPayload::List(tabs) => tabs,
    };
    let truncated = raw.len() > MAX_TABS;
    let tabs = raw
        .into_iter()
        .take(MAX_TABS)
        .filter_map(|item| {
            let id = sanitize(&item.id, MAX_FIELD_CHARS);
            if id.is_empty() {
                return None;
            }
            Some(BmuxTab {
                id,
                name: sanitize(&item.name, MAX_FIELD_CHARS),
                active: item.active,
                workspace: sanitize(&item.workspace, MAX_FIELD_CHARS),
                workspace_id: sanitize(&item.workspace_id, MAX_FIELD_CHARS),
            })
        })
        .collect();
    Ok((tabs, truncated))
}

/// Raw JSON shape from `bmux agents status --json`.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct RawPaneAgent {
    session_id: String,
    pane_id: String,
    agent: String,
    state: String,
    source: String,
    message: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum RawPaneAgentsPayload {
    Wrapped { panes: Vec<RawPaneAgent> },
    List(Vec<RawPaneAgent>),
}

fn parse_pane_agents_json(stdout: &[u8]) -> Result<(Vec<BmuxPaneAgent>, bool), String> {
    let payload: RawPaneAgentsPayload = serde_json::from_slice(stdout)
        .map_err(|_| "bmux agents status returned unrecognized JSON".to_owned())?;
    let raw = match payload {
        RawPaneAgentsPayload::Wrapped { panes } | RawPaneAgentsPayload::List(panes) => panes,
    };
    let truncated = raw.len() > MAX_PANE_AGENTS;
    let panes = raw
        .into_iter()
        .take(MAX_PANE_AGENTS)
        .filter_map(|item| {
            let pane_id = sanitize(&item.pane_id, MAX_FIELD_CHARS);
            if pane_id.is_empty() {
                return None;
            }
            Some(BmuxPaneAgent {
                session_id: sanitize(&item.session_id, MAX_FIELD_CHARS),
                pane_id,
                agent: sanitize(&item.agent, MAX_FIELD_CHARS),
                state: sanitize(&item.state, MAX_FIELD_CHARS),
                source: sanitize(&item.source, MAX_FIELD_CHARS),
                message: item
                    .message
                    .map(|msg| sanitize(&msg, MAX_MESSAGE_CHARS))
                    .filter(|msg| !msg.is_empty()),
            })
        })
        .collect();
    Ok((panes, truncated))
}

/// Check if an absolute path is an executable file (used only in tests if needed).
#[cfg(test)]
pub(crate) fn path_exists(path: &Path) -> bool {
    path.exists()
}

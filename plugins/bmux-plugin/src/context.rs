//! BMUX environment detection and bounded non-mutating CLI inspection.
//!
//! Environment detection reads only process (or injected) environment variables, never runs
//! subprocesses, and never exposes the secret `BMUX_SHELL_MARKER` token. On Unix, live CLI
//! inspection probes via non-mutating BMUX queries (`list-sessions`, `list-tabs`, `agents status`
//! — never `server status`, which cleans up stale local PID/runtime files), strips
//! `BMUX_SHELL_MARKER` from child environments, returns strictly allowlisted failure diagnostics,
//! honors cancellation between and during bounded non-blocking pipe drains, and terminates the
//! child process group on cancellation, timeout, or setup failure. On non-Unix platforms, live CLI
//! inspection fails closed as unsupported while environment detection and TUI reporting remain
//! available.

use std::collections::BTreeMap;
#[cfg(all(test, unix))]
use std::path::Path;
use std::path::PathBuf;
#[cfg(unix)]
use std::process::{Command, Stdio};
#[cfg(unix)]
use std::thread;
use std::time::Duration;
#[cfg(unix)]
use std::time::Instant;

use bmux_plugin_sdk::ServiceCancellation;
#[cfg(unix)]
use serde::Deserialize;

#[cfg(unix)]
use crate::contract::{BmuxPaneAgent, BmuxSession, BmuxTab};
use crate::contract::{
    Capabilities, ContextResponse, EnvironmentContext, ListPaneAgentsResponse,
    ListSessionsResponse, ListTabsResponse, ServerAvailability,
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
#[cfg(unix)]
const POLL_INTERVAL: Duration = Duration::from_millis(10);
/// Bounded grace window to drain remaining pipe bytes after the direct child exits.
#[cfg(unix)]
const POST_EXIT_DRAIN_GRACE: Duration = Duration::from_millis(50);
/// Maximum non-blocking `read()` calls per drain pass so sustained output never starves timeout or
/// cancellation checks.
#[cfg(unix)]
const MAX_DRAIN_READS_PER_PASS: usize = 16;
/// Maximum bytes read from a single CLI command's stdout or stderr.
pub const MAX_CLI_OUTPUT_BYTES: usize = 256 * 1024;
/// Maximum number of BMUX sessions returned in one response.
pub const MAX_SESSIONS: usize = 128;
/// Maximum number of BMUX tabs returned in one response.
pub const MAX_TABS: usize = 256;
/// Maximum number of BMUX pane agent entries returned in one response.
pub const MAX_PANE_AGENTS: usize = 256;
/// Maximum character length of normalized identifier/metadata fields.
const MAX_FIELD_CHARS: usize = 256;
/// Maximum character length of normalized agent status messages.
#[cfg(unix)]
const MAX_MESSAGE_CHARS: usize = 512;
/// Maximum length of user/caller-supplied selector inputs (`session`, `target`).
const MAX_SELECTOR_CHARS: usize = 128;

/// Error returned by [`BmuxRuntime`] queries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RuntimeError {
    /// Caller supplied an invalid selector or argument.
    InvalidRequest(String),
    /// The operation was cancelled before or during execution.
    Cancelled,
}

impl RuntimeError {
    /// Stable error code for plugin service responses.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::InvalidRequest(_) => "invalid_request",
            Self::Cancelled => "cancelled",
        }
    }

    /// Consume into a human-readable, secret-safe error message.
    #[must_use]
    pub fn into_message(self) -> String {
        match self {
            Self::InvalidRequest(message) => message,
            Self::Cancelled => "bmux inspection cancelled".to_owned(),
        }
    }
}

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
        list_sessions: cfg!(unix),
        list_tabs: cfg!(unix),
        list_pane_agents: cfg!(unix),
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
    #[cfg_attr(not(unix), allow(dead_code))]
    program: PathBuf,
    #[cfg_attr(not(unix), allow(dead_code))]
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

#[cfg(unix)]
type ListParser<T> = fn(&[u8]) -> Result<(Vec<T>, bool), String>;

struct ParsedQueryResult<T> {
    availability: ServerAvailability,
    items: Vec<T>,
    truncated: bool,
    output_truncated: bool,
    query_error: Option<String>,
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

    /// Detect BMUX environment context and optionally probe the local BMUX CLI/server using the
    /// non-mutating `bmux list-sessions --json` query.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::InvalidRequest`] when `target` is invalid, or
    /// [`RuntimeError::Cancelled`] when `cancellation` triggers.
    pub fn detect_context(
        &self,
        probe_server: bool,
        target: Option<&str>,
        cancellation: &ServiceCancellation,
    ) -> Result<ContextResponse, RuntimeError> {
        let validated_target = target
            .map(|value| validate_selector("target", value))
            .transpose()
            .map_err(RuntimeError::InvalidRequest)?;
        if cancellation.is_cancelled() {
            return Err(RuntimeError::Cancelled);
        }
        let environment = self.detect_environment();
        let availability = if probe_server {
            Some(self.probe_server_availability(validated_target.as_deref(), cancellation)?)
        } else {
            None
        };
        Ok(ContextResponse {
            environment,
            availability,
            capabilities: plugin_capabilities(),
        })
    }

    /// Probe BMUX CLI and server availability via the non-mutating `bmux list-sessions --json`
    /// command (avoiding `bmux server status`, which removes stale local PID/runtime files).
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::Cancelled`] when `cancellation` triggers.
    pub fn probe_server_availability(
        &self,
        target: Option<&str>,
        cancellation: &ServiceCancellation,
    ) -> Result<ServerAvailability, RuntimeError> {
        Ok(self
            .list_sessions_validated(target, cancellation)?
            .availability)
    }

    /// List live BMUX sessions via `bmux list-sessions --json`.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::InvalidRequest`] when `target` is invalid, or
    /// [`RuntimeError::Cancelled`] when `cancellation` triggers.
    pub fn list_sessions(
        &self,
        target: Option<&str>,
        cancellation: &ServiceCancellation,
    ) -> Result<ListSessionsResponse, RuntimeError> {
        let validated_target = target
            .map(|value| validate_selector("target", value))
            .transpose()
            .map_err(RuntimeError::InvalidRequest)?;
        self.list_sessions_validated(validated_target.as_deref(), cancellation)
    }

    /// List live BMUX sessions assuming `target` has already been validated.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::Cancelled`] when `cancellation` triggers.
    pub fn list_sessions_validated(
        &self,
        target: Option<&str>,
        cancellation: &ServiceCancellation,
    ) -> Result<ListSessionsResponse, RuntimeError> {
        #[cfg(unix)]
        let result = {
            let mut args = target_args(target);
            args.extend(["list-sessions", "--json"]);
            self.run_list_query(
                &args,
                "bmux list-sessions",
                true,
                cancellation,
                parse_sessions_json,
            )?
        };
        #[cfg(not(unix))]
        let result = {
            let _ = target;
            unsupported_list_query(cancellation)?
        };
        Ok(ListSessionsResponse {
            availability: result.availability,
            sessions: result.items,
            truncated: result.truncated,
            output_truncated: result.output_truncated,
            query_error: result.query_error,
        })
    }

    /// List live BMUX tabs via `bmux list-tabs --json`.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::InvalidRequest`] when `session` or `target` is invalid, or
    /// [`RuntimeError::Cancelled`] when `cancellation` triggers.
    pub fn list_tabs(
        &self,
        session: Option<&str>,
        target: Option<&str>,
        cancellation: &ServiceCancellation,
    ) -> Result<ListTabsResponse, RuntimeError> {
        let validated_session = session
            .map(|value| validate_selector("session", value))
            .transpose()
            .map_err(RuntimeError::InvalidRequest)?;
        let validated_target = target
            .map(|value| validate_selector("target", value))
            .transpose()
            .map_err(RuntimeError::InvalidRequest)?;
        self.list_tabs_validated(
            validated_session.as_deref(),
            validated_target.as_deref(),
            cancellation,
        )
    }

    /// List live BMUX tabs assuming `session` and `target` have already been validated.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::Cancelled`] when `cancellation` triggers.
    pub fn list_tabs_validated(
        &self,
        session: Option<&str>,
        target: Option<&str>,
        cancellation: &ServiceCancellation,
    ) -> Result<ListTabsResponse, RuntimeError> {
        #[cfg(unix)]
        let result = {
            let mut args = target_args(target);
            args.push("list-tabs");
            if let Some(session) = session {
                args.extend(["--session", session]);
            }
            args.push("--json");
            self.run_list_query(
                &args,
                "bmux list-tabs",
                false,
                cancellation,
                parse_tabs_json,
            )?
        };
        #[cfg(not(unix))]
        let result = {
            let _ = (session, target);
            unsupported_list_query(cancellation)?
        };
        Ok(ListTabsResponse {
            availability: result.availability,
            tabs: result.items,
            truncated: result.truncated,
            output_truncated: result.output_truncated,
            query_error: result.query_error,
        })
    }

    /// List live BMUX pane agent states via `bmux agents status --json`.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::InvalidRequest`] when `target` is invalid, or
    /// [`RuntimeError::Cancelled`] when `cancellation` triggers.
    pub fn list_pane_agents(
        &self,
        target: Option<&str>,
        cancellation: &ServiceCancellation,
    ) -> Result<ListPaneAgentsResponse, RuntimeError> {
        let validated_target = target
            .map(|value| validate_selector("target", value))
            .transpose()
            .map_err(RuntimeError::InvalidRequest)?;
        self.list_pane_agents_validated(validated_target.as_deref(), cancellation)
    }

    /// List live BMUX pane agent states assuming `target` has already been validated.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::Cancelled`] when `cancellation` triggers.
    pub fn list_pane_agents_validated(
        &self,
        target: Option<&str>,
        cancellation: &ServiceCancellation,
    ) -> Result<ListPaneAgentsResponse, RuntimeError> {
        #[cfg(unix)]
        let result = {
            let mut args = target_args(target);
            args.extend(["agents", "status", "--json"]);
            self.run_list_query(
                &args,
                "bmux agents status",
                false,
                cancellation,
                parse_pane_agents_json,
            )?
        };
        #[cfg(not(unix))]
        let result = {
            let _ = target;
            unsupported_list_query(cancellation)?
        };
        Ok(ListPaneAgentsResponse {
            availability: result.availability,
            panes: result.items,
            truncated: result.truncated,
            output_truncated: result.output_truncated,
            query_error: result.query_error,
        })
    }

    #[cfg(unix)]
    fn run_list_query<T>(
        &self,
        args: &[&str],
        operation: &str,
        suppress_unreachable_error: bool,
        cancellation: &ServiceCancellation,
        parse: ListParser<T>,
    ) -> Result<ParsedQueryResult<T>, RuntimeError> {
        if cancellation.is_cancelled() {
            return Err(RuntimeError::Cancelled);
        }
        match self.run_cli(args, cancellation) {
            CliOutcome::Cancelled => Err(RuntimeError::Cancelled),
            CliOutcome::Missing => {
                let availability = unavailable_missing();
                let query_error = if suppress_unreachable_error {
                    None
                } else {
                    availability.unavailable_reason.clone()
                };
                Ok(empty_query_result(availability, false, query_error))
            }
            CliOutcome::TimedOut => {
                let reason = format!("{operation} timed out");
                Ok(empty_query_result(
                    unavailable_with_reason(true, false, &reason),
                    false,
                    Some(reason),
                ))
            }
            CliOutcome::SpawnError(reason) => Ok(empty_query_result(
                unavailable_with_reason(false, false, &reason),
                false,
                Some(reason),
            )),
            CliOutcome::Exited {
                success,
                exit_code,
                stdout,
                stderr,
                stdout_truncated,
            } => Ok(decode_cli_exit(
                operation,
                success,
                exit_code,
                &stdout,
                &stderr,
                stdout_truncated,
                suppress_unreachable_error,
                parse,
            )),
        }
    }

    #[cfg(unix)]
    fn run_cli(&self, args: &[&str], cancellation: &ServiceCancellation) -> CliOutcome {
        if cancellation.is_cancelled() {
            return CliOutcome::Cancelled;
        }
        let mut command = Command::new(&self.program);
        command
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        match &self.environment {
            EnvironmentSource::Process => {
                // Never pass the secret pane marker into child inspection commands.
                command.env_remove(MARKER_ENV);
            }
            EnvironmentSource::Fixed(env) => {
                command.env_clear();
                if let Some(path) = std::env::var_os("PATH") {
                    command.env("PATH", path);
                }
                for (key, value) in env {
                    if key != MARKER_ENV {
                        command.env(key, value);
                    }
                }
                command.env_remove(MARKER_ENV);
            }
        }
        run_bounded_command(&mut command, self.timeout, cancellation)
    }
}

#[cfg(not(unix))]
fn unsupported_list_query<T>(
    cancellation: &ServiceCancellation,
) -> Result<ParsedQueryResult<T>, RuntimeError> {
    if cancellation.is_cancelled() {
        return Err(RuntimeError::Cancelled);
    }
    let reason = "live BMUX CLI inspection is only supported on Unix platforms".to_owned();
    Ok(empty_query_result(
        unavailable_with_reason(false, false, &reason),
        false,
        Some(reason),
    ))
}

/// Decode a finished CLI invocation into a [`ParsedQueryResult`].
///
/// `server_running` is set to `true` only on positive evidence of a valid parsed BMUX server
/// response (never on unrecognized non-zero exit codes, truncated output, or malformed JSON).
#[cfg(unix)]
#[allow(clippy::too_many_arguments)]
fn decode_cli_exit<T>(
    operation: &str,
    success: bool,
    exit_code: Option<i32>,
    stdout: &[u8],
    stderr: &[u8],
    stdout_truncated: bool,
    suppress_unreachable_error: bool,
    parse: ListParser<T>,
) -> ParsedQueryResult<T> {
    if stdout_truncated {
        let reason = format!("{operation} output exceeded byte limit");
        return empty_query_result(
            unavailable_with_reason(true, false, &reason),
            true,
            Some(reason),
        );
    }
    if success {
        return match parse(stdout) {
            Ok((items, truncated)) => ParsedQueryResult {
                availability: running_availability(),
                items,
                truncated,
                output_truncated: false,
                query_error: None,
            },
            Err(reason) => empty_query_result(
                unavailable_with_reason(true, false, &reason),
                false,
                Some(reason),
            ),
        };
    }
    let classified = classify_cli_failure(operation, exit_code, stderr, stdout);
    let query_error = if suppress_unreachable_error && classified.server_unreachable {
        None
    } else {
        Some(classified.reason.clone())
    };
    empty_query_result(
        unavailable_with_reason(true, false, &classified.reason),
        false,
        query_error,
    )
}

const fn empty_query_result<T>(
    availability: ServerAvailability,
    output_truncated: bool,
    query_error: Option<String>,
) -> ParsedQueryResult<T> {
    ParsedQueryResult {
        availability,
        items: Vec::new(),
        truncated: output_truncated,
        output_truncated,
        query_error,
    }
}

#[cfg(unix)]
const fn running_availability() -> ServerAvailability {
    ServerAvailability {
        cli_available: true,
        server_running: true,
        cli_build: None,
        unavailable_reason: None,
    }
}

#[cfg(unix)]
fn unavailable_missing() -> ServerAvailability {
    ServerAvailability {
        cli_available: false,
        server_running: false,
        cli_build: None,
        unavailable_reason: Some("bmux CLI is not installed or not in PATH".to_owned()),
    }
}

fn unavailable_with_reason(
    cli_available: bool,
    server_running: bool,
    reason: &str,
) -> ServerAvailability {
    ServerAvailability {
        cli_available,
        server_running,
        cli_build: None,
        unavailable_reason: Some(reason.to_owned()),
    }
}

#[cfg(unix)]
fn target_args(target: Option<&str>) -> Vec<&str> {
    target.map_or_else(Vec::new, |target| vec!["--target", target])
}

#[cfg(unix)]
struct ClassifiedFailure {
    server_unreachable: bool,
    reason: String,
}

/// Classify a failing CLI invocation into a strictly allowlisted, secret-safe diagnostic.
///
/// Raw bytes from `stderr` and `stdout` are inspected only to select a static category and are
/// never copied into the returned message.
#[cfg(unix)]
fn classify_cli_failure(
    operation: &str,
    exit_code: Option<i32>,
    stderr: &[u8],
    stdout: &[u8],
) -> ClassifiedFailure {
    let stderr_lower = String::from_utf8_lossy(stderr).to_ascii_lowercase();
    let stdout_lower = String::from_utf8_lossy(stdout).to_ascii_lowercase();
    let contains = |needle: &str| stderr_lower.contains(needle) || stdout_lower.contains(needle);

    if contains("server is not running")
        || contains("ipc endpoint unavailable")
        || contains("connection refused")
        || contains("not running")
        || contains("socket not found")
    {
        return ClassifiedFailure {
            server_unreachable: true,
            reason: "BMUX server is not running".to_owned(),
        };
    }
    if contains("timed out") || contains("timeout") {
        return ClassifiedFailure {
            server_unreachable: false,
            reason: format!("{operation} timed out"),
        };
    }
    if contains("ambiguous") {
        return ClassifiedFailure {
            server_unreachable: false,
            reason: format!("{operation}: selector matched multiple BMUX targets or sessions"),
        };
    }
    if contains("not found") || contains("unknown session") || contains("no such session") {
        return ClassifiedFailure {
            server_unreachable: false,
            reason: format!("{operation}: requested BMUX session or target was not found"),
        };
    }
    if contains("permission denied") || contains("unauthorized") || contains("denied") {
        return ClassifiedFailure {
            server_unreachable: false,
            reason: format!("{operation}: access denied by BMUX"),
        };
    }
    let reason = exit_code.map_or_else(
        || format!("{operation} terminated by signal"),
        |code| format!("{operation} failed with exit status {code}"),
    );
    ClassifiedFailure {
        server_unreachable: false,
        reason,
    }
}

#[cfg(unix)]
fn classify_spawn_error(kind: std::io::ErrorKind) -> String {
    match kind {
        std::io::ErrorKind::NotFound => "bmux CLI is not installed or not in PATH".to_owned(),
        std::io::ErrorKind::PermissionDenied => "permission denied invoking bmux CLI".to_owned(),
        _ => "failed to invoke bmux CLI".to_owned(),
    }
}

#[cfg(unix)]
enum CliOutcome {
    Missing,
    Cancelled,
    TimedOut,
    SpawnError(String),
    Exited {
        success: bool,
        exit_code: Option<i32>,
        stdout: Vec<u8>,
        stderr: Vec<u8>,
        stdout_truncated: bool,
    },
}

#[cfg(unix)]
struct PipeBuffer<R> {
    reader: Option<R>,
    bytes: Vec<u8>,
    truncated: bool,
    eof: bool,
}

#[cfg(unix)]
impl<R: std::io::Read + std::os::fd::AsRawFd> PipeBuffer<R> {
    fn new(reader: Option<R>) -> std::io::Result<Self> {
        if let Some(pipe) = reader.as_ref() {
            set_nonblocking(pipe.as_raw_fd())?;
        }
        let eof = reader.is_none();
        Ok(Self {
            reader,
            bytes: Vec::new(),
            truncated: false,
            eof,
        })
    }

    /// Perform a bounded drain pass, stopping early on EOF, `WouldBlock`, cancellation, deadline,
    /// or [`MAX_DRAIN_READS_PER_PASS`] so sustained output can never starve cancellation/timeout.
    fn drain(&mut self, deadline: Instant, cancellation: &ServiceCancellation) {
        if self.eof {
            return;
        }
        let Some(reader) = self.reader.as_mut() else {
            self.eof = true;
            return;
        };
        let mut chunk = [0_u8; 4096];
        for _ in 0..MAX_DRAIN_READS_PER_PASS {
            if cancellation.is_cancelled() || Instant::now() >= deadline {
                break;
            }
            match reader.read(&mut chunk) {
                Ok(0) => {
                    self.eof = true;
                    break;
                }
                Ok(n) => append_bounded(&mut self.bytes, &chunk[..n], &mut self.truncated),
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                Err(_) => {
                    self.eof = true;
                    break;
                }
            }
        }
    }
}

#[cfg(unix)]
fn run_bounded_command(
    command: &mut Command,
    timeout: Duration,
    cancellation: &ServiceCancellation,
) -> CliOutcome {
    use std::os::unix::process::CommandExt as _;

    if cancellation.is_cancelled() {
        return CliOutcome::Cancelled;
    }

    // Isolate child and any descendants into their own process group so cancellation or timeout
    // terminates the whole group and closes inherited pipes.
    command.process_group(0);

    let mut child = match spawn_retrying_busy(command) {
        Ok(child) => child,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return CliOutcome::Missing,
        Err(error) => return CliOutcome::SpawnError(classify_spawn_error(error.kind())),
    };

    let pgid = i32::try_from(child.id()).ok();
    let (Ok(mut stdout), Ok(mut stderr)) = (
        PipeBuffer::new(child.stdout.take()),
        PipeBuffer::new(child.stderr.take()),
    ) else {
        terminate_and_reap(&mut child, pgid);
        return CliOutcome::SpawnError("failed configuring bmux CLI pipes".to_owned());
    };
    let deadline = Instant::now() + timeout;

    loop {
        stdout.drain(deadline, cancellation);
        stderr.drain(deadline, cancellation);

        if cancellation.is_cancelled() {
            terminate_and_reap(&mut child, pgid);
            return CliOutcome::Cancelled;
        }
        if Instant::now() >= deadline {
            terminate_and_reap(&mut child, pgid);
            return CliOutcome::TimedOut;
        }

        match child.try_wait() {
            Ok(Some(status)) => {
                if !drain_post_exit(&mut stdout, &mut stderr, pgid, deadline, cancellation) {
                    return CliOutcome::Cancelled;
                }
                return CliOutcome::Exited {
                    success: status.success(),
                    exit_code: status.code(),
                    stdout: stdout.bytes,
                    stderr: stderr.bytes,
                    stdout_truncated: stdout.truncated,
                };
            }
            Ok(None) => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    terminate_and_reap(&mut child, pgid);
                    return CliOutcome::TimedOut;
                }
                thread::sleep(POLL_INTERVAL.min(remaining));
            }
            Err(_) => {
                terminate_and_reap(&mut child, pgid);
                return CliOutcome::SpawnError("failed waiting for bmux CLI".to_owned());
            }
        }
    }
}

/// Drain remaining pipe bytes briefly after child exit; returns `false` if cancelled.
#[cfg(unix)]
fn drain_post_exit(
    stdout: &mut PipeBuffer<std::process::ChildStdout>,
    stderr: &mut PipeBuffer<std::process::ChildStderr>,
    pgid: Option<i32>,
    command_deadline: Instant,
    cancellation: &ServiceCancellation,
) -> bool {
    let grace_deadline = (Instant::now() + POST_EXIT_DRAIN_GRACE).min(command_deadline);
    while !(stdout.eof && stderr.eof) {
        stdout.drain(grace_deadline, cancellation);
        stderr.drain(grace_deadline, cancellation);
        if stdout.eof && stderr.eof {
            return true;
        }
        if cancellation.is_cancelled() {
            terminate_group(pgid);
            return false;
        }
        if Instant::now() >= grace_deadline {
            terminate_group(pgid);
            return true;
        }
        thread::sleep(Duration::from_millis(2));
    }
    true
}

#[cfg(unix)]
fn spawn_retrying_busy(command: &mut Command) -> std::io::Result<std::process::Child> {
    const MAX_ATTEMPTS: usize = 5;
    for attempt in 0..MAX_ATTEMPTS {
        match command.spawn() {
            Ok(child) => return Ok(child),
            Err(error)
                if error.kind() == std::io::ErrorKind::ExecutableFileBusy
                    && attempt + 1 < MAX_ATTEMPTS =>
            {
                thread::sleep(Duration::from_millis(5));
            }
            Err(error) => return Err(error),
        }
    }
    command.spawn()
}

#[cfg(unix)]
fn append_bounded(buf: &mut Vec<u8>, chunk: &[u8], truncated: &mut bool) {
    let remaining = MAX_CLI_OUTPUT_BYTES.saturating_sub(buf.len());
    if remaining == 0 {
        *truncated = true;
        return;
    }
    if chunk.len() > remaining {
        buf.extend_from_slice(&chunk[..remaining]);
        *truncated = true;
    } else {
        buf.extend_from_slice(chunk);
    }
}

#[cfg(unix)]
fn set_nonblocking(fd: std::os::fd::RawFd) -> std::io::Result<()> {
    // SAFETY: `fd` is an open pipe descriptor owned by the spawned `Child`.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: `fd` is an open pipe descriptor owned by the spawned `Child`.
    if unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(unix)]
fn terminate_group(pgid: Option<i32>) {
    if let Some(pgid) = pgid
        && let Some(target) = pgid.checked_neg()
    {
        // SAFETY: `pgid` was created as a dedicated process group via `process_group(0)`.
        unsafe {
            let _ = libc::kill(target, libc::SIGKILL);
        }
    }
}

#[cfg(unix)]
fn terminate_and_reap(child: &mut std::process::Child, pgid: Option<i32>) {
    terminate_group(pgid);
    let _ = child.kill();
    let _ = child.wait();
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

/// Raw JSON shape from `bmux list-sessions --json`.
#[cfg(unix)]
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct RawSession {
    id: Option<String>,
    name: Option<String>,
    client_count: u32,
}

#[cfg(unix)]
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum RawSessionsPayload {
    List(Vec<RawSession>),
    Wrapped { sessions: Vec<RawSession> },
}

#[cfg(unix)]
fn parse_sessions_json(stdout: &[u8]) -> Result<(Vec<BmuxSession>, bool), String> {
    let payload: RawSessionsPayload = serde_json::from_slice(stdout)
        .map_err(|_| "bmux list-sessions returned unrecognized JSON".to_owned())?;
    let raw = match payload {
        RawSessionsPayload::List(list) | RawSessionsPayload::Wrapped { sessions: list } => list,
    };
    let truncated = raw.len() > MAX_SESSIONS;
    let mut sessions = Vec::with_capacity(raw.len().min(MAX_SESSIONS));
    for item in raw.into_iter().take(MAX_SESSIONS) {
        let id = item
            .id
            .as_deref()
            .map(|value| sanitize(value, MAX_FIELD_CHARS))
            .filter(|value| !value.is_empty())
            .ok_or_else(|| "bmux list-sessions returned malformed entry missing id".to_owned())?;
        sessions.push(BmuxSession {
            id,
            name: item
                .name
                .map(|name| sanitize(&name, MAX_FIELD_CHARS))
                .filter(|name| !name.is_empty()),
            client_count: item.client_count,
        });
    }
    Ok((sessions, truncated))
}

/// Raw JSON shape from `bmux list-tabs --json`.
#[cfg(unix)]
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct RawTab {
    id: Option<String>,
    name: String,
    active: bool,
    workspace: String,
    workspace_id: String,
}

#[cfg(unix)]
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum RawTabsPayload {
    Wrapped { tabs: Vec<RawTab> },
    List(Vec<RawTab>),
}

#[cfg(unix)]
fn parse_tabs_json(stdout: &[u8]) -> Result<(Vec<BmuxTab>, bool), String> {
    let payload: RawTabsPayload = serde_json::from_slice(stdout)
        .map_err(|_| "bmux list-tabs returned unrecognized JSON".to_owned())?;
    let raw = match payload {
        RawTabsPayload::Wrapped { tabs } | RawTabsPayload::List(tabs) => tabs,
    };
    let truncated = raw.len() > MAX_TABS;
    let mut tabs = Vec::with_capacity(raw.len().min(MAX_TABS));
    for item in raw.into_iter().take(MAX_TABS) {
        let id = item
            .id
            .as_deref()
            .map(|value| sanitize(value, MAX_FIELD_CHARS))
            .filter(|value| !value.is_empty())
            .ok_or_else(|| "bmux list-tabs returned malformed entry missing id".to_owned())?;
        tabs.push(BmuxTab {
            id,
            name: sanitize(&item.name, MAX_FIELD_CHARS),
            active: item.active,
            workspace: sanitize(&item.workspace, MAX_FIELD_CHARS),
            workspace_id: sanitize(&item.workspace_id, MAX_FIELD_CHARS),
        });
    }
    Ok((tabs, truncated))
}

/// Raw JSON shape from `bmux agents status --json`.
#[cfg(unix)]
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct RawPaneAgent {
    session_id: String,
    pane_id: Option<String>,
    agent: Option<String>,
    state: Option<String>,
    source: String,
    message: Option<String>,
}

#[cfg(unix)]
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum RawPaneAgentsPayload {
    Wrapped { panes: Vec<RawPaneAgent> },
    List(Vec<RawPaneAgent>),
}

#[cfg(unix)]
fn parse_pane_agents_json(stdout: &[u8]) -> Result<(Vec<BmuxPaneAgent>, bool), String> {
    let payload: RawPaneAgentsPayload = serde_json::from_slice(stdout)
        .map_err(|_| "bmux agents status returned unrecognized JSON".to_owned())?;
    let raw = match payload {
        RawPaneAgentsPayload::Wrapped { panes } | RawPaneAgentsPayload::List(panes) => panes,
    };
    let truncated = raw.len() > MAX_PANE_AGENTS;
    let mut panes = Vec::with_capacity(raw.len().min(MAX_PANE_AGENTS));
    for item in raw.into_iter().take(MAX_PANE_AGENTS) {
        let pane_id = item
            .pane_id
            .as_deref()
            .map(|value| sanitize(value, MAX_FIELD_CHARS))
            .filter(|value| !value.is_empty())
            .ok_or_else(|| {
                "bmux agents status returned malformed entry missing pane_id".to_owned()
            })?;
        let agent = item
            .agent
            .as_deref()
            .map(|value| sanitize(value, MAX_FIELD_CHARS))
            .filter(|value| !value.is_empty())
            .ok_or_else(|| {
                "bmux agents status returned malformed entry missing agent".to_owned()
            })?;
        let state = item
            .state
            .as_deref()
            .map(|value| sanitize(value, MAX_FIELD_CHARS))
            .filter(|value| !value.is_empty())
            .ok_or_else(|| {
                "bmux agents status returned malformed entry missing state".to_owned()
            })?;
        panes.push(BmuxPaneAgent {
            session_id: sanitize(&item.session_id, MAX_FIELD_CHARS),
            pane_id,
            agent,
            state,
            source: sanitize(&item.source, MAX_FIELD_CHARS),
            message: item
                .message
                .map(|msg| sanitize(&msg, MAX_MESSAGE_CHARS))
                .filter(|msg| !msg.is_empty()),
        });
    }
    Ok((panes, truncated))
}

/// Check if an absolute path exists (used by Unix fixture tests).
#[cfg(all(test, unix))]
pub(crate) fn path_exists(path: &Path) -> bool {
    path.exists()
}

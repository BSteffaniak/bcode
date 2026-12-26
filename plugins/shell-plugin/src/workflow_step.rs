//! The `shell.exec` workflow step, served through `workflow-step/v1`: run one shell
//! command and capture its result.
//!
//! A definition writes it as `kind = "shell.exec"` with a static `config`; scripts call it as
//! `wf.step("shell.exec", input, { config })`.
//!
//! # Configuration and input
//!
//! | Field | Where | Meaning |
//! |---|---|---|
//! | `command` | config, or input when config has none | Required. Run by `bash -o pipefail -c` (`cmd /C` on Windows). |
//! | `cwd` | input, then config | Working directory; relative paths resolve against the run's working directory, which is the default. |
//! | `env` | config, then input (input wins per name) | Extra environment variables. |
//! | `inherit_env` | config | Names of variables that the command inherits though Bcode keeps them private, such as `GH_TOKEN`. |
//! | `stdin` | input | Text written to the command's standard input. |
//! | `max_output_bytes` | config | Bytes kept of stdout and of stderr each (default 1 MiB); the rest is dropped and flagged. |
//! | `success_codes` | config | Exit codes that complete the step (default `[0]`). |
//! | `transient_codes` | config | Failing exit codes that are retryable (`transient`); others fail as `terminal`. |
//!
//! Unknown fields, including a config-only field given in input, and an input that is not an
//! object are ignored without an error. The command inherits this process's environment without
//! the private variables that `shell.run` removes too: Bcode's own, those of the hosting process
//! and the configured `tools.shell.remove_env`. A variable that `env` names is still set, and one
//! of Bcode's own that `inherit_env` names is inherited.
//!
//! # Output
//!
//! `{ exit_code, signal, success, stdout, stderr, stdout_truncated, stderr_truncated,
//! duration_ms }`. A failing exit fails the step with code `exit_status` and the same object
//! as the error detail.
//!
//! # Execution
//!
//! A `run` call starts the command as a job named by the task's idempotency key and waits for
//! it, bounded. A command still running then answers `pending` with the job as its handle,
//! and each later `run` call waits on it again, so no call stays open for the length of a long
//! command. A call repeated with the same key, as after a timed-out call, finds the running
//! job instead of starting another; a job's result is handed out once, and the next call
//! starts the command again, as a retry does.
//!
//! `abort` kills the job's process group (on Windows only its `cmd` process) and refuses to
//! start it again, remembering a bounded number of recently aborted keys. Jobs live in this
//! process: after a restart a handle is unknown, and the step answers `handle_unknown`, so
//! the engine fails it as `interrupted` (the kind is `unsafe`) or, for a step declared
//! `idempotent`, starts it again.

use std::collections::{BTreeMap, VecDeque};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use bcode_workflow_models::contract::{
    CONTRACT_VERSION, HANDLE_UNKNOWN_CODE, INVALID_CONFIG_CODE, StepAbortRequest,
    StepKindDescriptor, StepKindsDescription, StepRunRequest, StepRunResponse,
};
use bcode_workflow_models::{EffectClass, FailureClass};
use serde::Deserialize;
use serde_json::{Value, json};

/// The task kind name of the step.
pub const EXEC_KIND: &str = "shell.exec";

/// Bytes of stdout and of stderr kept by default.
pub const DEFAULT_MAX_OUTPUT_BYTES: usize = 1024 * 1024;

/// How long one `run` call waits for a command before answering `pending`.
const CALL_WAIT: Duration = Duration::from_millis(1_000);

/// How soon the engine asks again about a running command, in milliseconds.
const POLL_AFTER_MS: u64 = 250;

/// How often a waiting call checks whether the command exited.
const EXIT_POLL: Duration = Duration::from_millis(10);

/// How long a finished command's output readers may take to drain, for descendants that keep
/// the pipes open.
const DRAIN_WAIT: Duration = Duration::from_millis(500);

/// Most jobs held at once: running, or exited with the result not yet collected.
const MAX_JOBS: usize = 256;

/// Aborted keys remembered, so a run call that raced its abort does not start the command.
const MAX_ABORTED: usize = 1_024;

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct ExecConfig {
    command: Option<String>,
    cwd: Option<PathBuf>,
    env: BTreeMap<String, String>,
    inherit_env: Vec<String>,
    max_output_bytes: Option<usize>,
    success_codes: Option<Vec<i32>>,
    transient_codes: Vec<i32>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct ExecInput {
    command: Option<String>,
    cwd: Option<PathBuf>,
    env: BTreeMap<String, String>,
    stdin: Option<String>,
}

/// A fully resolved command.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Resolved {
    line: String,
    cwd: PathBuf,
    env: BTreeMap<String, String>,
    inherit_env: Vec<String>,
    stdin: Option<String>,
    max_output_bytes: usize,
    success_codes: Vec<i32>,
    transient_codes: Vec<i32>,
}

fn failed(class: FailureClass, code: &str, message: impl Into<String>) -> StepRunResponse {
    StepRunResponse::Failed {
        class,
        code: code.to_owned(),
        message: message.into(),
        detail: None,
    }
}

fn invalid(message: impl Into<String>) -> StepRunResponse {
    failed(FailureClass::Terminal, INVALID_CONFIG_CODE, message)
}

/// Resolve the step's config and input against the run's working directory.
fn resolve(
    config: &Value,
    input: &Value,
    run_directory: Option<&Path>,
) -> Result<Resolved, StepRunResponse> {
    let config: ExecConfig = match config {
        Value::Null => ExecConfig::default(),
        config => serde_json::from_value(config.clone())
            .map_err(|error| invalid(format!("shell.exec config: {error}")))?,
    };
    let input: ExecInput = match input {
        input @ Value::Object(_) => serde_json::from_value(input.clone())
            .map_err(|error| invalid(format!("shell.exec input: {error}")))?,
        _ => ExecInput::default(),
    };
    let line = config
        .command
        .or(input.command)
        .filter(|command| !command.trim().is_empty())
        .ok_or_else(|| invalid("shell.exec needs a `command`"))?;
    let cwd = match (input.cwd.or(config.cwd), run_directory) {
        (Some(cwd), _) if cwd.is_absolute() => cwd,
        (Some(cwd), Some(base)) => base.join(cwd),
        (None, Some(base)) => base.to_owned(),
        (_, None) => {
            return Err(failed(
                FailureClass::Terminal,
                "working_directory_required",
                "shell.exec has no working directory: give the step an absolute `cwd`, or start \
                 the run from a workspace",
            ));
        }
    };
    let mut env = config.env;
    env.extend(input.env);
    Ok(Resolved {
        line,
        cwd,
        env,
        inherit_env: config.inherit_env,
        stdin: input.stdin,
        max_output_bytes: config.max_output_bytes.unwrap_or(DEFAULT_MAX_OUTPUT_BYTES),
        success_codes: config.success_codes.unwrap_or_else(|| vec![0]),
        transient_codes: config.transient_codes,
    })
}

/// Captured bytes of one stream, bounded.
#[derive(Debug, Default)]
struct Captured {
    bytes: Vec<u8>,
    truncated: bool,
}

fn capture(mut stream: impl Read, limit: usize, into: &Mutex<Captured>) {
    let mut buffer = [0_u8; 8192];
    loop {
        match stream.read(&mut buffer) {
            Ok(0) | Err(_) => return,
            Ok(read) => {
                let mut captured = into.lock().unwrap_or_else(PoisonError::into_inner);
                let room = limit.saturating_sub(captured.bytes.len());
                captured.bytes.extend_from_slice(&buffer[..read.min(room)]);
                captured.truncated |= read > room;
            }
        }
    }
}

fn shell(line: &str) -> Command {
    #[cfg(windows)]
    {
        let mut shell = Command::new("cmd");
        shell.arg("/C").arg(line);
        shell
    }
    #[cfg(not(windows))]
    {
        use std::os::unix::process::CommandExt as _;
        let mut shell = Command::new("bash");
        shell.arg("-o").arg("pipefail").arg("-c").arg(line);
        // Its own process group, so an abort reaches what the command started.
        shell.process_group(0);
        shell
    }
}

#[cfg(unix)]
fn signal_name(status: std::process::ExitStatus) -> Option<String> {
    use std::os::unix::process::ExitStatusExt;
    status.signal().map(|signal| signal.to_string())
}

#[cfg(not(unix))]
const fn signal_name(_status: std::process::ExitStatus) -> Option<String> {
    None
}

/// Remove the variables `private`, then set those that the step names, `private` or not.
fn set_environment(process: &mut Command, env: &BTreeMap<String, String>, private: &[String]) {
    for name in private {
        process.env_remove(name);
    }
    process.envs(env);
}

/// One running command.
struct Job {
    child: Child,
    command: Resolved,
    stdout: Arc<Mutex<Captured>>,
    stderr: Arc<Mutex<Captured>>,
    readers: Vec<JoinHandle<()>>,
    started: Instant,
}

impl Job {
    /// Start `command` without the inherited variables `private`.
    fn start(command: Resolved, private: &[String]) -> Result<Self, StepRunResponse> {
        let mut process = shell(&command.line);
        set_environment(&mut process, &command.env, private);
        process
            .current_dir(&command.cwd)
            .stdin(if command.stdin.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = process.spawn().map_err(|error| {
            failed(
                FailureClass::Terminal,
                "spawn_failed",
                format!(
                    "cannot run `{}` in {}: {error}",
                    command.line,
                    command.cwd.display()
                ),
            )
        })?;
        if let (Some(text), Some(mut stdin)) = (command.stdin.clone(), child.stdin.take()) {
            std::thread::spawn(move || {
                let _ = stdin.write_all(text.as_bytes());
            });
        }
        let stdout = Arc::new(Mutex::new(Captured::default()));
        let stderr = Arc::new(Mutex::new(Captured::default()));
        let mut readers = Vec::new();
        let limit = command.max_output_bytes;
        if let Some(out) = child.stdout.take() {
            let into = Arc::clone(&stdout);
            readers.push(std::thread::spawn(move || capture(out, limit, &into)));
        }
        if let Some(err) = child.stderr.take() {
            let into = Arc::clone(&stderr);
            readers.push(std::thread::spawn(move || capture(err, limit, &into)));
        }
        Ok(Self {
            child,
            command,
            stdout,
            stderr,
            readers,
            started: Instant::now(),
        })
    }

    fn kill(&mut self) {
        #[cfg(unix)]
        if let Ok(group) = i32::try_from(self.child.id()) {
            // SAFETY: `kill` takes plain integers and only signals the process group that the
            // command leads.
            unsafe {
                libc::kill(-group, libc::SIGKILL);
            }
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }

    /// The step's answer for the exited command.
    fn finish(mut self, status: std::process::ExitStatus) -> StepRunResponse {
        let deadline = Instant::now() + DRAIN_WAIT;
        for reader in std::mem::take(&mut self.readers) {
            while !reader.is_finished() && Instant::now() < deadline {
                std::thread::sleep(EXIT_POLL);
            }
            if reader.is_finished() {
                let _ = reader.join();
            }
        }
        let take = |captured: &Mutex<Captured>| {
            let captured = captured.lock().unwrap_or_else(PoisonError::into_inner);
            (
                String::from_utf8_lossy(&captured.bytes).into_owned(),
                captured.truncated,
            )
        };
        let (stdout, stdout_truncated) = take(&self.stdout);
        let (stderr, stderr_truncated) = take(&self.stderr);
        let code = status.code();
        let success = code.is_some_and(|code| self.command.success_codes.contains(&code));
        let output = json!({
            "exit_code": code,
            "signal": signal_name(status),
            "success": success,
            "stdout": stdout,
            "stderr": stderr,
            "stdout_truncated": stdout_truncated,
            "stderr_truncated": stderr_truncated,
            "duration_ms": u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX),
        });
        if success {
            return StepRunResponse::Completed { output };
        }
        let message = code.map_or_else(
            || "the command was killed by a signal".to_owned(),
            |code| format!("the command exited with {code}"),
        );
        let class = if code.is_some_and(|code| self.command.transient_codes.contains(&code)) {
            FailureClass::Transient
        } else {
            FailureClass::Terminal
        };
        StepRunResponse::Failed {
            class,
            code: "exit_status".to_owned(),
            message,
            detail: Some(output),
        }
    }
}

/// The commands `shell.exec` steps run in this process, by idempotency key.
#[derive(Default)]
pub struct Jobs {
    state: Mutex<JobsState>,
}

impl std::fmt::Debug for Jobs {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("Jobs").finish_non_exhaustive()
    }
}

#[derive(Default)]
struct JobsState {
    running: BTreeMap<String, Job>,
    aborted: VecDeque<String>,
}

/// The process's jobs, shared by every call the plugin serves.
static JOBS: LazyLock<Jobs> = LazyLock::new(Jobs::default);

/// The process-wide job table the plugin serves from.
#[must_use]
pub fn jobs() -> &'static Jobs {
    &JOBS
}

impl Jobs {
    fn lock(&self) -> std::sync::MutexGuard<'_, JobsState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Run one phase of a `shell.exec` task.
    ///
    /// `private_env` names the inherited variables that a command started in a directory must not
    /// see, given those that the step wants to inherit. When it fails, so does the step, and no
    /// command starts.
    #[must_use]
    pub fn run(
        &self,
        request: &StepRunRequest,
        private_env: impl FnOnce(&Path, &[String]) -> Result<Vec<String>, String>,
    ) -> StepRunResponse {
        if request.kind != EXEC_KIND {
            return invalid(format!("the shell plugin has no step {}", request.kind));
        }
        let key = request.idempotency_key.as_str();
        if let Some(handle) = &request.resume {
            let known = handle.get("job").and_then(Value::as_str) == Some(key)
                && self.lock().running.contains_key(key);
            if !known {
                return failed(
                    FailureClass::Ambiguous,
                    HANDLE_UNKNOWN_CODE,
                    "the command this step started is no longer known here, as after a restart",
                );
            }
        } else if let Err(response) = self.start(request, private_env) {
            return response;
        }
        self.wait(key, CALL_WAIT)
    }

    /// Start `request`'s command unless it runs already or its task was aborted.
    fn start(
        &self,
        request: &StepRunRequest,
        private_env: impl FnOnce(&Path, &[String]) -> Result<Vec<String>, String>,
    ) -> Result<(), StepRunResponse> {
        let key = &request.idempotency_key;
        let mut state = self.lock();
        if state.aborted.contains(key) {
            return Err(failed(
                FailureClass::Terminal,
                "aborted",
                "the step was aborted",
            ));
        }
        if state.running.contains_key(key) {
            return Ok(());
        }
        if state.running.len() >= MAX_JOBS {
            return Err(failed(
                FailureClass::Transient,
                "busy",
                format!("{MAX_JOBS} shell.exec commands are already running"),
            ));
        }
        let command = resolve(
            &request.config,
            &request.input,
            request.working_directory.as_deref().map(Path::new),
        )?;
        let private = private_env(&command.cwd, &command.inherit_env).map_err(|message| {
            failed(
                FailureClass::Terminal,
                "shell_configuration",
                format!("the environment of the command is not known: {message}"),
            )
        })?;
        let job = Job::start(command, &private)?;
        state.running.insert(key.clone(), job);
        drop(state);
        Ok(())
    }

    /// Wait up to `budget` for `key`'s command, then answer with its result or `pending`.
    fn wait(&self, key: &str, budget: Duration) -> StepRunResponse {
        let deadline = Instant::now() + budget;
        loop {
            let mut state = self.lock();
            let Some(job) = state.running.get_mut(key) else {
                return failed(FailureClass::Terminal, "aborted", "the step was aborted");
            };
            match job.child.try_wait() {
                Ok(Some(status)) => {
                    let job = state.running.remove(key);
                    drop(state);
                    if let Some(job) = job {
                        return job.finish(status);
                    }
                }
                Ok(None) => drop(state),
                Err(error) => {
                    let job = state.running.remove(key);
                    drop(state);
                    if let Some(mut job) = job {
                        job.kill();
                    }
                    return failed(FailureClass::Ambiguous, "wait_failed", error.to_string());
                }
            }
            if Instant::now() >= deadline {
                return StepRunResponse::Pending {
                    handle: json!({ "job": key }),
                    poll_after_ms: POLL_AFTER_MS,
                };
            }
            std::thread::sleep(EXIT_POLL);
        }
    }

    /// Kill an aborted task's command, and refuse to start it again.
    pub fn abort(&self, request: &StepAbortRequest) {
        let job = {
            let mut state = self.lock();
            if !state.aborted.contains(&request.idempotency_key) {
                if state.aborted.len() >= MAX_ABORTED {
                    state.aborted.pop_front();
                }
                state.aborted.push_back(request.idempotency_key.clone());
            }
            state.running.remove(&request.idempotency_key)
        };
        if let Some(mut job) = job {
            job.kill();
        }
    }

    /// Whether `key`'s job is held: its command runs, or it exited and no call has collected the
    /// result yet.
    #[must_use]
    pub fn is_running(&self, key: &str) -> bool {
        self.lock().running.contains_key(key)
    }
}

/// What the shell plugin contributes: the `shell.exec` kind.
#[must_use]
pub fn describe() -> StepKindsDescription {
    StepKindsDescription {
        contract_version: CONTRACT_VERSION,
        kinds: vec![StepKindDescriptor {
            namespace: "shell".to_owned(),
            op: "exec".to_owned(),
            version: 1,
            effect: EffectClass::Unsafe,
            description: Some(
                "Run a shell command in the run's working directory and capture its output"
                    .to_owned(),
            ),
            input: None,
            config: None,
            output: None,
        }],
    }
}

#[cfg(test)]
mod tests;

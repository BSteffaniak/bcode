//! The `shell.exec` workflow step: run one shell command and capture its result.
//!
//! A definition writes it as `kind = "shell.exec"` with a static `config`; scripts call it as
//! `wf.step("shell.exec", input, { config })`. The task's input is the engine's plugin-step
//! envelope, `{ "input": <step input>, "config": <config> }`.
//!
//! # Configuration and input
//!
//! | Field | Where | Meaning |
//! |---|---|---|
//! | `command` | config, or input when config has none | Required. Run by `bash -o pipefail -c` (`cmd /C` on Windows). |
//! | `cwd` | input, then config | Working directory; relative paths resolve against the run's working directory, which is the default. |
//! | `env` | config, then input (input wins per name) | Extra environment variables. |
//! | `stdin` | input | Text written to the command's standard input. |
//! | `max_output_bytes` | config | Bytes kept of stdout and of stderr each (default 1 MiB); the rest is dropped and flagged. |
//! | `success_codes` | config | Exit codes that complete the step (default `[0]`). |
//! | `transient_codes` | config | Failing exit codes that are retryable (`transient`); others fail as `terminal`. |
//!
//! # Output
//!
//! `{ exit_code, signal, success, stdout, stderr, stdout_truncated, stderr_truncated,
//! duration_ms }`. A failing exit fails the step with code `exit_status` and the same object
//! as the error detail.
//!
//! # Effects
//!
//! The kind is `unsafe`: a command cut off by a crash is never rerun, and the step fails as
//! `interrupted`. A step that is safe to repeat declares `effect = "idempotent"` and reruns
//! instead. An abort kills the command.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use bcode_workflow::models::{EffectClass, TaskError};
use bcode_workflow::{PhaseError, PhaseResult, RuntimeError, TaskKind, TaskRuntime};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};

/// The task kind name of the step.
pub const EXEC_KIND: &str = "shell.exec";

/// The plugin whose enablement gates the step: the shell plugin's own id. A workflow host
/// registers the step only while this plugin is enabled.
pub const PLUGIN_ID: &str = "bcode.shell";

/// Bytes of stdout and of stderr kept by default.
pub const DEFAULT_MAX_OUTPUT_BYTES: usize = 1024 * 1024;

/// How often a running command checks for an abort request.
const ABORT_POLL: Duration = Duration::from_millis(250);

/// The `shell.exec` task kind.
#[derive(Debug, Clone, Copy, Default)]
pub struct ExecKind;

/// The `shell.exec` task kind, ready to register.
#[must_use]
pub fn exec_kind() -> Arc<dyn TaskKind> {
    Arc::new(ExecKind)
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct ExecConfig {
    command: Option<String>,
    cwd: Option<PathBuf>,
    env: BTreeMap<String, String>,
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
struct Command {
    line: String,
    cwd: PathBuf,
    env: BTreeMap<String, String>,
    stdin: Option<String>,
    max_output_bytes: usize,
    success_codes: Vec<i32>,
    transient_codes: Vec<i32>,
}

fn invalid(message: impl Into<String>) -> TaskError {
    TaskError::terminal("invalid_config", message)
}

/// Resolve the step envelope against the run's working directory.
fn resolve(envelope: &Value, run_directory: Option<&Path>) -> Result<Command, TaskError> {
    let config: ExecConfig = match envelope.get("config") {
        None | Some(Value::Null) => ExecConfig::default(),
        Some(config) => serde_json::from_value(config.clone())
            .map_err(|error| invalid(format!("shell.exec config: {error}")))?,
    };
    let input: ExecInput = match envelope.get("input") {
        Some(input @ Value::Object(_)) => serde_json::from_value(input.clone())
            .map_err(|error| invalid(format!("shell.exec input: {error}")))?,
        _ => ExecInput::default(),
    };
    let command = config
        .command
        .or(input.command)
        .filter(|command| !command.trim().is_empty())
        .ok_or_else(|| invalid("shell.exec needs a `command`"))?;
    let cwd = match (input.cwd.or(config.cwd), run_directory) {
        (Some(cwd), _) if cwd.is_absolute() => cwd,
        (Some(cwd), Some(base)) => base.join(cwd),
        (None, Some(base)) => base.to_owned(),
        (_, None) => {
            return Err(TaskError::terminal(
                "working_directory_required",
                "shell.exec has no working directory: give the step an absolute `cwd`, or start \
                 the run from a workspace",
            ));
        }
    };
    let mut env = config.env;
    env.extend(input.env);
    Ok(Command {
        line: command,
        cwd,
        env,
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

async fn capture(mut stream: impl AsyncRead + Unpin, limit: usize) -> Captured {
    let mut captured = Captured::default();
    let mut buffer = [0_u8; 8192];
    loop {
        match stream.read(&mut buffer).await {
            Ok(0) | Err(_) => return captured,
            Ok(read) => {
                let room = limit.saturating_sub(captured.bytes.len());
                captured.bytes.extend_from_slice(&buffer[..read.min(room)]);
                captured.truncated |= read > room;
            }
        }
    }
}

fn shell(command: &str) -> tokio::process::Command {
    #[cfg(windows)]
    {
        let mut shell = tokio::process::Command::new("cmd");
        shell.arg("/C").arg(command);
        shell
    }
    #[cfg(not(windows))]
    {
        let mut shell = tokio::process::Command::new("bash");
        shell.arg("-o").arg("pipefail").arg("-c").arg(command);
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

/// How a command ended.
#[derive(Debug)]
enum Ended {
    Exited(Value, bool, Option<i32>),
    Aborted,
}

async fn execute(command: &Command, runtime: &mut TaskRuntime) -> Result<Ended, TaskError> {
    let started = Instant::now();
    let mut process = shell(&command.line);
    process
        .current_dir(&command.cwd)
        .envs(&command.env)
        .stdin(if command.stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut child = process.spawn().map_err(|error| {
        TaskError::terminal(
            "spawn_failed",
            format!(
                "cannot run `{}` in {}: {error}",
                command.line,
                command.cwd.display()
            ),
        )
    })?;
    if let (Some(text), Some(mut stdin)) = (command.stdin.clone(), child.stdin.take()) {
        tokio::spawn(async move {
            let _ = stdin.write_all(text.as_bytes()).await;
        });
    }
    let stdout = child
        .stdout
        .take()
        .map(|out| tokio::spawn(capture(out, command.max_output_bytes)));
    let stderr = child
        .stderr
        .take()
        .map(|err| tokio::spawn(capture(err, command.max_output_bytes)));
    let status = loop {
        tokio::select! {
            status = child.wait() => break status,
            () = tokio::time::sleep(ABORT_POLL) => {
                if runtime.reload().await.is_ok() && runtime.record().abort_requested {
                    let _ = child.kill().await;
                    return Ok(Ended::Aborted);
                }
            }
        }
    }
    .map_err(|error| TaskError::ambiguous("wait_failed", error.to_string()))?;
    let collect = |handle: Option<tokio::task::JoinHandle<Captured>>| async move {
        match handle {
            Some(handle) => handle.await.unwrap_or_default(),
            None => Captured::default(),
        }
    };
    let stdout = collect(stdout).await;
    let stderr = collect(stderr).await;
    let code = status.code();
    let success = code.is_some_and(|code| command.success_codes.contains(&code));
    let output = json!({
        "exit_code": code,
        "signal": signal_name(status),
        "success": success,
        "stdout": String::from_utf8_lossy(&stdout.bytes),
        "stderr": String::from_utf8_lossy(&stderr.bytes),
        "stdout_truncated": stdout.truncated,
        "stderr_truncated": stderr.truncated,
        "duration_ms": u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
    });
    Ok(Ended::Exited(output, success, code))
}

#[async_trait]
impl TaskKind for ExecKind {
    fn name(&self) -> &'static str {
        EXEC_KIND
    }

    fn effect(&self) -> EffectClass {
        EffectClass::Unsafe
    }

    async fn run_phase(&self, runtime: &mut TaskRuntime) -> PhaseResult {
        let command = resolve(runtime.input(), runtime.run().working_directory.as_deref())?;
        if runtime.record().effect == EffectClass::Unsafe {
            runtime.begin_effect("exec").await?;
        }
        match execute(&command, runtime).await? {
            Ended::Aborted => Err(PhaseError::Runtime(RuntimeError::Stopped)),
            Ended::Exited(output, true, _) => runtime.complete(output).await,
            Ended::Exited(output, false, code) => {
                let message = code.map_or_else(
                    || "the command was killed by a signal".to_owned(),
                    |code| format!("the command exited with {code}"),
                );
                let error = if code.is_some_and(|code| command.transient_codes.contains(&code)) {
                    TaskError::transient("exit_status", message)
                } else {
                    TaskError::terminal("exit_status", message)
                };
                Err(error.with_detail(output).into())
            }
        }
    }
}

#[cfg(test)]
mod tests;

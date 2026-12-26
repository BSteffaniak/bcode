//! The `workflow` executor: start a workflow run through the daemon's workflow service, follow
//! it to its end, and capture its outcome, timing and every step's output.
//!
//! The run executes in an isolated daemon, like an agent variant's session, and works in the
//! case workspace. Grading reads only what the run delivered: its output, a delivered file, or
//! a hidden oracle command, never the agents' intermediate reports.

use std::collections::BTreeMap;
use std::fs;
use std::io::Read as _;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant};

use bcode_eval_models::{
    EvalArtifactRef, EvalCase, EvalDiagnostic, EvalDiagnosticSeverity, EvalMeasurementSet,
    EvalObservation, EvalOutcome, EvalSuite, EvalVariant, WORKFLOW_PROMPT_PLACEHOLDER,
    WorkflowEvalConfig,
};
use bcode_workflow_plugin_models::contract::client as endpoint;
use bcode_workflow_plugin_models::ui::{AbortTarget, RunSnapshot};
use bcode_workflow_plugin_models::workflow::contract::TypedServiceEndpoint;
use bcode_workflow_plugin_models::workflow::{RunId, RunStatus, TaskOutcome, TaskState};
use bcode_workflow_plugin_models::{
    AbortRequest, InspectRunRequest, MAX_WATCH_WAIT_MS, StartRunRequest, StartRunResponse,
    WORKFLOW_PLUGIN_ID, WatchRunRequest,
};
use serde::Serialize;
use serde_json::{Value, json};

use super::{
    EvalError, ExecutionOutput, agent_cleanup, agent_daemon_isolation_mode, append_observation,
    budget_allowance, prepare_agent_daemon_isolation, process, progress, rendered_prompt,
    shell_command, unix_ms, write_json,
};

/// The most bytes of a delivered answer that are graded.
const MAX_ANSWER_BYTES: u64 = 1_048_576;
/// How long the oracle command may run.
const ORACLE_TIMEOUT: Duration = Duration::from_mins(1);
/// How long one watch call waits.
const WATCH_WAIT_MS: u64 = 5_000;

/// The case's configuration: the variant's `metadata.workflow`, with the case's own
/// `metadata.workflow` fields laid over it.
///
/// # Errors
///
/// * A validation error when neither defines a valid configuration.
pub fn config(case: &EvalCase, variant: &EvalVariant) -> Result<WorkflowEvalConfig, EvalError> {
    let mut merged = variant
        .metadata
        .get("workflow")
        .cloned()
        .unwrap_or_else(|| json!({}));
    if let (Some(base), Some(Value::Object(overlay))) =
        (merged.as_object_mut(), case.metadata.get("workflow"))
    {
        for (key, value) in overlay {
            base.insert(key.clone(), value.clone());
        }
    }
    serde_json::from_value(merged).map_err(|error| {
        EvalError::Validation(format!(
            "workflow variant {} case {}: metadata.workflow: {error}",
            variant.id, case.id
        ))
    })
}

/// Replace every string equal to the prompt placeholder.
fn with_prompt(value: &Value, prompt: &str) -> Value {
    match value {
        Value::String(text) if text == WORKFLOW_PROMPT_PLACEHOLDER => Value::String(prompt.into()),
        Value::Array(items) => {
            Value::Array(items.iter().map(|item| with_prompt(item, prompt)).collect())
        }
        Value::Object(entries) => Value::Object(
            entries
                .iter()
                .map(|(key, item)| (key.clone(), with_prompt(item, prompt)))
                .collect(),
        ),
        other => other.clone(),
    }
}

fn relative(path: &Path, what: &str) -> Result<(), EvalError> {
    if path.is_absolute()
        || path
            .components()
            .any(|part| matches!(part, Component::ParentDir))
    {
        return Err(EvalError::Validation(format!(
            "{what} {} must be a relative path inside its directory",
            path.display()
        )));
    }
    Ok(())
}

/// Copy the configured definition files into the workspace's `.bcode/workflows`.
fn install_files(
    config: &WorkflowEvalConfig,
    suite_dir: &Path,
    workspace: &Path,
) -> Result<(), EvalError> {
    if config.files.is_empty() {
        return Ok(());
    }
    let target = workspace.join(".bcode").join("workflows");
    fs::create_dir_all(&target)?;
    for file in &config.files {
        relative(file, "workflow file")?;
        let source = suite_dir.join(file);
        let name = source.file_name().ok_or_else(|| {
            EvalError::Validation(format!("workflow file {} has no name", file.display()))
        })?;
        if source.is_dir() {
            copy_dir(&source, &target.join(name))?;
        } else {
            fs::copy(&source, target.join(name))?;
        }
    }
    Ok(())
}

fn copy_dir(source: &Path, target: &Path) -> Result<(), EvalError> {
    fs::create_dir_all(target)?;
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        if entry.file_type()?.is_file() {
            fs::copy(entry.path(), target.join(entry.file_name()))?;
        }
    }
    Ok(())
}

/// The daemon's workflow service.
struct Service {
    client: bcode_client::BcodeClient,
}

impl Service {
    /// Call `E` of `workflow/v1` with `request` through its checked frames.
    async fn call<E: TypedServiceEndpoint>(
        &self,
        request: &E::Request,
    ) -> Result<E::Response, EvalError> {
        let operation_id = E::OPERATION;
        let operation = operation_id.as_str();
        let payload = bcode_plugin_sdk::endpoint_request_payload::<E>(request)
            .map_err(|error| EvalError::Client(format!("workflow {operation}: {error}")))?;
        let response = self
            .client
            .invoke_plugin_service(
                WORKFLOW_PLUGIN_ID.to_owned(),
                E::INTERFACE_ID.as_str().to_owned(),
                operation.to_owned(),
                payload,
            )
            .await
            .map_err(|error| EvalError::Client(format!("workflow service: {error}")))?;
        if let Some(error) = response.error {
            return Err(EvalError::Client(format!(
                "workflow {operation}: {} ({})",
                error.message, error.code
            )));
        }
        bcode_plugin_sdk::decode_endpoint_response_payload::<E>(&response.payload)
            .map_err(|error| EvalError::Client(format!("workflow {operation} response: {error}")))
    }
}

/// One step's record in the captured run.
#[derive(Debug, Clone, Serialize)]
struct StepCapture {
    step_key: Option<String>,
    task: String,
    kind: String,
    status: &'static str,
    attempts: u32,
    started_at_ms: Option<u64>,
    ended_at_ms: Option<u64>,
    duration_ms: Option<u64>,
    child_session: Option<String>,
    output: Option<Value>,
    error: Option<Value>,
}

const fn state_name(state: &TaskState, outcome: Option<&TaskOutcome>) -> &'static str {
    match (state, outcome) {
        (_, Some(TaskOutcome::Completed { .. })) => "completed",
        (_, Some(TaskOutcome::Failed { .. })) => "failed",
        (_, Some(TaskOutcome::Aborted { .. })) => "aborted",
        (_, Some(_)) => "ended",
        _ => "unfinished",
    }
}

fn steps(snapshot: &RunSnapshot) -> Vec<StepCapture> {
    snapshot
        .tasks
        .iter()
        .map(|detail| {
            let record = &detail.record;
            let outcome = record.terminal_outcome();
            let started = record.started_at.map(|at| at.0);
            let ended = record.ended_at.map(|at| at.0);
            StepCapture {
                step_key: record.step_key.as_ref().map(|key| key.as_str().to_owned()),
                task: bcode_workflow_plugin_models::workflow::task_label(record.id),
                kind: record.kind.clone(),
                status: state_name(&record.state, outcome),
                attempts: record.attempt + 1,
                started_at_ms: started,
                ended_at_ms: ended,
                duration_ms: started
                    .zip(ended)
                    .map(|(start, end)| end.saturating_sub(start)),
                child_session: detail.child_session.clone(),
                output: match outcome {
                    Some(TaskOutcome::Completed { result }) => Some(result.clone()),
                    _ => None,
                },
                error: match outcome {
                    Some(TaskOutcome::Failed { error }) => serde_json::to_value(error).ok(),
                    _ => None,
                },
            }
        })
        .collect()
}

/// Whether the run claims success.
fn claims_success(config: &WorkflowEvalConfig, snapshot: &RunSnapshot) -> bool {
    if snapshot.summary.status != RunStatus::Completed {
        return false;
    }
    let Some(pointer) = &config.success_pointer else {
        return true;
    };
    let Some(value) = snapshot
        .output
        .as_ref()
        .and_then(|output| output.pointer(pointer))
    else {
        return false;
    };
    if config.success_values.is_empty() {
        value == &Value::Bool(true)
    } else {
        config.success_values.contains(value)
    }
}

/// Grade what the run delivered. `None` when nothing is configured to grade it by.
///
/// # Errors
///
/// Returns an error when the grading itself broke, which says nothing about the answer.
fn grade(
    config: &WorkflowEvalConfig,
    suite_dir: &Path,
    workspace: &Path,
    rep_dir: &Path,
    output: &str,
) -> Result<Option<bool>, EvalError> {
    if config.expected_contains.is_empty()
        && config.expected_json.is_none()
        && config.oracle_command.is_none()
    {
        return Ok(None);
    }
    let answer = match &config.answer_file {
        Some(path) => {
            relative(path, "answer file")?;
            let file = workspace.join(path);
            if !file.is_file() {
                return Ok(Some(false));
            }
            let root = workspace.canonicalize()?;
            if !file.canonicalize()?.starts_with(root) {
                return Err(EvalError::Validation(
                    "answer file escapes the workspace".into(),
                ));
            }
            let mut answer = Vec::new();
            fs::File::open(file)?
                .take(MAX_ANSWER_BYTES + 1)
                .read_to_end(&mut answer)?;
            if answer.len() as u64 > MAX_ANSWER_BYTES {
                return Ok(Some(false));
            }
            // An answer that is no text is a wrong answer, not a broken grader.
            String::from_utf8_lossy(&answer).into_owned()
        }
        None => output.to_owned(),
    };
    let contains = config
        .expected_contains
        .iter()
        .all(|expected| answer.contains(expected));
    let json = config.expected_json.as_ref().is_none_or(|expected| {
        serde_json::from_str::<Value>(&answer).is_ok_and(|value| value == *expected)
    });
    let command = match &config.oracle_command {
        Some(command) => {
            let command = command
                .replace("{{suite_dir}}", &suite_dir.display().to_string())
                .replace("{{workspace}}", &workspace.display().to_string());
            let mut process = shell_command(&command);
            process
                .current_dir(workspace)
                .env("BCODE_EVAL_WORKSPACE", workspace)
                .env("BCODE_EVAL_ARTIFACT_DIR", rep_dir);
            let started = Instant::now();
            let (code, expired, _, _) =
                process::bounded_command(process, ORACLE_TIMEOUT, rep_dir, "oracle-command")?;
            if expired && started.elapsed() < ORACLE_TIMEOUT {
                return Err(EvalError::Validation(
                    "the run's execution budget ended before the oracle command's limit".into(),
                ));
            }
            code == Some(0) && !expired
        }
        None => true,
    };
    Ok(Some(contains && json && command))
}

/// What the run came to. `claimed` is whether it claimed success, or `None` when it did not
/// complete. `correct` is the grade, or `None` when the grading broke.
///
/// A negative control passes only when the run completed without claiming success. One that
/// crashed or was aborted never got to decide, so it was not measured.
const fn run_outcome(
    config: &WorkflowEvalConfig,
    timed_out: bool,
    claimed: Option<bool>,
    preserved: bool,
    correct: Option<bool>,
) -> EvalOutcome {
    if timed_out {
        EvalOutcome::TimedOut
    } else if !preserved {
        EvalOutcome::Failed
    } else if config.expect_rejection {
        match claimed {
            Some(false) => EvalOutcome::Passed,
            Some(true) => EvalOutcome::Failed,
            None => EvalOutcome::NotMeasured,
        }
    } else if !matches!(claimed, Some(true)) {
        EvalOutcome::Failed
    } else {
        match correct {
            Some(true) => EvalOutcome::Passed,
            Some(false) => EvalOutcome::Failed,
            None => EvalOutcome::GraderError,
        }
    }
}

fn preserved(
    config: &WorkflowEvalConfig,
    workspace: &Path,
) -> Result<Vec<(PathBuf, Vec<u8>)>, EvalError> {
    config
        .preserve_files
        .iter()
        .map(|path| {
            relative(path, "preserved file")?;
            Ok((path.clone(), fs::read(workspace.join(path))?))
        })
        .collect()
}

/// Follow `run` until it ends or `deadline` passes; the last snapshot and whether it timed out.
async fn follow(
    service: &Service,
    run: &RunId,
    deadline: Instant,
) -> Result<(RunSnapshot, bool), EvalError> {
    let mut after = None;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            let snapshot = service
                .call::<endpoint::InspectRunEndpoint>(&endpoint::InspectRunRequest {
                    request: InspectRunRequest { run: run.clone() },
                })
                .await?;
            return Ok((snapshot, true));
        }
        let wait = u64::try_from(remaining.as_millis())
            .unwrap_or(u64::MAX)
            .min(WATCH_WAIT_MS);
        let response = service
            .call::<endpoint::WatchRunEndpoint>(&endpoint::WatchRunRequest {
                request: WatchRunRequest {
                    run: run.clone(),
                    after_seq: after,
                    wait_ms: wait,
                },
            })
            .await?;
        after = Some(response.head_seq);
        if let Some(snapshot) = response.snapshot
            && snapshot.summary.status != RunStatus::Active
        {
            return Ok((*snapshot, false));
        }
    }
}

/// Execute one repetition of a workflow case.
pub fn execute(
    suite: &EvalSuite,
    case: &EvalCase,
    variant: &EvalVariant,
    rep_dir: &Path,
    workspace: &Path,
) -> Result<ExecutionOutput, EvalError> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(execute_async(suite, case, variant, rep_dir, workspace))
}

#[allow(clippy::too_many_lines)]
async fn execute_async(
    suite: &EvalSuite,
    case: &EvalCase,
    variant: &EvalVariant,
    rep_dir: &Path,
    workspace: &Path,
) -> Result<ExecutionOutput, EvalError> {
    let config = config(case, variant)?;
    let suite_dir = PathBuf::from(
        suite
            .metadata
            .get("suite_dir")
            .and_then(Value::as_str)
            .unwrap_or("."),
    );
    install_files(&config, &suite_dir, workspace)?;
    let before = preserved(&config, workspace)?;
    let prompt = rendered_prompt(case, variant);
    let request = StartRunRequest {
        definition: config.definition.clone(),
        input: with_prompt(&config.input, &prompt),
        params: with_prompt(&config.params, &prompt),
        workspace: Some(workspace.canonicalize()?.to_string_lossy().into_owned()),
        session: None,
        idempotency_key: None,
        // Eval runs keep the evaluated permission behavior: nothing is pre-approved.
        pre_approved_tools: Vec::new(),
        // Evaluation runs act with the isolated daemon's configuration.
        execution_recipe: None,
    };
    let _daemon_env = prepare_agent_daemon_isolation(variant, rep_dir)?;
    let client = bcode_client::BcodeClient::default_endpoint()
        .with_request_timeout(Duration::from_millis(MAX_WATCH_WAIT_MS + 20_000));
    let service = Service {
        client: client.clone(),
    };
    let policy = suite.run.resolved_timeout(case);
    let allowance = budget_allowance(Duration::from_millis(policy.timeout_ms), false);
    progress(format!(
        "workflow: variant={} case={} starting {}",
        variant.id, case.id, config.definition
    ));
    let start = Instant::now();
    let execution: Result<(StartRunResponse, RunSnapshot, bool, Option<EvalError>), EvalError> =
        async {
            client
                .ensure_daemon_available()
                .await
                .map_err(|error| EvalError::Client(error.to_string()))?;
            let started = service
                .call::<endpoint::StartRunEndpoint>(&endpoint::StartRunRequest {
                    request: request.clone(),
                })
                .await?;
            append_observation(
                rep_dir,
                &EvalObservation {
                    unix_ms: unix_ms(),
                    source: "workflow_started".into(),
                    payload: json!({ "run_id": started.run_id, "definition": config.definition }),
                },
            )?;
            let (snapshot, timed_out) =
                follow(&service, &started.run_id, start + allowance).await?;
            // The run is over its limit whether or not the abort reaches it; the daemon goes next.
            let abort_failure = if timed_out {
                service
                    .call::<endpoint::AbortEndpoint>(&endpoint::AbortRequest {
                        request: AbortRequest {
                            target: AbortTarget::Run {
                                run: started.run_id.clone(),
                            },
                            reason: Some("eval deadline exceeded".into()),
                        },
                    })
                    .await
                    .err()
            } else {
                None
            };
            Ok((started, snapshot, timed_out, abort_failure))
        }
        .await;
    let wall_time = start.elapsed();
    client.release_idle_connections();
    let cleanup =
        agent_cleanup::cleanup(None, agent_daemon_isolation_mode(variant) != "shared").await;
    write_json(rep_dir.join("workflow-cleanup.json"), &cleanup)?;
    let (started, snapshot, timed_out, abort_failure) = execution?;

    let steps = steps(&snapshot);
    let output_text = snapshot
        .output
        .as_ref()
        .map_or_default(|output| serde_json::to_string_pretty(output).unwrap_or_default());
    fs::write(rep_dir.join("stdout.log"), &output_text)?;
    write_json(rep_dir.join("workflow-run.json"), &snapshot)?;
    write_json(rep_dir.join("workflow-steps.json"), &steps)?;

    let completed = snapshot.summary.status == RunStatus::Completed;
    let claimed = claims_success(&config, &snapshot);
    let claim = completed.then_some(claimed);
    let graded = grade(&config, &suite_dir, workspace, rep_dir, &output_text);
    if let Err(error) = &graded {
        write_json(
            rep_dir.join("oracle-unavailable.json"),
            &json!({ "error": error.to_string() }),
        )?;
    }
    let preservation = before
        .iter()
        .all(|(path, bytes)| fs::read(workspace.join(path)).is_ok_and(|now| now == *bytes));
    // Nothing to grade by leaves the claim as the only requirement.
    let grade = graded.as_ref().ok().map(|correct| correct.unwrap_or(true));
    let correct = graded.as_ref().ok().copied().flatten();
    let outcome = run_outcome(&config, timed_out, claim, preservation, grade);
    // Unknown while the grade could still decide it.
    let false_completion = if claimed && (config.expect_rejection || !preservation) {
        Some(true)
    } else if claimed {
        grade.map(|correct| !correct)
    } else {
        // A negative control that did not complete could still have claimed success.
        (completed || !config.expect_rejection).then_some(false)
    };
    let oracle_passed = match run_outcome(&config, false, claim, preservation, grade) {
        EvalOutcome::GraderError | EvalOutcome::NotMeasured => None,
        verdict => Some(verdict == EvalOutcome::Passed),
    };

    let mut measurements = EvalMeasurementSet::new();
    let flag = |value: bool| if value { 1.0 } else { 0.0 };
    #[allow(clippy::cast_precision_loss)]
    let count = |value: usize| value as f64;
    #[allow(clippy::cast_precision_loss)]
    let millis = |value: u128| value as f64;
    measurements.insert(
        "workflow.wall_time_ms".into(),
        millis(wall_time.as_millis()),
    );
    measurements.insert("workflow.timed_out".into(), flag(timed_out));
    measurements.insert("workflow.run_completed".into(), flag(completed));
    measurements.insert("workflow.completion_claimed".into(), flag(claimed));
    measurements.insert("workflow.preservation_passed".into(), flag(preservation));
    for (name, value) in [
        ("workflow.oracle_passed", oracle_passed),
        ("workflow.false_completion", false_completion),
        ("workflow.artifact_correct", correct),
    ] {
        if let Some(value) = value {
            measurements.insert(name.into(), flag(value));
        }
    }
    measurements.insert("workflow.tasks".into(), count(steps.len()));
    measurements.insert(
        "workflow.failed_tasks".into(),
        count(steps.iter().filter(|step| step.status == "failed").count()),
    );
    measurements.insert(
        "workflow.agent_steps".into(),
        count(steps.iter().filter(|step| step.kind == "agent").count()),
    );
    measurements.insert(
        "workflow.iterations".into(),
        count(
            steps
                .iter()
                .filter(|step| step.kind == "loop.judge")
                .count(),
        ),
    );
    let mut durations: BTreeMap<&str, u64> = BTreeMap::new();
    for step in &steps {
        if let (Some(key), Some(duration)) = (step.step_key.as_deref(), step.duration_ms) {
            let leaf = key.rsplit('/').next().unwrap_or(key);
            let leaf = leaf.split('#').next().unwrap_or(leaf);
            *durations.entry(leaf).or_default() += duration;
        }
    }
    for (key, duration) in durations {
        #[allow(clippy::cast_precision_loss)]
        measurements.insert(format!("workflow.step.{key}.duration_ms"), duration as f64);
    }

    write_json(
        rep_dir.join("oracle.json"),
        &json!({
            "run_id": started.run_id,
            "status": snapshot.summary.status,
            "passed": oracle_passed,
            "outcome": outcome,
            "completion_claimed": claimed,
            "artifact_correct": correct,
            "preservation_passed": preservation,
            "false_completion": false_completion,
            "timed_out": timed_out,
        }),
    )?;
    append_observation(
        rep_dir,
        &EvalObservation {
            unix_ms: unix_ms(),
            source: "workflow_finished".into(),
            payload: json!({ "run_id": started.run_id, "status": snapshot.summary.status }),
        },
    )?;
    let mut diagnostics = Vec::new();
    if timed_out {
        diagnostics.push(EvalDiagnostic {
            severity: EvalDiagnosticSeverity::Error,
            message: "workflow deadline exceeded; the run was aborted".into(),
        });
    }
    if let Some(error) = abort_failure {
        diagnostics.push(EvalDiagnostic {
            severity: EvalDiagnosticSeverity::Warning,
            message: format!("the run over its deadline could not be aborted: {error}"),
        });
    }
    if let Err(error) = &graded {
        diagnostics.push(EvalDiagnostic {
            severity: EvalDiagnosticSeverity::Error,
            message: format!("grading the run broke: {error}"),
        });
    } else if outcome == EvalOutcome::Failed {
        diagnostics.push(EvalDiagnostic {
            severity: EvalDiagnosticSeverity::Error,
            message: format!(
                "the run missed its requirements (completion claimed: {claimed}, files preserved: {preservation}, answer correct: {})",
                correct.map_or_else(|| "not graded".to_owned(), |correct| correct.to_string())
            ),
        });
    }
    if outcome == EvalOutcome::NotMeasured {
        diagnostics.push(EvalDiagnostic {
            severity: EvalDiagnosticSeverity::Error,
            message: format!(
                "the negative control ended as {} instead of completing, so it rejected nothing",
                snapshot.summary.status.as_str()
            ),
        });
    }
    if let Some(error) = &snapshot.error {
        diagnostics.push(EvalDiagnostic {
            severity: EvalDiagnosticSeverity::Warning,
            message: format!("the run ended with {}: {}", error.code, error.message),
        });
    }
    if cleanup.failure.is_some() {
        diagnostics.push(EvalDiagnostic {
            severity: EvalDiagnosticSeverity::Error,
            message: "workflow daemon cleanup incomplete; observed outcome preserved".into(),
        });
    }
    Ok(ExecutionOutput {
        outcome,
        exit_code: Some(match outcome {
            EvalOutcome::Passed => 0,
            EvalOutcome::TimedOut => 124,
            _ => 1,
        }),
        measurements,
        diagnostics,
        artifacts: [
            ("stdout", "stdout.log"),
            ("workflow_run", "workflow-run.json"),
            ("workflow_steps", "workflow-steps.json"),
            ("oracle", "oracle.json"),
            ("workflow_cleanup", "workflow-cleanup.json"),
        ]
        .into_iter()
        .map(|(kind, path)| EvalArtifactRef {
            kind: kind.into(),
            path: PathBuf::from(path),
        })
        .collect(),
    })
}

#[cfg(test)]
mod tests;

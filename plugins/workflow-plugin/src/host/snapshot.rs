//! Run snapshots and run list entries, projected from the engine's records.

use bcode_workflow::models::{RunRecord, Schema, TaskOutcome, TaskRecord, TaskState};
use bcode_workflow::steps::{AGENT_KIND, WAIT_KIND};
use bcode_workflow::{Engine, EngineError, RunInspection};
use bcode_workflow_ui_models::{Gate, GateKind, RunSnapshot, RunSummary, TaskDetail};
use serde_json::Value;

use crate::agent::{memoed_session, recorded_session, waiting_on};

/// The run input, from the root task's input (`{ "scope": { "input", "params" } }`).
#[must_use]
pub fn run_input(root: Option<&TaskRecord>) -> Value {
    root.and_then(|task| task.input.pointer("/scope/input"))
        .cloned()
        .unwrap_or(Value::Null)
}

/// The run parameters, as [`run_input`].
#[must_use]
pub fn run_params(root: Option<&TaskRecord>) -> Value {
    root.and_then(|task| task.input.pointer("/scope/params"))
        .cloned()
        .unwrap_or(Value::Null)
}

/// Gates: tasks sleeping on signals. A `wait` on the signal `approval`, or one whose schema
/// requires just `approved`, is an approval; any other is an input. A `wait`'s evaluated
/// `prompt` is what the gate shows.
fn gates(tasks: &[TaskRecord]) -> Vec<Gate> {
    let mut gates = Vec::new();
    for task in tasks {
        let TaskState::Sleeping { signals, .. } = &task.state else {
            continue;
        };
        let schema = (task.kind == WAIT_KIND)
            .then(|| task.input.get("schema").cloned())
            .flatten()
            .filter(|schema| !schema.is_null());
        let approval_schema = schema
            .as_ref()
            .is_some_and(|schema| schema.get("required") == Some(&serde_json::json!(["approved"])));
        let prompt = (task.kind == WAIT_KIND)
            .then(|| task.input.get("prompt").and_then(Value::as_str))
            .flatten()
            .filter(|prompt| !prompt.trim().is_empty())
            .map(str::to_owned);
        for key in signals {
            let kind = if key.signal == "approval" || approval_schema {
                GateKind::Approval
            } else {
                GateKind::Input
            };
            gates.push(Gate {
                task: task.id,
                step_key: task.step_key.clone(),
                key: key.clone(),
                kind,
                schema: schema.clone().map(Schema),
                prompt: prompt.clone(),
            });
        }
    }
    gates
}

/// The child session an agent task runs in: memoed while it runs; once it ended, known only
/// from a `text` response's result or an error that names it.
fn child_session(task: &TaskRecord) -> Option<String> {
    if task.kind != AGENT_KIND {
        return None;
    }
    if let Some(session) = memoed_session(task) {
        return Some(session.session);
    }
    match task.terminal_outcome()? {
        TaskOutcome::Completed { result } => recorded_session(result),
        TaskOutcome::Failed { error } | TaskOutcome::Faulted { error } => {
            error.detail.as_ref().and_then(recorded_session)
        }
        _ => None,
    }
}

fn root_outcome(run: &RunRecord, tasks: &[TaskRecord]) -> Option<TaskOutcome> {
    tasks
        .iter()
        .find(|task| task.id == run.root_task)
        .and_then(TaskRecord::terminal_outcome)
        .cloned()
}

/// A run's list entry from its header and tasks.
#[must_use]
pub fn summary(run: &RunRecord, tasks: &[TaskRecord]) -> RunSummary {
    let open_gates = gates(tasks).len();
    let failed = tasks
        .iter()
        .filter(|task| {
            matches!(
                task.terminal_outcome(),
                Some(TaskOutcome::Failed { .. } | TaskOutcome::Faulted { .. })
            )
        })
        .count();
    let blocked = tasks
        .iter()
        .filter(|task| waiting_on(task).is_some())
        .count();
    RunSummary {
        run_id: run.id.clone(),
        definition: run.definition.clone(),
        status: run.status,
        created_at: run.created_at,
        ended_at: run.ended_at,
        open_gates: u32::try_from(open_gates).unwrap_or(u32::MAX),
        failed_tasks: u32::try_from(failed).unwrap_or(u32::MAX),
        blocked_on_person: u32::try_from(blocked).unwrap_or(u32::MAX),
        session: run.session.clone(),
        parent: run.parent.as_ref().map(|parent| parent.run_id.clone()),
        working_directory: run
            .working_directory
            .as_deref()
            .map(|path| path.to_string_lossy().into_owned()),
        pre_approved_tools: run.pre_approved_tools.clone(),
    }
}

/// A run's list entry from its header alone, for runs whose tasks are not read: its open gate,
/// failed task and blocked counts are zero.
#[must_use]
pub fn header_summary(run: &RunRecord) -> RunSummary {
    summary(run, &[])
}

/// The run view of `inspection`, with its pinned definition and the output records its tasks
/// wrote.
///
/// # Errors
///
/// * [`EngineError::Storage`] when the definition cannot be read.
pub async fn snapshot(
    engine: &Engine,
    inspection: RunInspection,
) -> Result<RunSnapshot, EngineError> {
    let RunInspection {
        run,
        tasks,
        graph,
        tree,
        outputs,
    } = inspection;
    let reader = engine.reader();
    let definition = reader.definition(&run.definition).await?;
    let root = tasks.iter().find(|task| task.id == run.root_task);
    let input = run_input(root);
    let outcome = root_outcome(&run, &tasks);
    let output = outcome.as_ref().and_then(TaskOutcome::result).cloned();
    let error = match outcome {
        Some(TaskOutcome::Failed { error } | TaskOutcome::Faulted { error }) => Some(error),
        _ => None,
    };
    let gates = gates(&tasks);
    let summary = summary(&run, &tasks);
    let tasks = tasks
        .into_iter()
        .map(|task| {
            let child = child_session(&task);
            let waiting = waiting_on(&task);
            let mut detail = TaskDetail::new(task);
            detail.child_session = child;
            detail.waiting_on = waiting;
            detail
        })
        .collect();
    Ok(RunSnapshot {
        summary,
        graph,
        tree,
        tasks,
        gates,
        outputs,
        definition: definition
            .as_ref()
            .and_then(bcode_workflow::models::definition_json),
        input,
        output,
        error,
    })
}

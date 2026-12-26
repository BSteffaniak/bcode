//! Continuing a finished loop or goal run, and answering a goal's clarification question.
//!
//! A continuation is a new run of the same template whose `continues` parameter names the
//! earlier run and carries what it established: for a goal its plan, the user's answers to
//! the planner, the checkpoints, evidence, summary and the evaluator's last handoff; for a loop
//! the evidence, summary and handoff. The earlier run is only read, never changed. The new run
//! keeps the earlier run's parameters, session and working directory, with a fresh iteration
//! allowance.

use bcode_workflow_models::{RunStatus, TaskOutcome, TaskRecord};
use bcode_workflow_plugin_models::StartRunRequest;
use bcode_workflow_plugin_models::ui::{Gate, RunSnapshot};
use serde_json::{Map, Value, json};

use crate::judge::JudgeOutput;
use crate::runs;
use crate::templates;

/// The signal a goal waits on while its planner needs the user.
pub const CLARIFICATION_SIGNAL: &str = "clarification";

/// The parameters of a run: the root task's `/scope/params`.
#[must_use]
pub fn run_params(snapshot: &RunSnapshot) -> Value {
    snapshot
        .tasks
        .iter()
        .find(|task| task.record.owner.is_none())
        .and_then(|task| task.record.input.pointer("/scope/params"))
        .cloned()
        .unwrap_or(Value::Null)
}

/// The run an earlier continuation continued, from its `continues` parameter.
#[must_use]
pub fn continued_run(snapshot: &RunSnapshot) -> Option<String> {
    run_params(snapshot)
        .pointer("/continues/run")
        .and_then(Value::as_str)
        .map(str::to_owned)
}

/// The output of the run's top-level step `key`, when it completed.
fn step_output<'a>(snapshot: &'a RunSnapshot, key: &str) -> Option<&'a Value> {
    snapshot
        .tasks
        .iter()
        .map(|task| &task.record)
        .filter(|task| {
            task.step_key
                .as_ref()
                .is_some_and(|step| step.as_str() == key)
        })
        .find_map(completed)
}

const fn completed(task: &TaskRecord) -> Option<&Value> {
    match task.terminal_outcome() {
        Some(TaskOutcome::Completed { result }) => Some(result),
        _ => None,
    }
}

/// The gate where a goal waits for the user's answer to its planner's question.
#[must_use]
pub fn clarification(snapshot: &RunSnapshot) -> Option<&Gate> {
    snapshot
        .gates
        .iter()
        .find(|gate| gate.key.signal == CLARIFICATION_SIGNAL)
}

/// The value that answers a clarification gate.
#[must_use]
pub fn answer_value(answer: &str) -> Value {
    json!({ "answer": answer })
}

/// Why the run of `template` in `snapshot` cannot be continued, if it can't.
fn refusal(snapshot: &RunSnapshot, template: &str) -> Option<String> {
    let summary = &snapshot.summary;
    let run = &summary.run_id;
    if template != templates::LOOP && template != templates::GOAL {
        return Some(format!("run {run} is a {template} run, not a loop or goal"));
    }
    if summary.status == RunStatus::Active {
        return Some(if clarification(snapshot).is_some() {
            format!(
                "{template} run {run} is waiting for your answer; give it with `/goal answer \
                 <text>` or `bcode goal answer {run} <text>`"
            )
        } else {
            format!(
                "{template} run {run} is still running; wait for it to end or stop it with \
                 `/{template} stop`"
            )
        });
    }
    runs::succeeded(snapshot).then(|| {
        format!(
            "{template} run {run} already reached its stop condition; start a new {template} \
             instead"
        )
    })
}

/// Add what a goal carries forward to `continues`: its plan, the user's answers, the
/// checkpoints as last evaluated and, for an unverified goal, the verification's gaps as the
/// next handoff.
fn carry_goal(
    snapshot: &RunSnapshot,
    last: Option<&JudgeOutput>,
    continues: &mut Map<String, Value>,
) -> Result<(), String> {
    let planning = step_output(snapshot, "planning")
        .filter(|planning| planning.pointer("/plan/outcome") == Some(&json!("ready")))
        .ok_or_else(|| {
            format!(
                "goal run {} ended before it had a plan, so there is nothing to continue; start \
                 a new goal",
                snapshot.summary.run_id
            )
        })?;
    let plan = planning["plan"].clone();
    let checkpoints = last
        .filter(|output| !output.checkpoints.is_empty())
        .map_or_else(
            || plan["checkpoints"].clone(),
            |output| json!(output.checkpoints),
        );
    if let Some(gaps) = snapshot
        .output
        .as_ref()
        .and_then(|output| output.get("gaps"))
        .and_then(Value::as_array)
        .filter(|gaps| !gaps.is_empty())
    {
        let gaps: Vec<&str> = gaps.iter().filter_map(Value::as_str).collect();
        continues.insert(
            "feedback".into(),
            json!({
                "attempted_action": "independent final verification",
                "made_progress": true,
                "next_action": format!(
                    "Close the gaps the final verification found: {}",
                    gaps.join("; ")
                ),
            }),
        );
    }
    continues.insert("plan".into(), plan);
    continues.insert(
        "clarifications".into(),
        planning
            .get("clarifications")
            .cloned()
            .unwrap_or_else(|| json!([])),
    );
    continues.insert("checkpoints".into(), checkpoints);
    Ok(())
}

/// Why `snapshot` cannot be continued, or the start request of the run that continues it,
/// granting `max_iterations` iterations (the template's default when `None`).
///
/// The request carries no model selection or pre-approved tools. Its idempotency key makes a
/// second start for the same run return the first continuation.
///
/// # Errors
///
/// * The run is not a loop or goal run, is still active, already reached its objective, has
///   no parameters, or (for a goal) ended before it had a plan.
pub fn continuation(
    snapshot: &RunSnapshot,
    max_iterations: Option<u64>,
) -> Result<StartRunRequest, String> {
    let summary = &snapshot.summary;
    let template = summary.definition.name.as_str();
    let run = &summary.run_id;
    if let Some(refusal) = refusal(snapshot, template) {
        return Err(refusal);
    }
    let Value::Object(mut params) = run_params(snapshot) else {
        return Err(format!("run {run} has no parameters to continue from"));
    };
    let earlier = params
        .remove("continues")
        .and_then(|continues| continues.get("iterations").and_then(Value::as_u64))
        .unwrap_or(0);
    params.remove("max_iterations");
    if let Some(max) = max_iterations {
        params.insert("max_iterations".into(), max.into());
    }
    let judged = runs::iterations(snapshot);
    let last = judged.last();
    let mut continues = Map::new();
    continues.insert("run".into(), run.to_string().into());
    continues.insert("iterations".into(), (earlier + judged.len() as u64).into());
    continues.insert(
        "evidence".into(),
        json!(
            last.map(|output| output.evidence.clone())
                .unwrap_or_default()
        ),
    );
    continues.insert(
        "summary".into(),
        last.map(|output| output.summary.clone())
            .unwrap_or_default()
            .into(),
    );
    continues.insert(
        "feedback".into(),
        last.and_then(|output| output.feedback.as_ref())
            .map_or(Value::Null, |feedback| json!(feedback)),
    );
    if template == templates::GOAL {
        carry_goal(snapshot, last, &mut continues)?;
    }
    params.insert("continues".into(), Value::Object(continues));
    Ok(StartRunRequest {
        params: Value::Object(params),
        workspace: summary.working_directory.clone(),
        session: summary.session.clone(),
        // Continuing the same run again returns the run that already continues it.
        idempotency_key: Some(format!("{template}-continues-{run}")),
        ..StartRunRequest::new(template, Value::Null)
    })
}

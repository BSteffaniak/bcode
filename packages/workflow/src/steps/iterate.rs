//! `bcode.loop`: repeats a body until an expression holds or a maximum is reached.
//!
//! Iteration `i` runs as a child keyed `<step>#<i>` that sees `iteration` and `previous`, the
//! last iteration's output. After it completes, `until` is evaluated with `output` and
//! `iteration`. Without `max` the loop is bounded only by the run's admission limits.

use async_trait::async_trait;
use bcode_workflow_models::{Exhaustion, JoinPolicy, LoopStep, TaskError, TaskId, TaskOutcome};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::scope::{child_scope, evaluate, instantiate_body, plan_variables};
use super::{LOOP_KIND, parse};
use crate::registry::{PhaseResult, TaskKind};
use crate::runtime::{ChildSpec, NextState, TaskRuntime};

#[derive(Debug, Deserialize)]
struct LoopInput {
    step: LoopStep,
    #[serde(default)]
    scope: Value,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Progress {
    #[serde(default)]
    iteration: u64,
    #[serde(default)]
    previous: Value,
}

/// The loop kind.
#[derive(Debug, Clone, Copy)]
pub struct LoopKind;

/// Park on iteration `child`, creating it first when `spec` is given.
async fn await_iteration(
    runtime: &mut TaskRuntime,
    spec: Option<ChildSpec>,
    existing: Option<TaskId>,
    checkpoint: Value,
) -> PhaseResult {
    runtime
        .commit(move |tx, _| {
            let id = match (&spec, existing) {
                (Some(spec), _) => tx.create_child(spec.clone()),
                (None, Some(id)) => id,
                (None, None) => {
                    return Err(TaskError::terminal(
                        "missing_iteration",
                        "nothing to wait on",
                    ));
                }
            };
            Ok(Some(NextState::Wait {
                on: vec![id],
                policy: JoinPolicy::AllSettled,
                checkpoint: checkpoint.clone(),
            }))
        })
        .await
}

/// Whether the loop is done after an iteration produced `output`.
fn until_holds(
    runtime: &TaskRuntime,
    step: &LoopStep,
    key: &str,
    scope: &Value,
    output: &Value,
) -> Result<bool, TaskError> {
    let Some(until) = &step.until else {
        return Ok(false);
    };
    let mut variables = plan_variables(scope, &serde_json::Map::new());
    variables.insert("output".into(), output.clone());
    match evaluate(runtime, key, until.source(), &variables)? {
        Value::Bool(done) => Ok(done),
        other => Err(TaskError::terminal(
            "expression_failed",
            format!("loop {key}: until must be a boolean, got {other}"),
        )),
    }
}

#[async_trait]
impl TaskKind for LoopKind {
    fn name(&self) -> &'static str {
        LOOP_KIND
    }

    async fn run_phase(&self, runtime: &mut TaskRuntime) -> PhaseResult {
        let input: LoopInput = parse(runtime.input(), "loop input")?;
        let progress: Progress = if runtime.checkpoint().is_null() {
            Progress::default()
        } else {
            parse(runtime.checkpoint(), "loop checkpoint")?
        };
        let checkpoint = serde_json::to_value(&progress).unwrap_or(Value::Null);
        let key = runtime
            .record()
            .step_key
            .as_ref()
            .map_or_else(|| "loop".to_owned(), ToString::to_string);
        let iteration_key = format!("{key}#{}", progress.iteration);
        let child = runtime.children().await?.into_iter().find(|task| {
            task.step_key
                .as_ref()
                .is_some_and(|key| *key.as_str() == iteration_key)
        });
        let scope = child_scope(
            &input.scope,
            &[
                ("iteration", json!(progress.iteration)),
                ("previous", progress.previous.clone()),
            ],
        );
        let output = match child {
            None => {
                match instantiate_body(runtime, &input.step.body, iteration_key.into(), &scope)
                    .await?
                {
                    Some(spec) => {
                        return await_iteration(runtime, Some(spec), None, checkpoint).await;
                    }
                    None => Value::Null,
                }
            }
            Some(task) => match task.terminal_outcome() {
                Some(TaskOutcome::Completed { result }) => result.clone(),
                Some(outcome) => {
                    return Err(TaskError::terminal(
                        "iteration_failed",
                        format!(
                            "iteration {} of {key} ended {}",
                            progress.iteration,
                            outcome.status_name()
                        ),
                    )
                    .with_detail(serde_json::to_value(outcome).unwrap_or(Value::Null))
                    .into());
                }
                None => return await_iteration(runtime, None, Some(task.id), checkpoint).await,
            },
        };
        if until_holds(runtime, &input.step, &key, &scope, &output)? {
            return runtime.complete(output).await;
        }
        let next = progress.iteration + 1;
        if input.step.max.is_some_and(|max| next >= u64::from(max)) {
            return match input.step.on_exhausted {
                Exhaustion::Emit => runtime.complete(output).await,
                Exhaustion::Fail => Err(TaskError::terminal(
                    "loop_exhausted",
                    format!("loop {key} reached its maximum of {next} iterations"),
                )
                .with_detail(json!({ "output": output }))
                .into()),
            };
        }
        runtime
            .advance(
                serde_json::to_value(Progress {
                    iteration: next,
                    previous: output,
                })
                .unwrap_or(Value::Null),
            )
            .await
    }
}

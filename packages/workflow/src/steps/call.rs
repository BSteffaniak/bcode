//! `bcode.call`: runs a child workflow run pinned to an exact definition.
//!
//! The child run is admitted idempotently per calling task, and its identity is memoized
//! before the task parks, so a rerun after a crash reattaches to the same child run. The child
//! run's outcome arrives as a signal in the same commit that ends it. Aborting the call aborts
//! the child run and waits for it to end, so abort stays bottom-up across runs.

use async_trait::async_trait;
use bcode_workflow_models::{
    DefinitionRef, EffectClass, RunId, SignalState, TaskError, TaskOutcome,
};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{CALL_KIND, parse, phase};
use crate::registry::{PhaseResult, TaskKind};
use crate::runtime::{TaskRuntime, call_done_key};

const CHILD_RUN: &str = "child_run";

#[derive(Debug, Deserialize)]
struct CallInput {
    definition: DefinitionRef,
    #[serde(default)]
    input: Value,
    #[serde(default)]
    params: Value,
}

/// The call kind.
#[derive(Debug, Clone, Copy)]
pub struct CallKind;

fn child_run(runtime: &TaskRuntime) -> Option<RunId> {
    runtime
        .memo_value(CHILD_RUN)
        .and_then(Value::as_str)
        .map(RunId::from)
}

#[async_trait]
impl TaskKind for CallKind {
    fn name(&self) -> &str {
        CALL_KIND
    }

    fn effect(&self) -> EffectClass {
        EffectClass::Reconcilable
    }

    async fn run_phase(&self, runtime: &mut TaskRuntime) -> PhaseResult {
        let input: CallInput = parse(runtime.input(), "call input")?;
        if phase(runtime.checkpoint()) == "start" {
            let run = if let Some(run) = child_run(runtime) {
                run
            } else {
                let started = runtime
                    .start_child_run(input.definition, input.input, input.params)
                    .await?;
                let winner = runtime
                    .memo(CHILD_RUN, Value::String(started.into_inner()))
                    .await?;
                RunId::new(winner.as_str().unwrap_or_default())
            };
            return runtime
                .sleep(None, vec![call_done_key(&run)], json!({ "phase": "await" }))
                .await;
        }
        let run = child_run(runtime).ok_or_else(|| {
            TaskError::terminal("missing_child_run", "the called run was not recorded")
        })?;
        let outcome = runtime
            .signal(&call_done_key(&run))
            .await?
            .and_then(|signal| signal.value)
            .and_then(|value| serde_json::from_value::<TaskOutcome>(value).ok())
            .ok_or_else(|| {
                TaskError::terminal(
                    "missing_call_outcome",
                    "the called run's outcome is missing",
                )
            })?;
        match outcome {
            TaskOutcome::Completed { result } => runtime.complete(result).await,
            other => Err(TaskError::terminal(
                "call_failed",
                format!("called run {run} ended {}", other.status_name()),
            )
            .with_detail(serde_json::to_value(&other).unwrap_or(Value::Null))
            .into()),
        }
    }

    async fn abort(&self, runtime: &mut TaskRuntime) -> PhaseResult {
        let reason = runtime.record().abort_reason.clone();
        let Some(run) = child_run(runtime) else {
            return runtime.finish(TaskOutcome::Aborted { reason }).await;
        };
        let key = call_done_key(&run);
        let ended = runtime
            .signal(&key)
            .await?
            .is_some_and(|signal| signal.state != SignalState::Expired);
        if ended || phase(runtime.checkpoint()) == "abort_wait" {
            return runtime.finish(TaskOutcome::Aborted { reason }).await;
        }
        runtime
            .request_run_abort(&run, reason.as_deref().unwrap_or("caller aborted"))
            .await?;
        runtime
            .sleep(None, vec![key], json!({ "phase": "abort_wait" }))
            .await
    }
}

//! `bcode.block`: runs a plan of steps by their dependencies.
//!
//! Each phase reads the plan document and the block's children, fails the block when a step
//! failed (its live siblings are then aborted by the `completing` hold), starts every step
//! whose dependencies completed, and parks until one of its running steps settles. A step whose
//! guard is false, or whose dependency was skipped, is skipped. The plan lives in a
//! `bcode.plan` document so plan edits can change steps that have not started.

use std::collections::BTreeMap;

use async_trait::async_trait;
use bcode_workflow_models::{
    DocumentId, DocumentScope, FailureClass, JoinPolicy, PlanDocument, TaskError, TaskId,
    TaskOutcome, TaskRecord,
};
use serde_json::{Map, Value, json};

use super::scope::{BlockInput, instantiate, output_ref, plan_variables, step_entry, step_path};
use super::{BLOCK_KIND, parse};
use crate::plan::validate_steps;
use crate::registry::{PhaseResult, TaskKind};
use crate::runtime::{ChildSpec, DocumentWrite, NextState, PhaseError, RuntimeError, TaskRuntime};
use crate::storage::StorageReader;

const MAX_PLAN_RACES: usize = 8;

/// The address of a block task's plan document.
#[must_use]
pub fn plan_document_id(task: TaskId) -> DocumentId {
    DocumentId::new(format!("plan/{}", task.0))
}

/// The plan a block starts with, from its inline steps or its pinned definition.
///
/// # Errors
///
/// * A terminal failure for an invalid input, an unknown definition or an invalid plan.
pub async fn initial_plan(
    storage: &dyn StorageReader,
    input: &Value,
) -> Result<PlanDocument, TaskError> {
    let input: BlockInput = parse(input, "block input")?;
    let block = match (input.block, input.definition) {
        (Some(block), _) => block,
        (None, Some(definition)) => storage
            .definition(&definition)
            .await
            .map_err(|error| TaskError::transient("storage", error.to_string()))?
            .ok_or_else(|| {
                TaskError::terminal(
                    "definition_not_found",
                    format!("definition {definition} is not pinned"),
                )
            })?
            .block(),
        (None, None) => {
            return Err(TaskError::terminal(
                "invalid_input",
                "a block needs steps or a definition",
            ));
        }
    };
    validate_steps(&block.steps).map_err(|error| TaskError::terminal("invalid_plan", error))?;
    Ok(PlanDocument {
        steps: block.steps,
        output_from: block.output_from,
        ..PlanDocument::default()
    })
}

/// The block kind.
#[derive(Debug, Clone, Copy)]
pub struct BlockKind;

#[async_trait]
impl TaskKind for BlockKind {
    fn name(&self) -> &str {
        BLOCK_KIND
    }

    async fn run_phase(&self, runtime: &mut TaskRuntime) -> PhaseResult {
        for _ in 0..MAX_PLAN_RACES {
            match schedule(runtime).await {
                Err(PhaseError::Runtime(RuntimeError::Conflict(_))) => {}
                other => return other,
            }
        }
        Err(RuntimeError::Conflict("plan kept changing".into()).into())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Settled {
    Completed,
    Skipped,
}

/// What a scheduling phase learned from the plan and the block's children.
struct Progress {
    plan: PlanDocument,
    children: BTreeMap<TaskId, TaskRecord>,
    settled: BTreeMap<String, Settled>,
    /// `steps.<key>` expression variables of settled steps.
    steps: Map<String, Value>,
    live: Vec<TaskId>,
    launches: Vec<(String, ChildSpec)>,
}

impl Progress {
    fn skip(&mut self, key: &str) {
        self.settled.insert(key.to_owned(), Settled::Skipped);
        self.plan.skipped.insert(key.to_owned());
        self.steps.insert(
            key.to_owned(),
            json!({ "status": "skipped", "output": null }),
        );
    }

    fn pending(&self, key: &str) -> bool {
        !self.plan.is_settled_or_started(key)
            && !self.settled.contains_key(key)
            && !self.launches.iter().any(|(launched, _)| launched == key)
    }

    fn any_need(&self, needs: &[String], state: Settled) -> bool {
        needs
            .iter()
            .any(|need| self.settled.get(need) == Some(&state))
    }

    fn all_needs(&self, needs: &[String], state: Settled) -> bool {
        needs
            .iter()
            .all(|need| self.settled.get(need) == Some(&state))
    }

    fn complete(&self) -> bool {
        self.plan
            .steps
            .iter()
            .all(|step| self.settled.contains_key(&step.key))
    }
}

/// Read the plan and children. Returns the failure of a step that ended without completing.
fn observe(plan: PlanDocument, children: Vec<TaskRecord>) -> Result<Progress, TaskError> {
    let children: BTreeMap<TaskId, TaskRecord> =
        children.into_iter().map(|task| (task.id, task)).collect();
    let mut progress = Progress {
        plan,
        children,
        settled: BTreeMap::new(),
        steps: Map::new(),
        live: Vec::new(),
        launches: Vec::new(),
    };
    for key in progress.plan.skipped.clone() {
        progress.skip(&key);
    }
    for (key, task) in &progress.plan.started {
        let Some(child) = progress.children.get(task) else {
            continue;
        };
        match child.terminal_outcome() {
            Some(outcome @ TaskOutcome::Completed { .. }) => {
                progress.steps.insert(key.clone(), step_entry(outcome));
                progress.settled.insert(key.clone(), Settled::Completed);
            }
            Some(outcome) => {
                let class = match outcome {
                    TaskOutcome::Failed { error } => error.class,
                    _ => FailureClass::Terminal,
                };
                return Err(TaskError::new(
                    class,
                    "step_failed",
                    format!("step {key} ended {}", outcome.status_name()),
                )
                .with_detail(serde_json::to_value(outcome).unwrap_or(Value::Null)));
            }
            None => progress.live.push(child.id),
        }
    }
    Ok(progress)
}

/// Start every step whose dependencies completed, skipping those whose guard is false or
/// whose dependency was skipped, until nothing more can start.
async fn launch_ready(
    runtime: &TaskRuntime,
    input: &BlockInput,
    progress: &mut Progress,
) -> Result<(), TaskError> {
    let prefix = runtime.record().step_key.clone();
    loop {
        let mut progressed = false;
        for step in progress.plan.steps.clone() {
            if !progress.pending(&step.key) {
                continue;
            }
            if progress.any_need(&step.needs, Settled::Skipped) {
                progress.skip(&step.key);
                progressed = true;
                continue;
            }
            if !progress.all_needs(&step.needs, Settled::Completed) {
                continue;
            }
            let upstream = step
                .needs
                .iter()
                .filter_map(|need| progress.plan.started.get(need))
                .filter_map(|task| progress.children.get(task))
                .filter_map(output_ref)
                .collect();
            let variables = plan_variables(&input.scope, &progress.steps);
            let key = step_path(prefix.as_ref(), &step.key);
            if let Some(spec) =
                instantiate(runtime, &step, key, &variables, &input.scope, upstream).await?
            {
                progress.launches.push((step.key.clone(), spec));
            } else {
                progress.skip(&step.key);
                progressed = true;
            }
        }
        if !progressed {
            return Ok(());
        }
    }
}

async fn schedule(runtime: &mut TaskRuntime) -> PhaseResult {
    let input: BlockInput = parse(runtime.input(), "block input")?;
    let id = plan_document_id(runtime.task_id());
    let (plan, base) = match runtime.document(&id).await? {
        Some(document) => (
            parse::<PlanDocument>(&document.value, "plan document")?,
            Some(document.revision),
        ),
        None => (
            initial_plan(&*runtime.core.storage, runtime.input()).await?,
            None,
        ),
    };
    let mut progress = match observe(plan, runtime.children().await?) {
        Ok(progress) => progress,
        Err(error) => return runtime.finish(TaskOutcome::Failed { error }).await,
    };
    launch_ready(runtime, &input, &mut progress).await?;
    let output = if progress.complete() {
        Some(match &progress.plan.output_from {
            Some(expr) => super::scope::evaluate(
                runtime,
                "output_from",
                expr.source(),
                &plan_variables(&input.scope, &progress.steps),
            )?,
            None => Value::Null,
        })
    } else {
        None
    };
    if output.is_none() && progress.launches.is_empty() && progress.live.is_empty() {
        return runtime
            .finish(TaskOutcome::Failed {
                error: TaskError::terminal(
                    "unsatisfiable_plan",
                    "steps remain whose dependencies can never complete",
                ),
            })
            .await;
    }
    let round = runtime
        .checkpoint()
        .get("round")
        .and_then(Value::as_u64)
        .unwrap_or(0)
        + 1;
    let task = runtime.task_id();
    let Progress {
        plan,
        live,
        launches,
        ..
    } = progress;
    runtime
        .commit(move |tx, _| {
            let mut plan = plan.clone();
            let mut waiting = live.clone();
            for (key, spec) in &launches {
                let child = tx.create_child(spec.clone());
                plan.started.insert(key.clone(), child);
                waiting.push(child);
            }
            tx.write_document(DocumentWrite {
                id: id.clone(),
                scope: DocumentScope::Task { task },
                kind: PlanDocument::KIND.into(),
                version: 1,
                value: serde_json::to_value(&plan).unwrap_or(Value::Null),
                base,
            });
            Ok(Some(output.as_ref().map_or_else(
                || NextState::Wait {
                    on: waiting,
                    policy: JoinPolicy::Any,
                    checkpoint: json!({ "phase": "schedule", "round": round }),
                },
                |result| {
                    NextState::Finish(TaskOutcome::Completed {
                        result: result.clone(),
                    })
                },
            )))
        })
        .await
}

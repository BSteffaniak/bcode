//! `bcode.map`: fans a body out over a list.
//!
//! Each element runs as its own child keyed `<step>[<index>]`, at most `concurrency` at once.
//! The join policy decides the outcome:
//!
//! * `all_settled`: completes with every element's outcome, in order;
//! * `fail_fast`: completes with every output, or fails on the first failure after aborting
//!   the elements still running;
//! * `any`: completes with the first completed output and aborts the rest.

use std::collections::{BTreeMap, BTreeSet};

use async_trait::async_trait;
use bcode_workflow_models::{JoinPolicy, MapStep, TaskError, TaskId, TaskOutcome, TaskRecord};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::scope::{child_scope, instantiate_body};
use super::{MAP_KIND, parse};
use crate::registry::{PhaseResult, TaskKind};
use crate::runtime::{ChildSpec, NextState, TaskRuntime};

#[derive(Debug, Deserialize)]
struct MapInput {
    map: MapStep,
    #[serde(default)]
    items: Vec<Value>,
    #[serde(default)]
    scope: Value,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Progress {
    #[serde(default)]
    next: usize,
    #[serde(default)]
    skipped: BTreeSet<usize>,
    #[serde(default)]
    round: u64,
}

/// The map kind.
#[derive(Debug, Clone, Copy)]
pub struct MapKind;

fn element_index(task: &TaskRecord) -> Option<usize> {
    let key = task.step_key.as_ref()?.as_str();
    let open = key.rfind('[')?;
    key.get(open + 1..key.len().checked_sub(1)?)?.parse().ok()
}

#[async_trait]
impl TaskKind for MapKind {
    fn name(&self) -> &str {
        MAP_KIND
    }

    #[allow(clippy::too_many_lines)]
    async fn run_phase(&self, runtime: &mut TaskRuntime) -> PhaseResult {
        let input: MapInput = parse(runtime.input(), "map input")?;
        let mut progress: Progress = if runtime.checkpoint().is_null() {
            Progress::default()
        } else {
            parse(runtime.checkpoint(), "map checkpoint")?
        };
        let key = runtime
            .record()
            .step_key
            .as_ref()
            .map_or_else(|| "map".to_owned(), ToString::to_string);
        let total = input.items.len();
        let children: BTreeMap<usize, TaskRecord> = runtime
            .children()
            .await?
            .into_iter()
            .filter_map(|task| element_index(&task).map(|index| (index, task)))
            .collect();
        let mut live: Vec<TaskId> = Vec::new();
        let mut first_failure: Option<TaskOutcome> = None;
        let mut first_completed: Option<Value> = None;
        for index in 0..progress.next {
            if progress.skipped.contains(&index) {
                first_completed.get_or_insert(Value::Null);
                continue;
            }
            match children.get(&index) {
                Some(task) => match task.terminal_outcome() {
                    Some(TaskOutcome::Completed { result }) => {
                        first_completed.get_or_insert_with(|| result.clone());
                    }
                    Some(outcome) => {
                        let replace = first_failure.as_ref().is_none_or(|first| {
                            matches!(first, TaskOutcome::Aborted { .. })
                                && !matches!(outcome, TaskOutcome::Aborted { .. })
                        });
                        if replace {
                            first_failure = Some(outcome.clone());
                        }
                    }
                    None => live.push(task.id),
                },
                None => {
                    return Err(TaskError::terminal(
                        "missing_element",
                        format!("element {index} of {key} has no task"),
                    )
                    .into());
                }
            }
        }
        let join = input.map.join;
        if join == JoinPolicy::Any
            && let Some(result) = first_completed
        {
            let abort = live.clone();
            return runtime
                .commit(move |tx, _| {
                    for id in &abort {
                        tx.abort_child(*id);
                    }
                    Ok(Some(NextState::Finish(TaskOutcome::Completed {
                        result: result.clone(),
                    })))
                })
                .await;
        }
        if join == JoinPolicy::FailFast
            && let Some(failure) = first_failure
        {
            if live.is_empty() {
                return Err(failure_error(&key, &failure).into());
            }
            let abort = live.clone();
            progress.round += 1;
            let checkpoint = serde_json::to_value(&progress).unwrap_or(Value::Null);
            return runtime
                .commit(move |tx, _| {
                    for id in &abort {
                        tx.abort_child(*id);
                    }
                    Ok(Some(NextState::Wait {
                        on: abort.clone(),
                        policy: JoinPolicy::AllSettled,
                        checkpoint: checkpoint.clone(),
                    }))
                })
                .await;
        }
        let limit = input.map.concurrency.map_or(usize::MAX, |limit| {
            usize::try_from(limit).unwrap_or(usize::MAX).max(1)
        });
        let mut launches: Vec<ChildSpec> = Vec::new();
        while progress.next < total && live.len() + launches.len() < limit {
            let index = progress.next;
            let scope = child_scope(
                &input.scope,
                &[
                    ("item", input.items[index].clone()),
                    ("index", json!(index)),
                ],
            );
            let element = format!("{key}[{index}]");
            match instantiate_body(runtime, &input.map.body, element.into(), &scope).await? {
                Some(spec) => launches.push(spec),
                None => {
                    progress.skipped.insert(index);
                }
            }
            progress.next += 1;
        }
        let all_launched = progress.next == total;
        if all_launched && live.is_empty() && launches.is_empty() {
            let outcome = match join {
                JoinPolicy::Any if total == 0 => TaskOutcome::Completed {
                    result: Value::Null,
                },
                JoinPolicy::Any => {
                    return Err(TaskError::terminal(
                        "no_element_completed",
                        format!("no element of {key} completed"),
                    )
                    .into());
                }
                JoinPolicy::FailFast => TaskOutcome::Completed {
                    result: Value::Array(
                        (0..total)
                            .map(|index| {
                                children
                                    .get(&index)
                                    .and_then(TaskRecord::terminal_outcome)
                                    .and_then(TaskOutcome::result)
                                    .cloned()
                                    .unwrap_or(Value::Null)
                            })
                            .collect(),
                    ),
                },
                JoinPolicy::AllSettled => TaskOutcome::Completed {
                    result: Value::Array(
                        (0..total)
                            .map(|index| {
                                children
                                    .get(&index)
                                    .and_then(TaskRecord::terminal_outcome)
                                    .map_or_else(
                                        || json!({ "status": "skipped" }),
                                        |outcome| {
                                            serde_json::to_value(outcome).unwrap_or(Value::Null)
                                        },
                                    )
                            })
                            .collect(),
                    ),
                },
            };
            return runtime.finish(outcome).await;
        }
        progress.round += 1;
        let checkpoint = serde_json::to_value(&progress).unwrap_or(Value::Null);
        let launched_before: Vec<TaskId> = children.values().map(|task| task.id).collect();
        runtime
            .commit(move |tx, _| {
                let mut waiting = live.clone();
                let mut all = launched_before.clone();
                for spec in &launches {
                    let id = tx.create_child(spec.clone());
                    waiting.push(id);
                    all.push(id);
                }
                let (on, policy) = if all_launched && join == JoinPolicy::FailFast {
                    (all, JoinPolicy::FailFast)
                } else {
                    (waiting, JoinPolicy::Any)
                };
                Ok(Some(NextState::Wait {
                    on,
                    policy,
                    checkpoint: checkpoint.clone(),
                }))
            })
            .await
    }
}

fn failure_error(key: &str, outcome: &TaskOutcome) -> TaskError {
    let class = match outcome {
        TaskOutcome::Failed { error } => error.class,
        _ => bcode_workflow_models::FailureClass::Terminal,
    };
    TaskError::new(
        class,
        "element_failed",
        format!("an element of {key} ended {}", outcome.status_name()),
    )
    .with_detail(serde_json::to_value(outcome).unwrap_or(Value::Null))
}

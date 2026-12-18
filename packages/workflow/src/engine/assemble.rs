//! Turning a task's described writes into one commit batch.
//!
//! The rules here apply to every transition a task makes, whether it commits for itself or the
//! scheduler writes it: a terminal outcome is held as `completing` while owned work (child
//! tasks and child runs) is live,
//! and the final terminal record retires task documents, writes the step's output record and,
//! for a root task, ends the run and notifies a calling task.

use std::collections::BTreeSet;

use bcode_workflow_models::{
    CommitRecord, DocumentRecord, DocumentScope, OutputRecord, RunRecord, RunStatus, SignalRecord,
    SignalState, TaskError, TaskId, TaskOutcome, TaskRecord, TaskState, Timestamp,
};
use serde_json::{Value, json};

use super::core::{Core, OwnedRun};
use crate::hash::content_hash;
use crate::runtime::{DocumentWrite, NextState, RuntimeError, call_done_key};
use crate::schema;
use crate::storage::{Authority, CommitBatch};

/// Writes a commit closure described.
pub struct Ops {
    pub children: Vec<TaskRecord>,
    pub documents: Vec<DocumentWrite>,
    pub abort_children: Vec<bcode_workflow_models::TaskId>,
    pub memos: Vec<(String, Value)>,
    pub effect_open: Option<String>,
}

/// The records and cross-run deliveries that make a task terminal.
#[derive(Debug, Default)]
pub struct Finalized {
    pub records: Vec<CommitRecord>,
    pub deliveries: Vec<SignalRecord>,
}

/// Make `record` terminal with `outcome`. `documents` are the run's documents; those scoped to
/// the task are retired.
pub fn finalize(
    record: &mut TaskRecord,
    outcome: TaskOutcome,
    now: Timestamp,
    run: &RunRecord,
    documents: &[DocumentRecord],
) -> Finalized {
    let outcome = timed_out_outcome(record, outcome);
    let mut finalized = Finalized::default();
    if let (TaskOutcome::Completed { result }, Some(step_key), Some(definition)) =
        (&outcome, &record.step_key, &record.definition)
    {
        finalized.records.push(CommitRecord::Output(OutputRecord {
            definition: definition.clone(),
            step_key: step_key.clone(),
            partition_key: record.partition_key.clone(),
            content_hash: content_hash(result),
            code_version: Some(format!("{}@{}", record.kind, record.version)),
            upstream: record.upstream.clone(),
            run_id: record.run_id.clone(),
            task_id: record.id,
            value: result.clone(),
            at: now,
        }));
    }
    for document in documents {
        if document.scope == (DocumentScope::Task { task: record.id }) && !document.retired {
            finalized
                .records
                .push(CommitRecord::Document(DocumentRecord {
                    retired: true,
                    revision: document.revision + 1,
                    ..document.clone()
                }));
        }
    }
    if record.id == run.root_task {
        finalized.records.push(CommitRecord::RunStatus {
            status: RunStatus::from_outcome(&outcome),
        });
        if let Some(parent) = &run.parent {
            finalized.deliveries.push(SignalRecord {
                run_id: parent.run_id.clone(),
                task_id: parent.task_id,
                key: call_done_key(&run.id),
                value: Some(serde_json::to_value(&outcome).unwrap_or(Value::Null)),
                state: SignalState::Delivered,
                at: now,
                revision: 1,
            });
        }
    }
    record.state = TaskState::Terminal { outcome };
    record.memos.clear();
    record.effect_open = None;
    record.ended_at = Some(now);
    finalized
}

/// A timed-out task that did not complete fails with `timeout`, whatever its abort handler
/// decided.
fn timed_out_outcome(record: &TaskRecord, outcome: TaskOutcome) -> TaskOutcome {
    if !record.timed_out || outcome.is_completed() {
        return outcome;
    }
    TaskOutcome::Failed {
        error: TaskError::terminal(
            "timeout",
            format!(
                "the step did not finish within its timeout of {} ms",
                record.timeout_ms.unwrap_or_default()
            ),
        )
        .with_detail(serde_json::to_value(&outcome).unwrap_or(Value::Null)),
    }
}

/// A `completed` outcome whose result violates the task's output schema becomes a terminal
/// `output_schema_violation` failure.
fn checked_outcome(record: &TaskRecord, outcome: TaskOutcome) -> TaskOutcome {
    let (TaskOutcome::Completed { result }, Some(schema)) = (&outcome, &record.output_schema)
    else {
        return outcome;
    };
    match schema::check_value(&schema.0, result) {
        Ok(()) => outcome,
        Err(violations) => TaskOutcome::Failed {
            error: TaskError::terminal(
                "output_schema_violation",
                format!(
                    "the output does not match the declared schema: {}",
                    violations.join("; ")
                ),
            )
            .with_detail(json!({ "output": result, "violations": violations })),
        },
    }
}

/// Fail with `wait_cycle` when waiting on `on` would make `current` wait on itself through
/// other waiting tasks. `created` are tasks created in the same commit, which wait on nothing.
async fn check_wait_cycle(
    core: &Core,
    run_id: &bcode_workflow_models::RunId,
    current: TaskId,
    on: &[TaskId],
    created: &[TaskRecord],
) -> Result<(), RuntimeError> {
    let mut stack: Vec<TaskId> = on.to_vec();
    let mut seen = BTreeSet::new();
    while let Some(id) = stack.pop() {
        if id == current {
            return Err(RuntimeError::Invalid(format!(
                "waiting on {on:?} would make task {} wait on itself",
                crate::models::task_label(current)
            )));
        }
        if !seen.insert(id) || created.iter().any(|task| task.id == id) {
            continue;
        }
        if let Some(task) = core.storage.task(run_id, id).await?
            && let TaskState::Waiting { on, .. } = task.state
        {
            stack.extend(on);
        }
    }
    Ok(())
}

/// Hold `outcome` as `completing`, dropping memos.
pub fn hold(record: &mut TaskRecord, outcome: TaskOutcome) {
    record.state = TaskState::Completing { outcome };
    record.memos.clear();
    record.effect_open = None;
}

/// Make `record` terminal within a commit that also carries `extra`. Task documents the commit
/// writes are retired as written rather than again.
fn finish_now(
    record: &mut TaskRecord,
    extra: &mut Vec<CommitRecord>,
    outcome: TaskOutcome,
    now: Timestamp,
    run: &bcode_workflow_models::RunRecord,
    documents: Vec<DocumentRecord>,
) -> Vec<SignalRecord> {
    let mut written = std::collections::BTreeSet::new();
    for other in extra.iter_mut() {
        if let CommitRecord::Document(document) = other
            && document.scope == (DocumentScope::Task { task: record.id })
        {
            document.retired = true;
            written.insert(document.id.clone());
        }
    }
    let documents: Vec<DocumentRecord> = documents
        .into_iter()
        .filter(|document| !written.contains(&document.id))
        .collect();
    let finalized = finalize(record, outcome, now, run, &documents);
    extra.extend(finalized.records);
    finalized.deliveries
}

/// A task record being written and the other records of its commit.
struct Draft {
    record: TaskRecord,
    extra: Vec<CommitRecord>,
}

/// Apply the task's next state to `record`, adding terminal records to `extra` and returning
/// cross-run deliveries.
async fn transition(
    core: &Core,
    owned: &OwnedRun,
    current: &TaskRecord,
    draft: &mut Draft,
    children: &[TaskRecord],
    next: Option<NextState>,
    now: Timestamp,
) -> Result<Vec<SignalRecord>, RuntimeError> {
    let run_id = &owned.run.id;
    let Draft { record, extra } = draft;
    let mut deliveries = Vec::new();
    let checkpoint = current.state.checkpoint().cloned().unwrap_or(Value::Null);
    match next {
        None => {}
        Some(NextState::Checkpoint(next_checkpoint)) => {
            let same = next_checkpoint == checkpoint;
            let wake = if same {
                current.state.wake().cloned()
            } else {
                record.restarts = 0;
                None
            };
            record.state = TaskState::Running {
                checkpoint: next_checkpoint,
                wake,
            };
            record.effect_open = None;
        }
        Some(NextState::Wait {
            on,
            policy,
            checkpoint,
        }) => {
            for id in &on {
                if *id == current.id {
                    return Err(RuntimeError::Invalid("a task cannot wait on itself".into()));
                }
                let known = children.iter().any(|child| child.id == *id)
                    || core.storage.task(run_id, *id).await?.is_some();
                if !known {
                    return Err(RuntimeError::Invalid(format!(
                        "wait on unknown task {}",
                        crate::models::task_label(*id)
                    )));
                }
            }
            check_wait_cycle(core, run_id, current.id, &on, children).await?;
            record.state = TaskState::Waiting {
                checkpoint,
                on,
                policy,
            };
            record.restarts = 0;
            record.effect_open = None;
        }
        Some(NextState::Sleep {
            until,
            signals,
            checkpoint,
        }) => {
            if until.is_none() && signals.is_empty() {
                return Err(RuntimeError::Invalid(
                    "a sleep needs a deadline or signals".into(),
                ));
            }
            for key in &signals {
                if let Some(signal) = core.storage.signal(run_id, current.id, key).await?
                    && signal.state != SignalState::Delivered
                {
                    return Err(RuntimeError::Invalid(format!(
                        "signal key {key} already served a wait"
                    )));
                }
            }
            record.state = TaskState::Sleeping {
                checkpoint,
                until,
                signals,
            };
            record.restarts = 0;
            record.effect_open = None;
        }
        Some(NextState::Finish(outcome)) => {
            let outcome = checked_outcome(current, outcome);
            let live_children = !children.is_empty()
                || core
                    .storage
                    .children(run_id, current.id)
                    .await?
                    .iter()
                    .any(TaskRecord::is_live)
                || core
                    .live_child_runs(&owned.run)
                    .await?
                    .iter()
                    .any(|child| child.owner == current.id);
            record.restarts = 0;
            if live_children {
                hold(record, outcome);
            } else {
                let documents = core.storage.documents(run_id).await?;
                deliveries = finish_now(record, extra, outcome, now, &owned.run, documents);
            }
        }
    }
    Ok(deliveries)
}

/// Build the commit for a task's own transition.
pub async fn task_commit(
    core: &Core,
    owned: &OwnedRun,
    current: &TaskRecord,
    ops: Ops,
    next: Option<NextState>,
    now: Timestamp,
) -> Result<(CommitBatch, TaskRecord), RuntimeError> {
    let run_id = &owned.run.id;
    let mut record = current.clone();
    record.revision += 1;
    for (name, value) in ops.memos {
        record.memos.entry(name).or_insert(value);
    }
    if let Some(effect) = ops.effect_open {
        record.effect_open = Some(effect);
    }
    let mut extra = Vec::new();
    for id in ops.abort_children {
        let Some(mut child) = core.storage.task(run_id, id).await? else {
            return Err(RuntimeError::Invalid(format!(
                "task {} not found",
                crate::models::task_label(id)
            )));
        };
        if child.owner != Some(current.id) {
            return Err(RuntimeError::Invalid(format!(
                "task {} is not owned",
                crate::models::task_label(id)
            )));
        }
        if child.is_live() && !child.abort_requested {
            child.abort_requested = true;
            child.abort_reason = Some("aborted by owner".into());
            child.revision += 1;
            extra.push(CommitRecord::Task(Box::new(child)));
        }
    }
    for write in ops.documents {
        extra.push(CommitRecord::Document(DocumentRecord {
            run_id: run_id.clone(),
            id: write.id,
            scope: write.scope,
            kind: write.kind,
            version: write.version,
            value: write.value,
            retired: false,
            revision: write.base.map_or(1, |base| base + 1),
        }));
    }
    let mut draft = Draft { record, extra };
    let deliveries = transition(core, owned, current, &mut draft, &ops.children, next, now).await?;
    let Draft { record, extra } = draft;
    let mut records = vec![CommitRecord::Task(Box::new(record.clone()))];
    records.extend(
        ops.children
            .into_iter()
            .map(|child| CommitRecord::Task(Box::new(child))),
    );
    records.extend(extra);
    Ok((
        CommitBatch {
            run_id: run_id.clone(),
            authority: Authority::Lease(owned.lease.clone()),
            preconditions: Vec::new(),
            records,
            deliveries,
            at: now,
        },
        record,
    ))
}

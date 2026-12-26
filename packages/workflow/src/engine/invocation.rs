//! Running a reserved task's phases.
//!
//! An invocation runs phases in sequence until the task parks, ends, or stops making durable
//! progress:
//!
//! * a task that is no longer running stops the invocation;
//! * an abort mark that appeared in run mode hands the task back as `pending`, so the next
//!   pass starts its abort handler once its owned work drained;
//! * an uncaught panic faults the task;
//! * a failure is retried by its retry policy when transient, and otherwise fails the task;
//! * a phase that returned without changing the checkpoint faults the task;
//! * a phase still running when the task's timeout passes is dropped, and the task is marked
//!   timed out and handed back as `pending`, so its abort handler runs once its owned work
//!   drained and it then fails with `timeout`.

use std::sync::Arc;

use std::collections::{BTreeMap, BTreeSet};

use bcode_workflow_models::{
    AttemptFailure, CommitAuthor, CommitRecord, FailureClass, TaskError, TaskId, TaskOutcome,
    TaskRecord, TaskState, Timestamp,
};
use futures::FutureExt as _;

use super::assemble::{Ops, task_commit};
use super::core::{Core, OwnedRun};
use crate::error::Refusal;
use crate::registry::TaskKind;
use crate::runtime::{AbortSignal, NextState, PhaseError, RuntimeError, TaskRuntime};

/// Commits read per poll while watching for abort requests.
const ABORT_WATCH_PAGE: usize = 256;
use crate::storage::{Authority, CommitBatch, CommitOutcome};

/// How many retried failures a task's record keeps.
const MAX_KEPT_FAILURES: usize = 16;

/// A reserved task and the kind that runs it.
pub struct Invocation {
    pub owned: Arc<OwnedRun>,
    pub kind: Arc<dyn TaskKind>,
    pub record: TaskRecord,
}

enum Step {
    Continue,
    Stop,
}

/// Run a reserved task's phases.
pub async fn invoke(core: Arc<Core>, invocation: Invocation) {
    let Invocation {
        owned,
        kind,
        record,
    } = invocation;
    let abort_mode = record.abort_requested;
    let (abort_sender, abort_receiver) = tokio::sync::watch::channel(false);
    let watch = (!abort_mode).then(|| {
        watch_aborts(
            Arc::clone(&core),
            Arc::clone(&owned),
            record.id,
            abort_sender,
        )
    });
    let mut runtime = TaskRuntime {
        core: Arc::clone(&core),
        owned,
        record,
        abort_mode,
        abort: AbortSignal::new(abort_receiver),
    };
    let phases = run_phases(&core, &kind, &mut runtime, abort_mode);
    match watch {
        Some(watch) => {
            tokio::select! {
                () = phases => {}
                () = watch => {}
            }
        }
        None => phases.await,
    }
}

/// Fire `abort` once an abort request reaching `task` is appended to its run's line: one for
/// the task, for a task owning it, or for the whole run. Requests made through this engine
/// are seen when committed, others within the engine's watch interval. Never returns.
async fn watch_aborts(
    core: Arc<Core>,
    owned: Arc<OwnedRun>,
    task: TaskId,
    abort: tokio::sync::watch::Sender<bool>,
) {
    let mut commits = core.commits.subscribe();
    let mut after = owned.inbox_seq.load(std::sync::atomic::Ordering::SeqCst);
    let mut lineage: Option<BTreeSet<TaskId>> = None;
    loop {
        tokio::select! {
            changed = commits.changed() => {
                if changed.is_err() {
                    break;
                }
            }
            () = tokio::time::sleep(core.config.watch_poll) => {}
        }
        let Ok(page) = core
            .storage
            .commits(&owned.run.id, after, ABORT_WATCH_PAGE)
            .await
        else {
            continue;
        };
        let Some(last) = page.last().map(|commit| commit.seq) else {
            continue;
        };
        after = last;
        let targets: Vec<Option<TaskId>> = page
            .iter()
            .filter(|commit| commit.author == CommitAuthor::External)
            .flat_map(|commit| &commit.records)
            .filter_map(|record| match record {
                CommitRecord::AbortRequested { task, .. } => Some(*task),
                _ => None,
            })
            .collect();
        if targets.is_empty() {
            continue;
        }
        if lineage.is_none() {
            lineage = Some(task_lineage(&core, &owned, task).await);
        }
        let reaches = |target: &Option<TaskId>| {
            target.is_none_or(|target| lineage.as_ref().is_some_and(|set| set.contains(&target)))
        };
        if targets.iter().any(reaches) {
            let _ = abort.send(true);
            break;
        }
    }
    std::future::pending::<()>().await;
}

/// `task` and every task owning it.
async fn task_lineage(core: &Core, owned: &OwnedRun, task: TaskId) -> BTreeSet<TaskId> {
    let mut lineage = BTreeSet::from([task]);
    let Ok(tasks) = core.storage.tasks(&owned.run.id).await else {
        return lineage;
    };
    let owners: BTreeMap<TaskId, Option<TaskId>> = tasks
        .iter()
        .map(|record| (record.id, record.owner))
        .collect();
    let mut current = task;
    while let Some(Some(owner)) = owners.get(&current) {
        if !lineage.insert(*owner) {
            break;
        }
        current = *owner;
    }
    lineage
}

/// Run a reserved task's phases until it parks, ends or stops.
async fn run_phases(
    core: &Arc<Core>,
    kind: &Arc<dyn TaskKind>,
    runtime: &mut TaskRuntime,
    abort_mode: bool,
) {
    loop {
        let before = runtime.record.state.checkpoint().cloned();
        let deadline = runtime
            .record
            .deadline()
            .filter(|_| !abort_mode && !runtime.record.timed_out);
        let clock = Arc::clone(&core.clock);
        let phase = if abort_mode {
            kind.abort(runtime)
        } else {
            kind.run_phase(runtime)
        };
        let phase = std::panic::AssertUnwindSafe(phase).catch_unwind();
        let result = match deadline {
            Some(deadline) => {
                tokio::select! {
                    result = phase => Some(result),
                    () = clock.sleep_until(deadline) => None,
                }
            }
            None => Some(phase.await),
        };
        let Some(result) = result else {
            time_out(runtime).await;
            return;
        };
        let step = match result {
            Err(panic) => {
                let message = panic
                    .downcast_ref::<&str>()
                    .map(|text| (*text).to_owned())
                    .or_else(|| panic.downcast_ref::<String>().cloned())
                    .unwrap_or_else(|| "phase panicked".into());
                fault(runtime, "panic", message).await;
                Step::Stop
            }
            Ok(Err(PhaseError::Task(error))) => {
                if abort_mode {
                    fault(runtime, "abort_failed", error.message).await;
                } else {
                    fail(runtime, error).await;
                }
                Step::Stop
            }
            Ok(Err(PhaseError::Runtime(error))) => stopped(runtime, error).await,
            Ok(Ok(())) => after_phase(runtime, before.as_ref(), abort_mode).await,
        };
        if matches!(step, Step::Stop) {
            return;
        }
    }
}

async fn after_phase(
    runtime: &mut TaskRuntime,
    before: Option<&serde_json::Value>,
    abort_mode: bool,
) -> Step {
    if runtime.reload().await.is_err() {
        return Step::Stop;
    }
    let TaskState::Running { checkpoint, .. } = &runtime.record.state else {
        return Step::Stop;
    };
    if abort_mode {
        fault(
            runtime,
            "no_outcome",
            "abort handler returned without an outcome".into(),
        )
        .await;
        return Step::Stop;
    }
    if Some(checkpoint) == before {
        fault(
            runtime,
            "no_progress",
            "phase made no durable progress".into(),
        )
        .await;
        return Step::Stop;
    }
    if runtime.record.abort_requested {
        handover(runtime).await;
        return Step::Stop;
    }
    Step::Continue
}

async fn stopped(runtime: &mut TaskRuntime, error: RuntimeError) -> Step {
    match error {
        RuntimeError::LeaseLost => {}
        RuntimeError::Storage(_) => cut_off(runtime).await,
        RuntimeError::Invalid(message) => fault(runtime, "invalid_state", message).await,
        RuntimeError::Stopped | RuntimeError::Conflict(_) => {
            if runtime.reload().await.is_ok() {
                handover(runtime).await;
            }
        }
    }
    Step::Stop
}

/// Write the scheduler's own state for the task, bypassing the run-mode abort gate.
async fn write(runtime: &mut TaskRuntime, next: NextState, retried: Option<AttemptFailure>) {
    for _ in 0..4 {
        if !matches!(runtime.record.state, TaskState::Running { .. }) {
            return;
        }
        let now = runtime.core.clock.now();
        let ops = Ops {
            children: Vec::new(),
            documents: Vec::new(),
            abort_children: Vec::new(),
            memos: Vec::new(),
            effect_open: None,
        };
        let Ok((mut batch, mut record)) = task_commit(
            &runtime.core,
            &runtime.owned,
            &runtime.record,
            ops,
            Some(next.clone()),
            now,
        )
        .await
        else {
            return;
        };
        if let Some(failure) = &retried {
            note_retry(&mut record, failure);
            if let Some(bcode_workflow_models::CommitRecord::Task(first)) =
                batch.records.first_mut()
            {
                note_retry(first, failure);
            }
        }
        match runtime.core.commit(batch).await {
            Ok(CommitOutcome::Stored { .. }) => {
                runtime.record = record;
                return;
            }
            Ok(CommitOutcome::Refused(Refusal::Conflict(_))) => {
                if runtime.reload().await.is_err() {
                    return;
                }
            }
            Ok(CommitOutcome::Refused(Refusal::StaleLease { .. } | Refusal::RunEnded)) => {
                runtime.core.forget(&runtime.owned.run.id).await;
                return;
            }
            Ok(CommitOutcome::Refused(_)) => return,
            Err(_) => {
                cut_off(runtime).await;
                return;
            }
        }
    }
}

/// Give up a run whose task was left running by a storage failure, such as a busy database.
///
/// The task's durable state still says `running`, and no invocation of this engine runs it
/// any more. The run is dropped from this engine's owned set; the next pass adopts it again
/// (its lease names this engine), and adoption recovers the task as a crash would have: it
/// reruns from its checkpoint, or fails as `interrupted` when it was cut off inside an
/// `unsafe` effect. Invocations of the run still in flight in this pass keep their lease
/// until then.
async fn cut_off(runtime: &TaskRuntime) {
    tracing::warn!(
        run = %runtime.owned.run.id,
        task = runtime.record.id.0,
        "workflow storage failed mid-phase; recovering the run on the next pass"
    );
    runtime.core.forget(&runtime.owned.run.id).await;
}

async fn fault(runtime: &mut TaskRuntime, code: &str, message: String) {
    let outcome = TaskOutcome::Faulted {
        error: TaskError::new(FailureClass::Terminal, code, message),
    };
    write(runtime, NextState::Finish(outcome), None).await;
}

/// Count the retry after `failure`, keeping it with the latest ones before it.
fn note_retry(record: &mut TaskRecord, failure: &AttemptFailure) {
    record.attempt = failure.attempt + 1;
    record.failures.push(failure.clone());
    let excess = record.failures.len().saturating_sub(MAX_KEPT_FAILURES);
    record.failures.drain(..excess);
}

async fn fail(runtime: &mut TaskRuntime, error: TaskError) {
    let attempt = runtime.record.attempt + 1;
    let retry = runtime
        .record
        .retry
        .as_ref()
        .filter(|policy| error.class == FailureClass::Transient && attempt < policy.max_attempts)
        .map(|policy| policy.backoff_ms(attempt));
    if let Some(backoff) = retry {
        let checkpoint = runtime.checkpoint().clone();
        let now = runtime.core.clock.now();
        let until: Timestamp = now.plus_millis(backoff);
        let failure = AttemptFailure {
            attempt: runtime.record.attempt,
            error: TaskError {
                detail: None,
                ..error
            },
            at: now,
        };
        write(
            runtime,
            NextState::Sleep {
                until: Some(until),
                signals: Vec::new(),
                checkpoint,
            },
            Some(failure),
        )
        .await;
    } else {
        write(
            runtime,
            NextState::Finish(TaskOutcome::Failed { error }),
            None,
        )
        .await;
    }
}

/// Mark a running task timed out and hand it back as `pending` for its abort handler.
async fn time_out(runtime: &mut TaskRuntime) {
    for _ in 0..4 {
        if runtime.reload().await.is_err() {
            return;
        }
        let mut record = runtime.record.clone();
        let TaskState::Running { checkpoint, wake } = record.state.clone() else {
            return;
        };
        record.state = TaskState::Pending { checkpoint, wake };
        record.timed_out = true;
        if !record.abort_requested {
            record.abort_requested = true;
            record.abort_reason = Some("timeout".into());
        }
        record.revision += 1;
        let batch = CommitBatch {
            run_id: runtime.owned.run.id.clone(),
            authority: Authority::Lease(runtime.owned.lease.clone()),
            preconditions: Vec::new(),
            records: vec![bcode_workflow_models::CommitRecord::Task(record.clone())],
            deliveries: Vec::new(),
            at: runtime.core.clock.now(),
        };
        match runtime.core.commit(batch).await {
            Ok(CommitOutcome::Stored { .. }) => {
                runtime.record = record;
                return;
            }
            Ok(CommitOutcome::Refused(Refusal::Conflict(_))) => {}
            Ok(CommitOutcome::Refused(Refusal::StaleLease { .. } | Refusal::RunEnded)) => {
                runtime.core.forget(&runtime.owned.run.id).await;
                return;
            }
            Ok(CommitOutcome::Refused(_)) | Err(_) => return,
        }
    }
}

/// Hand a running task back as `pending` at its checkpoint without counting a restart.
async fn handover(runtime: &mut TaskRuntime) {
    let mut record = runtime.record.clone();
    let TaskState::Running { checkpoint, wake } = record.state.clone() else {
        return;
    };
    record.state = TaskState::Pending { checkpoint, wake };
    record.revision += 1;
    let batch = CommitBatch {
        run_id: runtime.owned.run.id.clone(),
        authority: Authority::Lease(runtime.owned.lease.clone()),
        preconditions: Vec::new(),
        records: vec![bcode_workflow_models::CommitRecord::Task(record.clone())],
        deliveries: Vec::new(),
        at: runtime.core.clock.now(),
    };
    if let Ok(CommitOutcome::Stored { .. }) = runtime.core.commit(batch).await {
        runtime.record = record;
    }
}

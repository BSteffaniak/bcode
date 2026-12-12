//! Running a reserved task's phases.
//!
//! An invocation runs phases in sequence until the task parks, ends, or stops making durable
//! progress. Before each phase it applies, in order:
//!
//! 1. a task that is no longer running stops the invocation;
//! 2. an abort mark that appeared in run mode hands the task back as `pending`, so the next
//!    pass starts its abort handler once its owned work drained;
//! 3. an uncaught panic faults the task;
//! 4. a failure is retried by its retry policy when transient, and otherwise fails the task;
//! 5. a phase that returned without changing the checkpoint faults the task;
//! 6. a phase still running when the task's timeout passes is dropped, and the task is marked
//!    timed out and handed back as `pending`, so its abort handler runs once its owned work
//!    drained and it then fails with `timeout`.

use std::sync::Arc;

use bcode_workflow_models::{
    FailureClass, TaskError, TaskOutcome, TaskRecord, TaskState, Timestamp,
};
use futures::FutureExt as _;

use super::assemble::{Ops, task_commit};
use super::core::{Core, OwnedRun};
use crate::error::Refusal;
use crate::registry::TaskKind;
use crate::runtime::{NextState, PhaseError, RuntimeError, TaskRuntime};
use crate::storage::{Authority, CommitBatch, CommitOutcome};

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
    let mut runtime = TaskRuntime {
        core: Arc::clone(&core),
        owned,
        record,
        abort_mode,
    };
    loop {
        let before = runtime.record.state.checkpoint().cloned();
        let deadline = runtime
            .record
            .deadline()
            .filter(|_| !abort_mode && !runtime.record.timed_out);
        let clock = Arc::clone(&core.clock);
        let phase = if abort_mode {
            kind.abort(&mut runtime)
        } else {
            kind.run_phase(&mut runtime)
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
            time_out(&mut runtime).await;
            return;
        };
        let step = match result {
            Err(panic) => {
                let message = panic
                    .downcast_ref::<&str>()
                    .map(|text| (*text).to_owned())
                    .or_else(|| panic.downcast_ref::<String>().cloned())
                    .unwrap_or_else(|| "phase panicked".into());
                fault(&mut runtime, "panic", message).await;
                Step::Stop
            }
            Ok(Err(PhaseError::Task(error))) => {
                if abort_mode {
                    fault(&mut runtime, "abort_failed", error.message).await;
                } else {
                    fail(&mut runtime, error).await;
                }
                Step::Stop
            }
            Ok(Err(PhaseError::Runtime(error))) => stopped(&mut runtime, error).await,
            Ok(Ok(())) => after_phase(&mut runtime, before.as_ref(), abort_mode).await,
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
        RuntimeError::LeaseLost | RuntimeError::Storage(_) => {}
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
async fn write(runtime: &mut TaskRuntime, next: NextState, attempt: Option<u32>) {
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
        if let Some(attempt) = attempt {
            record.attempt = attempt;
            if let Some(bcode_workflow_models::CommitRecord::Task(first)) =
                batch.records.first_mut()
            {
                first.attempt = attempt;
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
            Ok(CommitOutcome::Refused(_)) | Err(_) => return,
        }
    }
}

async fn fault(runtime: &mut TaskRuntime, code: &str, message: String) {
    let outcome = TaskOutcome::Faulted {
        error: TaskError::new(FailureClass::Terminal, code, message),
    };
    write(runtime, NextState::Finish(outcome), None).await;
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
        let until: Timestamp = runtime.core.clock.now().plus_millis(backoff);
        write(
            runtime,
            NextState::Sleep {
                until: Some(until),
                signals: Vec::new(),
                checkpoint,
            },
            Some(attempt),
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
            records: vec![bcode_workflow_models::CommitRecord::Task(Box::new(
                record.clone(),
            ))],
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
        records: vec![bcode_workflow_models::CommitRecord::Task(Box::new(
            record.clone(),
        ))],
        deliveries: Vec::new(),
        at: runtime.core.clock.now(),
    };
    if let Ok(CommitOutcome::Stored { .. }) = runtime.core.commit(batch).await {
        runtime.record = record;
    }
}

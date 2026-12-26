//! The handle a phase uses to read state and commit its next state.
//!
//! Every runtime commit is gated on the task's current durable record: it rereads the record
//! on conflict, refuses once the task is no longer running, and refuses once an abort mark
//! appears in run mode. The commit's closure may run more than once, so it must only describe
//! writes, never perform effects.

use std::sync::Arc;

use bcode_workflow_models::{
    DefinitionRef, DocumentId, DocumentRecord, DocumentScope, EffectClass, JoinPolicy, OutputRef,
    PartitionKey, RetryPolicy, RunId, RunRecord, Schema, SignalKey, SignalRecord, StepKey,
    TaskError, TaskId, TaskOutcome, TaskRecord, TaskState, Timestamp, Workflow,
};
use serde_json::Value;
use thiserror::Error;

use crate::engine::core::{Core, OwnedRun};
use crate::engine::{admission, assemble};
use crate::error::{EngineError, Refusal, StorageError};
use crate::expr::ExpressionEvaluator;
use crate::storage::CommitOutcome;

const MAX_COMMIT_ATTEMPTS: usize = 8;

/// Why a runtime operation could not proceed. The invocation should end; the scheduler
/// decides what happens to the task.
#[derive(Debug, Error)]
pub enum RuntimeError {
    /// The task is no longer running, or an abort was requested.
    #[error("invocation stopped")]
    Stopped,
    /// This engine no longer holds the run's lease.
    #[error("run lease lost")]
    LeaseLost,
    /// A document changed since the phase read it, or concurrent changes kept a commit from
    /// being stored.
    #[error("conflict: {0}")]
    Conflict(String),
    /// The phase asked for something invalid, such as waiting on an unknown task.
    #[error("invalid: {0}")]
    Invalid(String),
    /// Storage failed.
    #[error(transparent)]
    Storage(#[from] StorageError),
}

/// Why a phase ended without committing its next state.
#[derive(Debug, Error)]
pub enum PhaseError {
    /// The task failed. Retry policies apply to transient failures.
    #[error("task failed: {0:?}")]
    Task(TaskError),
    /// The runtime stopped the phase.
    #[error(transparent)]
    Runtime(#[from] RuntimeError),
}

impl From<StorageError> for PhaseError {
    fn from(value: StorageError) -> Self {
        Self::Runtime(RuntimeError::Storage(value))
    }
}

/// A state a task commits for itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NextState {
    /// Continue running at a new checkpoint.
    Checkpoint(Value),
    /// Park until owned tasks settle as `policy` says.
    Wait {
        /// The tasks to wait on.
        on: Vec<TaskId>,
        /// When the wait ends.
        policy: JoinPolicy,
        /// The checkpoint to resume at.
        checkpoint: Value,
    },
    /// Park until `until` or until a listed signal key holds an unused value.
    Sleep {
        /// Wake time.
        until: Option<Timestamp>,
        /// Signal keys that wake the task.
        signals: Vec<SignalKey>,
        /// The checkpoint to resume at.
        checkpoint: Value,
    },
    /// End with an outcome. Held as `completing` while owned work is live.
    Finish(TaskOutcome),
}

/// A task to create as a child of the committing task.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChildSpec {
    /// The task kind.
    pub kind: String,
    /// The kind version; the registered version when absent.
    pub version: Option<u32>,
    /// The task's input.
    pub input: Value,
    /// The definition step it executes.
    pub step_key: Option<StepKey>,
    /// The partition it executes.
    pub partition_key: Option<PartitionKey>,
    /// Lineage of its inputs.
    pub upstream: Vec<OutputRef>,
    /// Overrides the kind's effect class.
    pub effect: Option<EffectClass>,
    /// Retry policy; when absent the child is not retried, whatever the run's default.
    pub retry: Option<RetryPolicy>,
    /// Schema a `completed` result must match.
    pub output_schema: Option<Schema>,
    /// Maximum time from first start to outcome, in milliseconds.
    pub timeout_ms: Option<u64>,
}

impl ChildSpec {
    /// A child of `kind` with `input` and nothing else.
    #[must_use]
    pub fn new(kind: impl Into<String>, input: Value) -> Self {
        Self {
            kind: kind.into(),
            version: None,
            input,
            step_key: None,
            partition_key: None,
            upstream: Vec::new(),
            effect: None,
            retry: None,
            output_schema: None,
            timeout_ms: None,
        }
    }

    /// Set the step key.
    #[must_use]
    pub fn with_step_key(mut self, key: impl Into<StepKey>) -> Self {
        self.step_key = Some(key.into());
        self
    }

    /// Set the effect class.
    #[must_use]
    pub const fn with_effect(mut self, effect: EffectClass) -> Self {
        self.effect = Some(effect);
        self
    }

    /// Set the retry policy.
    #[must_use]
    pub const fn with_retry(mut self, retry: RetryPolicy) -> Self {
        self.retry = Some(retry);
        self
    }

    /// Set the timeout.
    #[must_use]
    pub const fn with_timeout_ms(mut self, timeout_ms: u64) -> Self {
        self.timeout_ms = Some(timeout_ms);
        self
    }
}

/// A document write within a commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DocumentWrite {
    /// The document's address.
    pub id: DocumentId,
    /// Its scope.
    pub scope: DocumentScope,
    /// Its kind.
    pub kind: String,
    /// The kind's schema version.
    pub version: u32,
    /// The new value.
    pub value: Value,
    /// The revision the writer read; `None` creates the document. A different stored revision
    /// fails the commit with [`RuntimeError::Conflict`].
    pub base: Option<u64>,
}

/// The writes a commit closure describes.
pub struct Tx<'a> {
    pub(crate) owned: &'a OwnedRun,
    pub(crate) core: &'a Core,
    pub(crate) task: TaskId,
    pub(crate) now: Timestamp,
    pub(crate) children: Vec<TaskRecord>,
    pub(crate) documents: Vec<DocumentWrite>,
    pub(crate) abort_children: Vec<TaskId>,
    pub(crate) memos: Vec<(String, Value)>,
    pub(crate) effect_open: Option<String>,
}

impl Tx<'_> {
    /// Create an owned child task, returning its identity.
    pub fn create_child(&mut self, spec: ChildSpec) -> TaskId {
        let id = self.owned.allocate();
        let kind = self.core.registry.get(&spec.kind);
        let version = spec
            .version
            .or_else(|| kind.as_ref().map(|kind| kind.version()))
            .unwrap_or(1);
        let effect = spec
            .effect
            .or_else(|| kind.as_ref().map(|kind| kind.effect()))
            .unwrap_or_default();
        self.children.push(TaskRecord {
            run_id: self.owned.run.id.clone(),
            id,
            kind: spec.kind,
            version,
            owner: Some(self.task),
            step_key: spec.step_key,
            partition_key: spec.partition_key,
            definition: Some(self.owned.run.definition.clone()),
            upstream: spec.upstream,
            input: spec.input,
            state: TaskState::pending(Value::Null),
            memos: std::collections::BTreeMap::new(),
            effect,
            effect_open: None,
            retry: spec.retry,
            attempt: 0,
            failures: Vec::new(),
            output_schema: spec.output_schema,
            timeout_ms: spec.timeout_ms,
            timed_out: false,
            abort_requested: false,
            abort_reason: None,
            aborting: false,
            restarts: 0,
            created_at: self.now,
            started_at: None,
            ended_at: None,
            revision: 1,
        });
        id
    }

    /// Write a document.
    pub fn write_document(&mut self, write: DocumentWrite) {
        self.documents.push(write);
    }

    /// Request abort of an owned child.
    pub fn abort_child(&mut self, id: TaskId) {
        self.abort_children.push(id);
    }

    /// Insert a memo unless one with `name` exists. The first writer wins.
    pub fn memo(&mut self, name: impl Into<String>, value: Value) {
        self.memos.push((name.into(), value));
    }

    /// Mark the start of an external effect named `name`.
    ///
    /// The mark clears when the task commits its next state, even in this same commit, so the
    /// closure that sets it must return `None`. A task of the `unsafe` class cut off while the
    /// mark is set fails as `interrupted` instead of rerunning.
    pub fn begin_effect(&mut self, name: impl Into<String>) {
        self.effect_open = Some(name.into());
    }
}

/// Notice that an abort reaching a running phase's task was requested.
///
/// A phase that waits on the outside world for long, such as a running process, selects on
/// [`Self::requested`] to stop at once instead of polling: it ends its work and returns
/// [`RuntimeError::Stopped`]. The task is handed back, the abort is applied by the next
/// scheduling pass, and the kind's abort handler runs. The notice covers requests for the
/// task itself, for any task owning it, and for its whole run, made through any engine.
#[derive(Debug, Clone)]
pub struct AbortSignal {
    receiver: tokio::sync::watch::Receiver<bool>,
}

impl AbortSignal {
    pub(crate) const fn new(receiver: tokio::sync::watch::Receiver<bool>) -> Self {
        Self { receiver }
    }

    /// Whether an abort was requested.
    #[must_use]
    pub fn is_requested(&self) -> bool {
        *self.receiver.borrow()
    }

    /// Wait until an abort is requested. Never returns when none is.
    pub async fn requested(&mut self) {
        if self
            .receiver
            .wait_for(|requested| *requested)
            .await
            .is_err()
        {
            std::future::pending::<()>().await;
        }
    }
}

/// The handle a phase uses.
pub struct TaskRuntime {
    pub(crate) core: Arc<Core>,
    pub(crate) owned: Arc<OwnedRun>,
    pub(crate) record: TaskRecord,
    pub(crate) abort_mode: bool,
    pub(crate) abort: AbortSignal,
}

impl std::fmt::Debug for TaskRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TaskRuntime")
            .field("task", &self.record.id)
            .field("abort_mode", &self.abort_mode)
            .finish_non_exhaustive()
    }
}

impl TaskRuntime {
    /// The task's latest committed record.
    #[must_use]
    pub const fn record(&self) -> &TaskRecord {
        &self.record
    }

    /// The task's identity.
    #[must_use]
    pub const fn task_id(&self) -> TaskId {
        self.record.id
    }

    /// The run's header as of lease acquisition.
    #[must_use]
    pub fn run(&self) -> &RunRecord {
        &self.owned.run
    }

    /// The run's identity.
    #[must_use]
    pub fn run_id(&self) -> &RunId {
        &self.owned.run.id
    }

    /// The task's input.
    #[must_use]
    pub const fn input(&self) -> &Value {
        &self.record.input
    }

    /// The task's current checkpoint; `null` for a new task.
    #[must_use]
    pub fn checkpoint(&self) -> &Value {
        self.record.state.checkpoint().unwrap_or(&Value::Null)
    }

    /// Whether this invocation runs the abort handler.
    #[must_use]
    pub const fn is_aborting(&self) -> bool {
        self.abort_mode
    }

    /// A notice that fires when an abort reaching this task is requested while the phase
    /// runs. See [`AbortSignal`].
    #[must_use]
    pub fn abort_signal(&self) -> AbortSignal {
        self.abort.clone()
    }

    /// The engine clock.
    #[must_use]
    pub fn now(&self) -> Timestamp {
        self.core.clock.now()
    }

    /// The expression evaluator.
    #[must_use]
    pub fn expressions(&self) -> &dyn ExpressionEvaluator {
        &*self.core.expressions
    }

    /// A committed memo.
    #[must_use]
    pub fn memo_value(&self, name: &str) -> Option<&Value> {
        self.record.memos.get(name)
    }

    /// Commit the writes and next state `change` describes.
    ///
    /// `change` receives the current committed record and may run again when another writer
    /// changed the task first. Returning `None` keeps the task's state.
    ///
    /// # Errors
    ///
    /// * [`PhaseError::Task`] when `change` fails.
    /// * [`RuntimeError::Stopped`] when the task is no longer running or an abort was requested.
    /// * [`RuntimeError::Conflict`] when a written document changed since it was read, or
    ///   concurrent changes kept the commit from being stored.
    /// * [`RuntimeError::Invalid`] for an invalid next state.
    /// * [`RuntimeError::LeaseLost`] and [`RuntimeError::Storage`].
    pub async fn commit<F>(&mut self, mut change: F) -> Result<(), PhaseError>
    where
        F: FnMut(&mut Tx<'_>, &TaskRecord) -> Result<Option<NextState>, TaskError> + Send,
    {
        for _ in 0..MAX_COMMIT_ATTEMPTS {
            self.ensure_running()?;
            let now = self.core.clock.now();
            let mut tx = Tx {
                owned: &self.owned,
                core: &self.core,
                task: self.record.id,
                now,
                children: Vec::new(),
                documents: Vec::new(),
                abort_children: Vec::new(),
                memos: Vec::new(),
                effect_open: None,
            };
            let next = change(&mut tx, &self.record).map_err(PhaseError::Task)?;
            let ops = assemble::Ops {
                children: tx.children,
                documents: tx.documents,
                abort_children: tx.abort_children,
                memos: tx.memos,
                effect_open: tx.effect_open,
            };
            let documents = ops.documents.clone();
            let (batch, record) =
                assemble::task_commit(&self.core, &self.owned, &self.record, ops, next, now)
                    .await?;
            match self.core.commit(batch).await? {
                CommitOutcome::Stored { .. } => {
                    self.record = record;
                    return Ok(());
                }
                CommitOutcome::Refused(Refusal::Conflict(what)) => {
                    for write in &documents {
                        let stored = self
                            .core
                            .storage
                            .document(&self.owned.run.id, &write.id)
                            .await?;
                        if stored.map(|document| document.revision) != write.base {
                            return Err(RuntimeError::Conflict(what).into());
                        }
                    }
                    self.reload().await?;
                }
                CommitOutcome::Refused(Refusal::StaleLease { .. } | Refusal::RunEnded) => {
                    self.core.forget(&self.owned.run.id).await;
                    return Err(RuntimeError::LeaseLost.into());
                }
                CommitOutcome::Refused(refusal) => {
                    return Err(RuntimeError::Invalid(refusal.to_string()).into());
                }
            }
        }
        Err(RuntimeError::Conflict("too many concurrent changes".into()).into())
    }

    const fn ensure_running(&self) -> Result<(), RuntimeError> {
        if !matches!(self.record.state, TaskState::Running { .. }) {
            return Err(RuntimeError::Stopped);
        }
        if self.record.abort_requested && !self.abort_mode {
            return Err(RuntimeError::Stopped);
        }
        Ok(())
    }

    /// Reread the task's committed record.
    ///
    /// # Errors
    ///
    /// * [`RuntimeError::Storage`], or [`RuntimeError::Stopped`] when the task vanished.
    pub async fn reload(&mut self) -> Result<(), RuntimeError> {
        self.record = self
            .core
            .storage
            .task(&self.owned.run.id, self.record.id)
            .await?
            .ok_or(RuntimeError::Stopped)?;
        Ok(())
    }

    /// Commit a new checkpoint.
    ///
    /// # Errors
    ///
    /// * As [`Self::commit`].
    pub async fn advance(&mut self, checkpoint: Value) -> Result<(), PhaseError> {
        self.commit(move |_, _| Ok(Some(NextState::Checkpoint(checkpoint.clone()))))
            .await
    }

    /// Commit an outcome.
    ///
    /// # Errors
    ///
    /// * As [`Self::commit`].
    pub async fn finish(&mut self, outcome: TaskOutcome) -> Result<(), PhaseError> {
        self.commit(move |_, _| Ok(Some(NextState::Finish(outcome.clone()))))
            .await
    }

    /// Commit a `completed` outcome.
    ///
    /// # Errors
    ///
    /// * As [`Self::commit`].
    pub async fn complete(&mut self, result: Value) -> Result<(), PhaseError> {
        self.finish(TaskOutcome::Completed { result }).await
    }

    /// Commit a durable sleep.
    ///
    /// # Errors
    ///
    /// * As [`Self::commit`].
    pub async fn sleep(
        &mut self,
        until: Option<Timestamp>,
        signals: Vec<SignalKey>,
        checkpoint: Value,
    ) -> Result<(), PhaseError> {
        self.commit(move |_, _| {
            Ok(Some(NextState::Sleep {
                until,
                signals: signals.clone(),
                checkpoint: checkpoint.clone(),
            }))
        })
        .await
    }

    /// Commit a first-writer-wins memo and return the winning value.
    ///
    /// # Errors
    ///
    /// * As [`Self::commit`].
    pub async fn memo(&mut self, name: &str, candidate: Value) -> Result<Value, PhaseError> {
        if let Some(existing) = self.record.memos.get(name) {
            return Ok(existing.clone());
        }
        let key = name.to_owned();
        self.commit(move |tx, _| {
            tx.memo(key.clone(), candidate.clone());
            Ok(None)
        })
        .await?;
        Ok(self.record.memos.get(name).cloned().unwrap_or(Value::Null))
    }

    /// Commit the start of an external effect (the intent half of the effect sandwich).
    ///
    /// # Errors
    ///
    /// * As [`Self::commit`].
    pub async fn begin_effect(&mut self, name: &str) -> Result<(), PhaseError> {
        let name = name.to_owned();
        self.commit(move |tx, _| {
            tx.begin_effect(name.clone());
            Ok(None)
        })
        .await
    }

    /// The tasks this task owns, by identity.
    ///
    /// # Errors
    ///
    /// * [`RuntimeError::Storage`].
    pub async fn children(&self) -> Result<Vec<TaskRecord>, RuntimeError> {
        Ok(self
            .core
            .storage
            .children(&self.owned.run.id, self.record.id)
            .await?)
    }

    /// Outcomes of terminal tasks, in order.
    ///
    /// # Errors
    ///
    /// * [`RuntimeError::Invalid`] when a task is missing or not terminal.
    /// * [`RuntimeError::Storage`].
    pub async fn outcomes(&self, ids: &[TaskId]) -> Result<Vec<TaskOutcome>, RuntimeError> {
        let mut outcomes = Vec::with_capacity(ids.len());
        for id in ids {
            let task = self
                .core
                .storage
                .task(&self.owned.run.id, *id)
                .await?
                .ok_or_else(|| {
                    RuntimeError::Invalid(format!(
                        "task {} not found",
                        crate::models::task_label(*id)
                    ))
                })?;
            let outcome = task.terminal_outcome().cloned().ok_or_else(|| {
                RuntimeError::Invalid(format!(
                    "task {} is not terminal",
                    crate::models::task_label(*id)
                ))
            })?;
            outcomes.push(outcome);
        }
        Ok(outcomes)
    }

    /// A signal key's committed state in this task.
    ///
    /// # Errors
    ///
    /// * [`RuntimeError::Storage`].
    pub async fn signal(&self, key: &SignalKey) -> Result<Option<SignalRecord>, RuntimeError> {
        Ok(self
            .core
            .storage
            .signal(&self.owned.run.id, self.record.id, key)
            .await?)
    }

    /// A committed document of this run.
    ///
    /// # Errors
    ///
    /// * [`RuntimeError::Storage`].
    pub async fn document(&self, id: &DocumentId) -> Result<Option<DocumentRecord>, RuntimeError> {
        Ok(self.core.storage.document(&self.owned.run.id, id).await?)
    }

    /// Every document of this run, retired ones included.
    ///
    /// # Errors
    ///
    /// * [`RuntimeError::Storage`].
    pub async fn documents(&self) -> Result<Vec<DocumentRecord>, RuntimeError> {
        Ok(self.core.storage.documents(&self.owned.run.id).await?)
    }

    /// The names of the task kinds this engine can run.
    #[must_use]
    pub fn registered_kinds(&self) -> std::collections::BTreeSet<String> {
        self.core.registry.names().map(str::to_owned).collect()
    }

    /// A pinned definition.
    ///
    /// # Errors
    ///
    /// * [`RuntimeError::Storage`].
    pub async fn definition(
        &self,
        definition: &DefinitionRef,
    ) -> Result<Option<Workflow>, RuntimeError> {
        Ok(self.core.storage.definition(definition).await?)
    }

    /// The newest pinned definition named `name`.
    ///
    /// # Errors
    ///
    /// * [`RuntimeError::Storage`].
    pub async fn latest_definition(
        &self,
        name: &str,
    ) -> Result<Option<DefinitionRef>, RuntimeError> {
        Ok(self.core.storage.latest_definition(name).await?)
    }

    /// Start a child run of `definition` on behalf of this task, idempotently: a rerun returns
    /// the run already started. A task starts at most one child run this way: later calls
    /// return it whatever they ask for. When the child run ends, its outcome is delivered to
    /// this task as the signal [`call_done_key`].
    ///
    /// # Errors
    ///
    /// * [`PhaseError::Task`] with a terminal `limit_exceeded` failure when an admission limit
    ///   would be exceeded, `definition_not_found`, `invalid_call_input` when the input or
    ///   parameters do not match the definition's schemas, or `admission_refused`.
    /// * [`RuntimeError::Storage`].
    pub async fn start_child_run(
        &self,
        definition: DefinitionRef,
        input: Value,
        params: Value,
    ) -> Result<RunId, PhaseError> {
        admission::admit_child(
            &self.core,
            &self.owned,
            self.record.id,
            definition,
            input,
            params,
        )
        .await
    }

    /// Request the abort of a run this task started.
    ///
    /// # Errors
    ///
    /// * [`RuntimeError::Storage`].
    pub async fn request_run_abort(&self, run: &RunId, reason: &str) -> Result<(), RuntimeError> {
        match admission::request_abort(&self.core, run, None, Some(reason.to_owned())).await {
            Ok(()) | Err(EngineError::Refused(_) | EngineError::RunNotFound(_)) => Ok(()),
            Err(EngineError::Storage(error)) => Err(error.into()),
            Err(other) => Err(RuntimeError::Invalid(other.to_string())),
        }
    }
}

/// The signal key under which a child run's outcome is delivered to its calling task.
#[must_use]
pub fn call_done_key(child: &RunId) -> SignalKey {
    SignalKey::new("bcode.call.done", child.as_str())
}

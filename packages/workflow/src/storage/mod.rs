//! The storage contract and its backends.
//!
//! Storage owns atomicity, the per-run commit line, lease fencing and record revisions. The
//! engine supplies semantically valid records and transitions; storage refuses a write whose
//! lease is stale, whose revisions do not follow the stored ones, or whose preconditions fail,
//! and stores nothing of it.
//!
//! The run log is the authority. Task, signal, document and output tables are projections,
//! written in the same transaction as the commit that changes them.
//!
//! Trigger bindings keep a durable cursor and a lease of their own. A cursor advance is fenced
//! by its revision and, for a binding's owner, by the binding's lease; an admission can carry
//! one, so a trigger's run and its cursor move together or not at all.

mod apply;
mod memory;
mod sqlite;
mod triggers;

use async_trait::async_trait;
use bcode_workflow_models::{
    Commit, CommitRecord, DefinitionRef, DocumentId, DocumentRecord, IdempotencyKey, Lease,
    LeaseState, OutputRecord, OwnerId, PartitionKey, RunId, RunRecord, RunStatus, SignalKey,
    SignalRecord, StepKey, TaskId, TaskRecord, Timestamp, TriggerCursor, Workflow,
};

pub use memory::MemoryStorage;
pub use sqlite::SqliteStorage;

use crate::error::{Refusal, StorageError};

/// Result of a storage call.
pub type StorageResult<T> = Result<T, StorageError>;

/// Who is writing a commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Authority {
    /// The run's lease holder. Refused unless it is the run's current, unreleased lease.
    Lease(Lease),
    /// A caller without execution authority. Only signal deliveries, abort requests and session
    /// detachment are accepted.
    External,
}

/// A condition checked inside the commit's transaction before anything is written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Precondition {
    /// The task exists and is not terminal.
    TaskLive(TaskId),
    /// The run is active. It adds no check of its own: a commit to an ended run is refused
    /// anyway, except a session detachment, which this does not stop.
    RunActive,
}

/// One atomic write to a run's commit line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitBatch {
    /// The run.
    pub run_id: RunId,
    /// Who writes.
    pub authority: Authority,
    /// Checked before anything is written.
    pub preconditions: Vec<Precondition>,
    /// The commit's records, appended as one commit and applied to projections.
    pub records: Vec<CommitRecord>,
    /// Signal deliveries to tasks of other runs, applied in the same transaction as external
    /// commits on those runs. A delivery to a missing or ended task or run, or to a signal key
    /// that already has a state, is dropped.
    pub deliveries: Vec<SignalRecord>,
    /// When the commit is written.
    pub at: Timestamp,
}

/// What a storage commit did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommitOutcome {
    /// Stored at `seq`.
    Stored {
        /// The commit's sequence number.
        seq: u64,
    },
    /// Refused; nothing was stored.
    Refused(Refusal),
}

/// A new run, written atomically with its first commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Admission {
    /// The run header, with the admitting owner's lease.
    pub run: RunRecord,
    /// The pinned definition, stored if absent.
    pub workflow: Option<Workflow>,
    /// The root task.
    pub root_task: TaskRecord,
    /// Refuse when the root run already has this many descendant runs.
    pub max_descendants: Option<u64>,
    /// A trigger cursor advanced in the same transaction. It is stored both when the run is
    /// admitted and when the idempotency key names an existing run; a refused advance refuses
    /// the admission.
    pub trigger: Option<TriggerAdvance>,
}

/// A fenced trigger cursor advance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TriggerAdvance {
    /// The new cursor. Its revision must be the stored revision plus one, or 1 when none is
    /// stored.
    pub cursor: TriggerCursor,
    /// The binding lease the writer holds. When present it must be the binding's current,
    /// unreleased lease. Writers that push events without owning the binding, such as signal
    /// emitters, pass `None` and rely on the revision alone.
    pub lease: Option<Lease>,
}

/// What a cursor advance did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AdvanceOutcome {
    /// The cursor was stored.
    Advanced,
    /// Refused; the cursor is unchanged.
    Refused(Refusal),
}

/// What an admission did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AdmitOutcome {
    /// The run was created.
    Admitted(RunRecord),
    /// A run with the same idempotency key exists.
    Existing(RunRecord),
    /// Refused; nothing was stored.
    Refused(Refusal),
}

/// What a lease operation did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LeaseOutcome {
    /// The operation succeeded: the caller holds the lease or, after a release, has given it
    /// up.
    Held(Lease),
    /// Refused; the lease is unchanged.
    Refused(Refusal),
}

/// The order runs are listed in.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum RunOrder {
    /// By run identity, ascending. Pages continue with [`RunQuery::after`].
    #[default]
    Identity,
    /// Newest admission first, ties broken by descending identity. Pages continue with
    /// [`RunQuery::before`].
    NewestFirst,
}

/// A position in the newest-first run order: the last run of the previous page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunCursor {
    /// The run's admission time.
    pub created_at: Timestamp,
    /// The run.
    pub run_id: RunId,
}

impl RunCursor {
    /// The cursor just past `run` in the newest-first order.
    #[must_use]
    pub fn after_run(run: &RunRecord) -> Self {
        Self {
            created_at: run.created_at,
            run_id: run.id.clone(),
        }
    }
}

/// Filter for listing runs.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RunQuery {
    /// Only runs with this status.
    pub status: Option<RunStatus>,
    /// Only runs in this call tree.
    pub root_run: Option<RunId>,
    /// The order of the results.
    pub order: RunOrder,
    /// With [`RunOrder::Identity`]: only runs after this identity, for keyset pagination.
    pub after: Option<RunId>,
    /// With [`RunOrder::NewestFirst`]: only runs older than this position, for keyset
    /// pagination.
    pub before: Option<RunCursor>,
    /// Maximum runs returned; unbounded when zero.
    pub limit: usize,
}

/// Filter for output records.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OutputQuery {
    /// The definition's name.
    pub definition: String,
    /// Only this step.
    pub step_key: Option<StepKey>,
    /// Only this partition.
    pub partition_key: Option<PartitionKey>,
}

/// A run's header and task projection read in one transaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunSnapshot {
    /// The header; `head_seq` is the commit the tasks reflect.
    pub run: RunRecord,
    /// Every task of the run, by identity.
    pub tasks: Vec<TaskRecord>,
}

/// Read access to workflow storage. Watchers hold only this.
#[async_trait]
pub trait StorageReader: Send + Sync + std::fmt::Debug {
    /// A run's header.
    ///
    /// # Errors
    ///
    /// * [`StorageError`] when the backend fails or stored data cannot be decoded.
    async fn run(&self, run: &RunId) -> StorageResult<Option<RunRecord>>;
    /// Runs matching `query`.
    ///
    /// # Errors
    ///
    /// * As [`Self::run`].
    async fn runs(&self, query: &RunQuery) -> StorageResult<Vec<RunRecord>>;
    /// The run admitted with an idempotency key.
    ///
    /// # Errors
    ///
    /// * As [`Self::run`].
    async fn submission(&self, key: &IdempotencyKey) -> StorageResult<Option<RunId>>;
    /// A pinned definition.
    ///
    /// # Errors
    ///
    /// * As [`Self::run`].
    async fn definition(&self, definition: &DefinitionRef) -> StorageResult<Option<Workflow>>;
    /// The newest pinned definition with `name`, by first pinning.
    ///
    /// # Errors
    ///
    /// * As [`Self::run`].
    async fn latest_definition(&self, name: &str) -> StorageResult<Option<DefinitionRef>>;
    /// Up to `limit` commits of a run with `seq > after`, in order. Pass a `limit` of at least
    /// 1: the `SQLite` backend reads zero as one.
    ///
    /// # Errors
    ///
    /// * As [`Self::run`].
    async fn commits(&self, run: &RunId, after: u64, limit: usize) -> StorageResult<Vec<Commit>>;
    /// A run's header and tasks, consistent with each other.
    ///
    /// # Errors
    ///
    /// * As [`Self::run`].
    async fn snapshot(&self, run: &RunId) -> StorageResult<Option<RunSnapshot>>;
    /// One task.
    ///
    /// # Errors
    ///
    /// * As [`Self::run`].
    async fn task(&self, run: &RunId, task: TaskId) -> StorageResult<Option<TaskRecord>>;
    /// Every task of a run, by identity.
    ///
    /// # Errors
    ///
    /// * As [`Self::run`].
    async fn tasks(&self, run: &RunId) -> StorageResult<Vec<TaskRecord>>;
    /// The tasks a task owns, by identity.
    ///
    /// # Errors
    ///
    /// * As [`Self::run`].
    async fn children(&self, run: &RunId, owner: TaskId) -> StorageResult<Vec<TaskRecord>>;
    /// Every signal key state of a task.
    ///
    /// # Errors
    ///
    /// * As [`Self::run`].
    async fn signals(&self, run: &RunId, task: TaskId) -> StorageResult<Vec<SignalRecord>>;
    /// One signal key's state.
    ///
    /// # Errors
    ///
    /// * As [`Self::run`].
    async fn signal(
        &self,
        run: &RunId,
        task: TaskId,
        key: &SignalKey,
    ) -> StorageResult<Option<SignalRecord>>;
    /// One document.
    ///
    /// # Errors
    ///
    /// * As [`Self::run`].
    async fn document(&self, run: &RunId, id: &DocumentId)
    -> StorageResult<Option<DocumentRecord>>;
    /// Every document of a run, by identity.
    ///
    /// # Errors
    ///
    /// * As [`Self::run`].
    async fn documents(&self, run: &RunId) -> StorageResult<Vec<DocumentRecord>>;
    /// The latest output records matching `query`.
    ///
    /// # Errors
    ///
    /// * As [`Self::run`].
    async fn outputs(&self, query: &OutputQuery) -> StorageResult<Vec<OutputRecord>>;
    /// Every output record a run's tasks wrote, by task identity. Unlike [`Self::outputs`],
    /// which keeps the latest record per step across runs, these stay with their run.
    ///
    /// # Errors
    ///
    /// * As [`Self::run`].
    async fn run_outputs(&self, run: &RunId) -> StorageResult<Vec<OutputRecord>>;
    /// A trigger binding's cursor.
    ///
    /// # Errors
    ///
    /// * As [`Self::run`].
    async fn trigger_cursor(&self, binding: &str) -> StorageResult<Option<TriggerCursor>>;
    /// A trigger binding's lease.
    ///
    /// # Errors
    ///
    /// * As [`Self::run`].
    async fn trigger_lease(&self, binding: &str) -> StorageResult<Option<LeaseState>>;
}

/// Read and write access to workflow storage.
#[async_trait]
pub trait Storage: StorageReader {
    /// Create a run, its definition pin, its root task and its first commit atomically, unless
    /// its idempotency key names an existing run.
    ///
    /// # Errors
    ///
    /// * [`StorageError`] when the backend fails or data cannot be encoded or decoded.
    ///   Refusals are returned in the outcome.
    async fn admit(&self, admission: Admission) -> StorageResult<AdmitOutcome>;

    /// Append one commit to a run's line and apply it to projections atomically.
    ///
    /// # Errors
    ///
    /// * As [`Self::admit`].
    async fn commit(&self, batch: CommitBatch) -> StorageResult<CommitOutcome>;

    /// Acquire a run's lease for `owner` by committing `epoch + 1`. Allowed when the run is
    /// active and unowned, released, expired at `now`, or held by `owner` itself (a restarted
    /// instance).
    ///
    /// # Errors
    ///
    /// * As [`Self::admit`].
    async fn acquire_lease(
        &self,
        run: &RunId,
        owner: &OwnerId,
        now: Timestamp,
        ttl_ms: u64,
    ) -> StorageResult<LeaseOutcome>;

    /// Prove the holder is alive. Refused unless `lease` is the current, unreleased lease.
    ///
    /// # Errors
    ///
    /// * As [`Self::admit`].
    async fn renew_lease(
        &self,
        run: &RunId,
        lease: &Lease,
        now: Timestamp,
    ) -> StorageResult<LeaseOutcome>;

    /// Relinquish a lease. Refused unless `lease` is the current, unreleased lease.
    ///
    /// # Errors
    ///
    /// * As [`Self::admit`].
    async fn release_lease(
        &self,
        run: &RunId,
        lease: &Lease,
        now: Timestamp,
    ) -> StorageResult<LeaseOutcome>;

    /// Advance a trigger binding's cursor without admitting a run, for events that are
    /// consumed without one and for triggers that move their position on their own.
    ///
    /// # Errors
    ///
    /// * As [`Self::admit`].
    async fn advance_trigger_cursor(
        &self,
        advance: TriggerAdvance,
    ) -> StorageResult<AdvanceOutcome>;

    /// Acquire a trigger binding's lease for `owner`, under the same rules as
    /// [`Self::acquire_lease`]. Each binding is run by at most one lease holder at a time.
    ///
    /// # Errors
    ///
    /// * As [`Self::admit`].
    async fn acquire_trigger_lease(
        &self,
        binding: &str,
        owner: &OwnerId,
        now: Timestamp,
        ttl_ms: u64,
    ) -> StorageResult<LeaseOutcome>;

    /// Renew a trigger binding's lease. Refused unless `lease` is current and unreleased.
    ///
    /// # Errors
    ///
    /// * As [`Self::admit`].
    async fn renew_trigger_lease(
        &self,
        binding: &str,
        lease: &Lease,
        now: Timestamp,
    ) -> StorageResult<LeaseOutcome>;

    /// Release a trigger binding's lease. Refused unless `lease` is current and unreleased.
    ///
    /// # Errors
    ///
    /// * As [`Self::admit`].
    async fn release_trigger_lease(
        &self,
        binding: &str,
        lease: &Lease,
        now: Timestamp,
    ) -> StorageResult<LeaseOutcome>;

    /// Pin `workflow` under `definition` unless a definition with that identity is pinned.
    /// Returns whether it was newly pinned. The caller computes `definition` from the
    /// workflow's content hash.
    ///
    /// # Errors
    ///
    /// * As [`Self::admit`].
    async fn pin_definition(
        &self,
        definition: &DefinitionRef,
        workflow: &Workflow,
        at: Timestamp,
    ) -> StorageResult<bool>;
}

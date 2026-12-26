//! Engine and storage errors.

use bcode_workflow_models::{Diagnostic, Lease, RunId, SignalState, TaskId};
use thiserror::Error;

/// A failure of the storage backend itself. It is never a refusal: refusals are ordinary
/// outcomes, returned as [`Refusal`].
#[derive(Debug, Error)]
pub enum StorageError {
    /// The database reported an error.
    #[error("database error: {0}")]
    Database(String),
    /// Stored data could not be decoded.
    #[error("corrupt stored data: {0}")]
    Corrupt(String),
    /// The store's schema version is not one this build supports.
    #[error("unsupported workflow store schema version {0}")]
    UnsupportedSchema(i64),
    /// A value could not be encoded for storage.
    #[error("unencodable value: {0}")]
    Encode(String),
    /// The backend is unavailable, for example after a simulated crash.
    #[error("storage unavailable: {0}")]
    Unavailable(String),
}

impl From<switchy_database::DatabaseError> for StorageError {
    fn from(value: switchy_database::DatabaseError) -> Self {
        Self::Database(value.to_string())
    }
}

impl From<serde_json::Error> for StorageError {
    fn from(value: serde_json::Error) -> Self {
        Self::Corrupt(value.to_string())
    }
}

/// Why storage declined a write. Nothing of a refused write is stored.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum Refusal {
    /// The run does not exist.
    #[error("run not found")]
    RunNotFound,
    /// The run has ended.
    #[error("run has ended")]
    RunEnded,
    /// The writer's lease is not the run's current lease.
    #[error("stale lease; current lease is {current:?}")]
    StaleLease {
        /// The run's current lease, if any.
        current: Option<Lease>,
    },
    /// The lease is held by another live owner.
    #[error("lease held by {holder:?}")]
    LeaseBusy {
        /// The current holder.
        holder: Lease,
    },
    /// A record's revision does not follow the stored one, or the write otherwise conflicts
    /// with what is stored.
    #[error("revision conflict on {0}")]
    Conflict(String),
    /// A task named by the write does not exist.
    #[error("task {} not found", crate::models::task_label(*.0))]
    TaskNotFound(TaskId),
    /// A task named by the write is no longer live, or no longer accepts new work.
    #[error("task {} is not live", crate::models::task_label(*.0))]
    TaskNotLive(TaskId),
    /// The signal key already has a state.
    #[error("signal key already {0:?}")]
    SignalExists(SignalState),
    /// The write is not allowed, such as a record its author may not write.
    #[error("not permitted: {0}")]
    NotPermitted(String),
    /// An admission limit would be exceeded.
    #[error("limit exceeded: {0}")]
    LimitExceeded(String),
}

/// An engine operation failed.
#[derive(Debug, Error)]
pub enum EngineError {
    /// The storage backend failed.
    #[error(transparent)]
    Storage(#[from] StorageError),
    /// Storage refused the write.
    #[error("refused: {0}")]
    Refused(#[from] Refusal),
    /// The run does not exist.
    #[error("run {0} not found")]
    RunNotFound(RunId),
    /// The task does not exist.
    #[error("task {} not found", crate::models::task_label(*.0))]
    TaskNotFound(TaskId),
    /// The definition is unknown to the store.
    #[error("definition {0} not found")]
    DefinitionNotFound(String),
    /// This engine does not hold the run's lease.
    #[error("run {0} is owned by another engine")]
    NotOwner(RunId),
    /// The request is invalid.
    #[error("invalid request: {0}")]
    Invalid(String),
    /// A plan edit was rejected.
    #[error("plan edit rejected: {0}")]
    PlanEdit(String),
    /// A definition, plan, input or signal value failed validation.
    #[error("validation failed: {}", crate::validate::summarize(.0))]
    Validation(Vec<Diagnostic>),
}

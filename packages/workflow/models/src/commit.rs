//! The per-run commit line and the records a commit carries.
//!
//! A run's commits form a strictly ordered sequence `(run_id, seq)`. Everything visible about a
//! run is committed first; projections are derived from these records in the same transaction.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{
    DefinitionRef, DocumentId, OwnerId, PartitionKey, RunId, RunStatus, SignalKey, Step, StepKey,
    TaskId, TaskRecord, Timestamp,
};

/// Who wrote a commit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum CommitAuthor {
    /// The run's lease holder at `epoch`.
    Owner {
        /// The holder.
        owner: OwnerId,
        /// The epoch it held.
        epoch: u64,
    },
    /// A caller without execution authority. Only inputs to the run are accepted this way:
    /// signal deliveries, abort requests and session detachment.
    External,
    /// The admission that created the run.
    Admission,
}

/// One entry of a run's commit line.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Commit {
    /// The run.
    pub run_id: RunId,
    /// Position in the run's line, starting at 1.
    pub seq: u64,
    /// When it was written.
    pub at: Timestamp,
    /// Who wrote it.
    pub author: CommitAuthor,
    /// What it wrote, applied atomically.
    pub records: Vec<CommitRecord>,
}

/// A typed record within a commit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum CommitRecord {
    /// A task record, replacing the stored one whole.
    Task(Box<TaskRecord>),
    /// A signal key's state, replacing the stored one whole.
    Signal(SignalRecord),
    /// A document, replacing the stored one whole.
    Document(DocumentRecord),
    /// A step's output.
    Output(OutputRecord),
    /// A plan edit applied to work that has not started.
    PlanEdited(PlanEdit),
    /// A request to abort a task, or the run's root task.
    AbortRequested {
        /// The task to abort; the root task when absent.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        task: Option<TaskId>,
        /// Why.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    /// The run's status changed.
    RunStatus {
        /// The new status.
        status: RunStatus,
    },
    /// An owner acquired the run's lease.
    LeaseAcquired {
        /// The new holder.
        owner: OwnerId,
        /// Its epoch.
        epoch: u64,
    },
    /// The holder released the run's lease.
    LeaseReleased {
        /// The holder.
        owner: OwnerId,
        /// Its epoch.
        epoch: u64,
    },
    /// The run's session association was removed.
    SessionDetached,
}

/// The state of one signal key in one task.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SignalState {
    /// A value arrived and no wake used it yet.
    Delivered,
    /// A wake used the value.
    Consumed,
    /// The sleep's deadline came before any value.
    Expired,
}

impl SignalState {
    /// Stable lowercase name, as serialized.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Delivered => "delivered",
            Self::Consumed => "consumed",
            Self::Expired => "expired",
        }
    }
}

/// A signal key's durable state in one task.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignalRecord {
    /// The run.
    pub run_id: RunId,
    /// The addressed task.
    pub task_id: TaskId,
    /// The signal key.
    pub key: SignalKey,
    /// The delivered value; absent for an expired key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<Value>,
    /// The key's state.
    pub state: SignalState,
    /// When the value arrived or the key expired.
    pub at: Timestamp,
    /// Write counter, as for task records.
    pub revision: u64,
}

/// The outcome of delivering a signal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SignalDelivery {
    /// Durably accepted. Not necessarily consumed yet.
    Delivered,
    /// The key already holds a value.
    Duplicate,
    /// The task is no longer live, or the key expired.
    Closed,
    /// No such run or task.
    NotFound,
    /// The key or value is invalid.
    Invalid,
}

/// Where a document lives.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum DocumentScope {
    /// The whole run.
    Run,
    /// One task; retired when the task becomes terminal.
    Task {
        /// The owning task.
        task: TaskId,
    },
}

/// Typed JSON state changed only inside commits.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DocumentRecord {
    /// The run.
    pub run_id: RunId,
    /// The document's address within the run.
    pub id: DocumentId,
    /// Its scope.
    pub scope: DocumentScope,
    /// The document kind, such as `bcode.plan`.
    pub kind: String,
    /// The kind's schema version.
    pub version: u32,
    /// The value.
    pub value: Value,
    /// Retired documents keep their last value but accept no more writes.
    #[serde(default)]
    pub retired: bool,
    /// Write counter, as for task records.
    pub revision: u64,
}

/// A reference to an output record, used as lineage.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct OutputRef {
    /// The definition's name.
    pub definition: String,
    /// The step.
    pub step_key: StepKey,
    /// The partition, when partitioned.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub partition_key: Option<PartitionKey>,
    /// The content hash of the referenced output.
    pub content_hash: String,
}

/// The durable record of a completed step's output, written atomically with its completion.
///
/// Inspection, lineage, caching and change cascades read this one record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutputRecord {
    /// The definition the step belongs to.
    pub definition: DefinitionRef,
    /// The step.
    pub step_key: StepKey,
    /// The partition, when partitioned.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub partition_key: Option<PartitionKey>,
    /// Lowercase hex content hash of the canonical output value.
    pub content_hash: String,
    /// The version of the code that produced it, such as `kind@version`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code_version: Option<String>,
    /// The outputs it was computed from.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub upstream: Vec<OutputRef>,
    /// The run that produced it.
    pub run_id: RunId,
    /// The task that produced it.
    pub task_id: TaskId,
    /// The output value.
    pub value: Value,
    /// When it was written.
    pub at: Timestamp,
}

impl OutputRecord {
    /// A lineage reference to this record.
    #[must_use]
    pub fn reference(&self) -> OutputRef {
        OutputRef {
            definition: self.definition.name.clone(),
            step_key: self.step_key.clone(),
            partition_key: self.partition_key.clone(),
            content_hash: self.content_hash.clone(),
        }
    }
}

/// One change to a plan's steps that have not started.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum PlanOp {
    /// Add a new step.
    AddStep {
        /// The step.
        step: Box<Step>,
    },
    /// Replace a step that has not started.
    ReplaceStep {
        /// The replacement, matched by key.
        step: Box<Step>,
    },
    /// Remove a step that has not started.
    RemoveStep {
        /// The step's key within the plan.
        key: String,
    },
    /// Rewire a step that has not started.
    SetNeeds {
        /// The step's key within the plan.
        key: String,
        /// Its new dependencies.
        needs: Vec<String>,
    },
}

/// A typed edit of the steps a block task has not started.
///
/// Edits may touch only work that has not started. Started work is changed by aborting or
/// superseding it, never by rewriting it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanEdit {
    /// The block task whose plan to edit; the root task when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<TaskId>,
    /// The changes, applied in order.
    pub ops: Vec<PlanOp>,
}

/// The `bcode.plan` document of a block task: its current steps and which have started.
///
/// Plan edits change `steps` only for keys absent from `started` and `skipped`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct PlanDocument {
    /// The block's steps, in plan order.
    #[serde(default)]
    pub steps: Vec<Step>,
    /// The block's output expression.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_from: Option<crate::Expr>,
    /// Started steps and the tasks executing them.
    #[serde(default)]
    pub started: std::collections::BTreeMap<String, TaskId>,
    /// Steps skipped because their guard was false or a dependency was skipped.
    #[serde(default)]
    pub skipped: std::collections::BTreeSet<String>,
}

impl PlanDocument {
    /// The document kind.
    pub const KIND: &'static str = "bcode.plan";

    /// Whether the step with `key` has started or been skipped.
    #[must_use]
    pub fn is_settled_or_started(&self, key: &str) -> bool {
        self.started.contains_key(key) || self.skipped.contains(key)
    }
}

/// A trigger binding's durable cursor. Its identity is the binding, not the deployment.
///
/// The cursor is where the binding's trigger resumes after a restart. It advances in the same
/// transaction that admits the run for an event, so an event is never lost and never admitted
/// twice.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TriggerCursor {
    /// The binding's identity, as [`BindingId`](crate::BindingId) renders it.
    pub binding: String,
    /// Trigger-owned cursor value.
    pub cursor: Value,
    /// When it last advanced.
    pub updated_at: Timestamp,
    /// Advances made so far. Each advance must carry the stored revision plus one.
    #[serde(default)]
    pub revision: u64,
    /// The event that last advanced it, if an event did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_event: Option<String>,
}

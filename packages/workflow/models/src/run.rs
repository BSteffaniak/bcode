//! Runs, leases, admission policy and submissions.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{
    DefinitionRef, IdempotencyKey, OwnerId, PartitionKey, RetryPolicy, RunId, TaskId, TaskOutcome,
    Timestamp, Workflow,
};

/// A run's lifecycle status.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunStatus {
    /// The run's root task is live.
    Active,
    /// The root task completed.
    Completed,
    /// The root task failed.
    Failed,
    /// The root task was aborted.
    Aborted,
    /// The root task was orphaned.
    Orphaned,
    /// The root task faulted.
    Faulted,
}

impl RunStatus {
    /// Stable lowercase name, as serialized.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Aborted => "aborted",
            Self::Orphaned => "orphaned",
            Self::Faulted => "faulted",
        }
    }

    /// Parse a serialized name.
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        Some(match value {
            "active" => Self::Active,
            "completed" => Self::Completed,
            "failed" => Self::Failed,
            "aborted" => Self::Aborted,
            "orphaned" => Self::Orphaned,
            "faulted" => Self::Faulted,
            _ => return None,
        })
    }

    /// The run status a root outcome produces.
    #[must_use]
    pub const fn from_outcome(outcome: &TaskOutcome) -> Self {
        match outcome {
            TaskOutcome::Completed { .. } => Self::Completed,
            TaskOutcome::Failed { .. } => Self::Failed,
            TaskOutcome::Aborted { .. } => Self::Aborted,
            TaskOutcome::Orphaned { .. } => Self::Orphaned,
            TaskOutcome::Faulted { .. } => Self::Faulted,
        }
    }

    /// Whether the run has ended.
    #[must_use]
    pub const fn is_terminal(self) -> bool {
        !matches!(self, Self::Active)
    }
}

/// The durable execution authority over a run, as stored on the run header.
///
/// An owner acquires a run by committing `epoch + 1`, allowed only when the run is unowned, the
/// holder released it, or its heartbeat expired.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeaseState {
    /// The current holder.
    pub owner: OwnerId,
    /// Monotonic authority counter. Commits carrying an older epoch are refused.
    pub epoch: u64,
    /// When the holder last proved it was alive.
    pub heartbeat_at: Timestamp,
    /// How long after `heartbeat_at` the lease expires, as declared by the holder.
    pub ttl_ms: u64,
    /// The holder relinquished authority.
    #[serde(default)]
    pub released: bool,
}

impl LeaseState {
    /// When the lease expires unless renewed.
    #[must_use]
    pub const fn expires_at(&self) -> Timestamp {
        self.heartbeat_at.plus_millis(self.ttl_ms)
    }

    /// Whether another owner may acquire the run at `now`.
    #[must_use]
    pub fn is_available(&self, now: Timestamp) -> bool {
        self.released || self.expires_at() <= now
    }

    /// The token a holder presents with its commits.
    #[must_use]
    pub fn token(&self) -> Lease {
        Lease {
            owner: self.owner.clone(),
            epoch: self.epoch,
        }
    }
}

/// The token a lease holder presents with each commit.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Lease {
    /// The holder.
    pub owner: OwnerId,
    /// The epoch the holder acquired.
    pub epoch: u64,
}

/// Limits pinned at admission. Every limit is optional; there are no built-in ceilings.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct AdmissionLimits {
    /// Maximum `call` nesting depth below the root run (the root run has depth 0).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_depth: Option<u32>,
    /// Maximum number of descendant runs below the root run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_descendants: Option<u64>,
    /// Maximum tasks of one run running at the same time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_concurrency: Option<u32>,
    /// Maximum wall time from admission, in milliseconds. A run past it is aborted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_wall_time_ms: Option<u64>,
}

impl AdmissionLimits {
    /// Fill every limit unset here from `fallback`.
    #[must_use]
    pub fn or(self, fallback: &Self) -> Self {
        Self {
            max_depth: self.max_depth.or(fallback.max_depth),
            max_descendants: self.max_descendants.or(fallback.max_descendants),
            max_concurrency: self.max_concurrency.or(fallback.max_concurrency),
            max_wall_time_ms: self.max_wall_time_ms.or(fallback.max_wall_time_ms),
        }
    }
}

/// Policy pinned at admission and inherited by child runs.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct AdmissionPolicy {
    /// Configurable limits.
    #[serde(default)]
    pub limits: AdmissionLimits,
    /// The named pool whose concurrency the run's tasks count against.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pool: Option<String>,
    /// Higher runs are scheduled first.
    #[serde(default)]
    pub priority: i32,
    /// The permission profile pinned for the run and its children.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permissions: Option<String>,
    /// Retry policy for steps that set none. A called run uses its own definition's default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry: Option<RetryPolicy>,
}

/// The task in another run that started this run through a `call` step.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunParent {
    /// The calling run.
    pub run_id: RunId,
    /// The calling task.
    pub task_id: TaskId,
}

/// A run's durable header.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunRecord {
    /// The run's identity.
    pub id: RunId,
    /// The pinned definition.
    pub definition: DefinitionRef,
    /// Lifecycle status.
    pub status: RunStatus,
    /// The run's root task.
    pub root_task: TaskId,
    /// The calling task, for a run started by a `call` step.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<RunParent>,
    /// The root of the run's call tree; itself for a top-level run.
    pub root_run: RunId,
    /// Call depth below the root run.
    pub depth: u32,
    /// Policy pinned at admission.
    pub policy: AdmissionPolicy,
    /// The submission's idempotency key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idempotency_key: Option<IdempotencyKey>,
    /// The session the run is associated with, if any. Detaching needs no lease.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    /// The directory the run's steps work in, when the submitter named one. Child runs
    /// inherit it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub working_directory: Option<PathBuf>,
    /// Exact tool names the person who started the run pre-approved for its agent steps'
    /// turns. Only the submission sets it (never the definition, a `call` step or a trigger),
    /// and nothing widens it afterwards; child runs do not inherit it.
    ///
    /// Compatibility: additive. Runs recorded before it existed have none; a build that does
    /// not know it ignores it, so its agents ask as before.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pre_approved_tools: Vec<String>,
    /// Who the run acts for, as the submitter's plugin recorded it: an opaque, secret-free
    /// value that plugin interprets, such as the launching client's model selection. Child
    /// runs inherit it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launch_context: Option<Value>,
    /// The current execution authority.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lease: Option<LeaseState>,
    /// The sequence number of the run's newest commit.
    pub head_seq: u64,
    /// When the run was admitted.
    pub created_at: Timestamp,
    /// When the run ended.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_at: Option<Timestamp>,
}

/// What a submission runs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SubmissionTarget {
    /// A full definition, pinned by content hash at admission.
    Definition {
        /// The definition.
        workflow: Box<Workflow>,
    },
    /// A definition already known to the store.
    Reference {
        /// Its exact identity.
        definition: DefinitionRef,
    },
}

/// A request to start a run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Submission {
    /// What to run.
    pub target: SubmissionTarget,
    /// The run's input.
    #[serde(default)]
    pub input: Value,
    /// Definition parameters.
    #[serde(default)]
    pub params: Value,
    /// Resubmitting with the same key returns the existing run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idempotency_key: Option<IdempotencyKey>,
    /// Policy overrides; unset fields fall back to the definition and engine defaults.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policy: Option<AdmissionPolicy>,
    /// The partition the run executes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub partition_key: Option<PartitionKey>,
    /// The session to associate the run with.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    /// The directory the run's steps work in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub working_directory: Option<PathBuf>,
    /// Exact tool names the submitter pre-approved for the run's agent turns; see
    /// [`RunRecord::pre_approved_tools`]. Set only from an explicit choice by a person.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pre_approved_tools: Vec<String>,
    /// Who the run acts for; see [`RunRecord::launch_context`]. Must be secret-free.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launch_context: Option<Value>,
}

impl Submission {
    /// Submit `workflow` with `input`.
    #[must_use]
    pub fn new(workflow: Workflow, input: Value) -> Self {
        Self {
            target: SubmissionTarget::Definition {
                workflow: Box::new(workflow),
            },
            input,
            params: Value::Null,
            idempotency_key: None,
            policy: None,
            partition_key: None,
            session: None,
            working_directory: None,
            pre_approved_tools: Vec::new(),
            launch_context: None,
        }
    }

    /// Pre-approve `tools` (exact names) for the run's agent turns.
    #[must_use]
    pub fn with_pre_approved_tools(mut self, tools: Vec<String>) -> Self {
        self.pre_approved_tools = tools;
        self
    }

    /// Set the idempotency key.
    #[must_use]
    pub fn with_idempotency_key(mut self, key: impl Into<IdempotencyKey>) -> Self {
        self.idempotency_key = Some(key.into());
        self
    }

    /// Set the policy overrides.
    #[must_use]
    pub fn with_policy(mut self, policy: AdmissionPolicy) -> Self {
        self.policy = Some(policy);
        self
    }

    /// Associate the run with `session`.
    #[must_use]
    pub fn with_session(mut self, session: impl Into<String>) -> Self {
        self.session = Some(session.into());
        self
    }

    /// Set the directory the run's steps work in.
    #[must_use]
    pub fn with_working_directory(mut self, directory: impl Into<PathBuf>) -> Self {
        self.working_directory = Some(directory.into());
        self
    }

    /// Set the definition parameters.
    #[must_use]
    pub fn with_params(mut self, params: Value) -> Self {
        self.params = params;
        self
    }
}

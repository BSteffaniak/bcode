//! Durable task records and their state machine.
//!
//! A task is a durable state machine in a run's ownership tree. Its status moves from
//! `pending` through `running` and optional `waiting` or `sleeping` parks to a `completing` hold
//! and finally `terminal`. Terminal outcomes are never reopened.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{
    DefinitionRef, OutputRef, PartitionKey, RunId, Schema, SignalKey, StepKey, TaskId, Timestamp,
};

/// How a waiting task resumes once the tasks it waits on settle.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum JoinPolicy {
    /// Resume once every task is terminal.
    #[default]
    AllSettled,
    /// Resume once every task is terminal; the first non-completed outcome aborts the others.
    FailFast,
    /// Resume once at least one task is terminal.
    Any,
}

/// Why parked work runs again. Written by the scheduler when it ends a wait or sleep.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "reason", rename_all = "snake_case")]
pub enum WakeReason {
    /// The sleep's `until` was reached and it listed no signals.
    Time,
    /// The sleep's `until` was reached before any listed signal arrived.
    Expired,
    /// A value under a listed signal key woke the sleep. The key is now consumed.
    Signal {
        /// The key whose value woke the task.
        key: SignalKey,
    },
    /// Tasks the wait named became terminal.
    Tasks {
        /// The terminal tasks of the wait at the moment it ended.
        ended: Vec<TaskId>,
    },
    /// The task's plan was edited while it waited.
    PlanEdited,
}

/// The class of a failure, which decides whether a retry policy applies.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailureClass {
    /// May succeed when tried again. Retry policies apply only to this class.
    Transient,
    /// Will not succeed when tried again: denial, schema failure, cancellation, invalid input.
    Terminal,
    /// The effect may or may not have happened. Never replayed automatically.
    Ambiguous,
}

/// A task failure.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskError {
    /// The failure's class.
    pub class: FailureClass,
    /// Stable machine-readable code, such as `interrupted` or `timeout`.
    pub code: String,
    /// Human-readable description.
    pub message: String,
    /// Optional structured detail.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<Value>,
}

impl TaskError {
    /// Build an error without detail.
    #[must_use]
    pub fn new(class: FailureClass, code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            class,
            code: code.into(),
            message: message.into(),
            detail: None,
        }
    }

    /// A transient failure.
    #[must_use]
    pub fn transient(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self::new(FailureClass::Transient, code, message)
    }

    /// A terminal failure.
    #[must_use]
    pub fn terminal(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self::new(FailureClass::Terminal, code, message)
    }

    /// An ambiguous failure.
    #[must_use]
    pub fn ambiguous(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self::new(FailureClass::Ambiguous, code, message)
    }

    /// Attach structured detail.
    #[must_use]
    pub fn with_detail(mut self, detail: Value) -> Self {
        self.detail = Some(detail);
        self
    }
}

/// The final outcome of a task.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum TaskOutcome {
    /// The task finished and produced a result.
    Completed {
        /// The task's result.
        result: Value,
    },
    /// The task's own code decided it failed.
    Failed {
        /// Why it failed.
        error: TaskError,
    },
    /// The task's abort handler ran and decided the outcome.
    Aborted {
        /// Why it was aborted.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    /// The task was aborted while no code could take it, so no abort handler ran and external
    /// effects it started may remain uncleaned.
    Orphaned {
        /// The blocked reason, such as `missing_task` or `task_too_old`.
        reason: String,
    },
    /// The engine ended the task because its code misbehaved.
    Faulted {
        /// The fault.
        error: TaskError,
    },
}

impl TaskOutcome {
    /// Whether this is a `completed` outcome.
    #[must_use]
    pub const fn is_completed(&self) -> bool {
        matches!(self, Self::Completed { .. })
    }

    /// The outcome's status name.
    #[must_use]
    pub const fn status_name(&self) -> &'static str {
        match self {
            Self::Completed { .. } => "completed",
            Self::Failed { .. } => "failed",
            Self::Aborted { .. } => "aborted",
            Self::Orphaned { .. } => "orphaned",
            Self::Faulted { .. } => "faulted",
        }
    }

    /// The result of a completed outcome.
    #[must_use]
    pub const fn result(&self) -> Option<&Value> {
        match self {
            Self::Completed { result } => Some(result),
            _ => None,
        }
    }
}

/// A task's durable state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum TaskState {
    /// Ready to be reserved at `checkpoint`.
    Pending {
        /// The phase checkpoint to resume at.
        checkpoint: Value,
        /// Why it woke from its last park, kept while it runs at that checkpoint.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        wake: Option<WakeReason>,
    },
    /// Reserved by an invocation.
    Running {
        /// The current phase checkpoint.
        checkpoint: Value,
        /// Why it woke from its last park.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        wake: Option<WakeReason>,
    },
    /// Parked until tasks it waits on settle, as `policy` says.
    Waiting {
        /// The checkpoint to resume at.
        checkpoint: Value,
        /// The tasks waited on.
        on: Vec<TaskId>,
        /// When the wait ends.
        policy: JoinPolicy,
    },
    /// Parked until `until`, or until a listed signal key holds an unused value.
    Sleeping {
        /// The checkpoint to resume at.
        checkpoint: Value,
        /// Wake time; absent when only signals wake it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        until: Option<Timestamp>,
        /// Signal keys that wake it.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        signals: Vec<SignalKey>,
    },
    /// Outcome decided; held until the task's owned work is no longer live.
    Completing {
        /// The held outcome.
        outcome: TaskOutcome,
    },
    /// Final. Never reopened.
    Terminal {
        /// The task's outcome.
        outcome: TaskOutcome,
    },
}

impl TaskState {
    /// A fresh pending state at `checkpoint`.
    #[must_use]
    pub const fn pending(checkpoint: Value) -> Self {
        Self::Pending {
            checkpoint,
            wake: None,
        }
    }

    /// The status of this state.
    #[must_use]
    pub const fn status(&self) -> TaskStatus {
        match self {
            Self::Pending { .. } => TaskStatus::Pending,
            Self::Running { .. } => TaskStatus::Running,
            Self::Waiting { .. } => TaskStatus::Waiting,
            Self::Sleeping { .. } => TaskStatus::Sleeping,
            Self::Completing { .. } => TaskStatus::Completing,
            Self::Terminal { .. } => TaskStatus::Terminal,
        }
    }

    /// The checkpoint of a non-final state.
    #[must_use]
    pub const fn checkpoint(&self) -> Option<&Value> {
        match self {
            Self::Pending { checkpoint, .. }
            | Self::Running { checkpoint, .. }
            | Self::Waiting { checkpoint, .. }
            | Self::Sleeping { checkpoint, .. } => Some(checkpoint),
            Self::Completing { .. } | Self::Terminal { .. } => None,
        }
    }

    /// The outcome of a `completing` or `terminal` state.
    #[must_use]
    pub const fn outcome(&self) -> Option<&TaskOutcome> {
        match self {
            Self::Completing { outcome } | Self::Terminal { outcome } => Some(outcome),
            _ => None,
        }
    }

    /// The wake reason of a `pending` or `running` state.
    #[must_use]
    pub const fn wake(&self) -> Option<&WakeReason> {
        match self {
            Self::Pending { wake, .. } | Self::Running { wake, .. } => wake.as_ref(),
            _ => None,
        }
    }
}

/// The status of a [`TaskState`] without its data.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskStatus {
    /// Ready to be reserved.
    Pending,
    /// Reserved by an invocation.
    Running,
    /// Parked on other tasks.
    Waiting,
    /// Parked on time or signals.
    Sleeping,
    /// Outcome held while owned work drains.
    Completing,
    /// Final.
    Terminal,
}

impl TaskStatus {
    /// Stable lowercase name, as serialized.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Running => "running",
            Self::Waiting => "waiting",
            Self::Sleeping => "sleeping",
            Self::Completing => "completing",
            Self::Terminal => "terminal",
        }
    }

    /// Whether the task is still live: not `terminal`. A `completing` task is live until its
    /// final commit.
    #[must_use]
    pub const fn is_live(self) -> bool {
        !matches!(self, Self::Terminal)
    }
}

/// What a task's effects do to the outside world, which decides recovery after a crash cut a
/// phase off mid-effect.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum EffectClass {
    /// No external effects. The phase reruns.
    #[default]
    Pure,
    /// Effects are safe to repeat. The phase reruns.
    Idempotent,
    /// The phase commits an external handle as a memo before its effect, and recovery polls or
    /// reattaches through it. The phase reruns and reads its memo.
    Reconcilable,
    /// Effects must not repeat. A task cut off inside an effect fails as `interrupted` with an
    /// ambiguous failure and is never replayed automatically.
    Unsafe,
}

/// Retry policy for transient failures.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RetryPolicy {
    /// Total attempts including the first. `1` means no retries.
    pub max_attempts: u32,
    /// Backoff before the first retry, in milliseconds.
    #[serde(default)]
    pub initial_backoff_ms: u64,
    /// Upper bound on any backoff, in milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_backoff_ms: Option<u64>,
    /// Backoff growth factor per retry, in percent. `200` doubles each time.
    #[serde(default = "default_multiplier_percent")]
    pub multiplier_percent: u32,
}

const fn default_multiplier_percent() -> u32 {
    200
}

impl RetryPolicy {
    /// The backoff before retry `attempt` (1-based).
    #[must_use]
    pub fn backoff_ms(&self, attempt: u32) -> u64 {
        let mut backoff = self.initial_backoff_ms;
        for _ in 1..attempt {
            backoff = backoff.saturating_mul(u64::from(self.multiplier_percent)) / 100;
            if let Some(max) = self.max_backoff_ms
                && backoff >= max
            {
                return max;
            }
        }
        self.max_backoff_ms.map_or(backoff, |max| backoff.min(max))
    }
}

/// A task's durable record. Writes replace it whole.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskRecord {
    /// The run the task belongs to.
    pub run_id: RunId,
    /// The task's identity within its run.
    pub id: TaskId,
    /// The task kind's name.
    pub kind: String,
    /// The task kind's version the record was written for.
    pub version: u32,
    /// The owning task; absent for the run's root task. Immutable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<TaskId>,
    /// The definition step this task executes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step_key: Option<StepKey>,
    /// The data partition this task executes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub partition_key: Option<PartitionKey>,
    /// The definition whose step this task executes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub definition: Option<DefinitionRef>,
    /// Output records this task consumed, recorded as lineage on its own output.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub upstream: Vec<OutputRef>,
    /// The task's input.
    pub input: Value,
    /// The task's state.
    pub state: TaskState,
    /// First-writer-wins values kept through checkpoints and dropped at `completing` or
    /// `terminal`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub memos: BTreeMap<String, Value>,
    /// The task's effect class, fixed at creation.
    #[serde(default)]
    pub effect: EffectClass,
    /// Set while a phase is inside an external effect, between its intent and outcome commits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effect_open: Option<String>,
    /// Retry policy for transient failures.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry: Option<RetryPolicy>,
    /// Retries used so far.
    #[serde(default)]
    pub attempt: u32,
    /// Schema a `completed` result must match; a result that does not is a terminal
    /// `output_schema_violation` failure.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_schema: Option<Schema>,
    /// Maximum time from first start to outcome, in milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
    /// The timeout passed. The task was marked for abort, and an outcome other than
    /// `completed` becomes a `timeout` failure.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub timed_out: bool,
    /// An abort was requested. Abort marks are never cleared.
    #[serde(default)]
    pub abort_requested: bool,
    /// Why the abort was requested.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub abort_reason: Option<String>,
    /// The abort handler has started. Parks made from here on end only on their own wake
    /// conditions.
    #[serde(default)]
    pub aborting: bool,
    /// Times in a row a crash cut the task off without a state change since.
    #[serde(default)]
    pub restarts: u32,
    /// When the task was created.
    pub created_at: Timestamp,
    /// When the task first started running.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<Timestamp>,
    /// When the task became terminal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_at: Option<Timestamp>,
    /// Write counter; the first stored version is `1`. Storage refuses a write whose revision
    /// does not follow the stored one.
    pub revision: u64,
}

impl TaskRecord {
    /// The record's status.
    #[must_use]
    pub const fn status(&self) -> TaskStatus {
        self.state.status()
    }

    /// Whether the record is live (not terminal).
    #[must_use]
    pub const fn is_live(&self) -> bool {
        self.status().is_live()
    }

    /// When the task's timeout passes: its first start plus its timeout.
    #[must_use]
    pub fn deadline(&self) -> Option<Timestamp> {
        Some(self.started_at?.plus_millis(self.timeout_ms?))
    }

    /// The outcome of a terminal record.
    #[must_use]
    pub const fn terminal_outcome(&self) -> Option<&TaskOutcome> {
        match &self.state {
            TaskState::Terminal { outcome } => Some(outcome),
            _ => None,
        }
    }
}

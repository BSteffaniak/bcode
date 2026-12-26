//! Durable task records and their state machine.
//!
//! A task is a durable state machine in a run's ownership tree. Its status moves from
//! `pending` through `running` and optional `waiting` or `sleeping` parks to a `completing` hold
//! and finally `terminal`. Terminal outcomes are never reopened.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{
    FailureClass, RetryPolicy, TaskError, TaskOutcome, TaskRecord, TaskState, Timestamp, WakeReason,
};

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

    /// The checkpoint of a `pending`, `running`, `waiting` or `sleeping` state.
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

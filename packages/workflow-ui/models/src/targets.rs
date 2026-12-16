//! The exact targets of control actions.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::workflow::{RunId, SignalKey, StepKey, TaskId};

/// Start a run of a catalog definition.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StartRun {
    /// The catalog entry's name.
    pub definition: String,
    /// The run input.
    #[serde(default)]
    pub input: Value,
    /// Exact tools the person launching the run pre-approved for its agent steps' turns.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pre_approved_tools: Vec<String>,
}

/// A task named by its id or by the step it executes.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(tag = "by", content = "value", rename_all = "snake_case")]
pub enum TaskTarget {
    /// The task with this id.
    Task(TaskId),
    /// The live task executing this step.
    Step(StepKey),
}

/// What to abort.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AbortTarget {
    /// A whole run.
    Run {
        /// The run.
        run: RunId,
    },
    /// One task and what it owns.
    Task {
        /// The run.
        run: RunId,
        /// The task.
        task: TaskId,
    },
}

/// Where a signal goes.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct SignalTarget {
    /// The run.
    pub run: RunId,
    /// The receiving task.
    pub task: TaskTarget,
    /// The signal.
    pub key: SignalKey,
}

/// What to retry. The host decides how (a new run with the same input, for example).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum RetryTarget {
    /// A whole run.
    Run {
        /// The run.
        run: RunId,
    },
    /// One failed task.
    Task {
        /// The run.
        run: RunId,
        /// The task.
        task: TaskId,
    },
}

impl RetryTarget {
    /// The run the target is in.
    #[must_use]
    pub const fn run(&self) -> &RunId {
        match self {
            Self::Run { run } | Self::Task { run, .. } => run,
        }
    }
}

impl AbortTarget {
    /// The run the target is in.
    #[must_use]
    pub const fn run(&self) -> &RunId {
        match self {
            Self::Run { run } | Self::Task { run, .. } => run,
        }
    }
}

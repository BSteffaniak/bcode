//! Runs as the UI lists and inspects them.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::attention::PersonWait;
use crate::workflow::{
    DefinitionRef, OutputRecord, RunGraph, RunId, RunStatus, Schema, SignalKey, StepKey, TaskError,
    TaskId, TaskRecord, TaskTree, Timestamp, Workflow,
};

/// One run in the run list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunSummary {
    /// The run.
    pub run_id: RunId,
    /// The definition it runs.
    pub definition: DefinitionRef,
    /// Its status.
    pub status: RunStatus,
    /// When it was admitted.
    pub created_at: Timestamp,
    /// When it ended.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_at: Option<Timestamp>,
    /// Gates waiting for a signal.
    #[serde(default)]
    pub open_gates: u32,
    /// Tasks that failed or faulted.
    #[serde(default)]
    pub failed_tasks: u32,
    /// Agent steps blocked on a person: their session waits for a permission decision or an
    /// answer ([`TaskDetail::waiting_on`]). Absent from older services, which read as 0.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub blocked_on_person: u32,
    /// The session that started it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    /// The run that called it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<RunId>,
    /// The directory its steps work in, when the submitter named one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub working_directory: Option<std::path::PathBuf>,
    /// Exact tools the person who launched it pre-approved for its agent steps' turns. Absent
    /// from older services and runs without any.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pre_approved_tools: Vec<String>,
}

/// The run list at one moment, newest first.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct RunList {
    /// Runs in display order.
    pub runs: Vec<RunSummary>,
}

/// A failed attempt of a task.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttemptFailure {
    /// The attempt that failed (0 for the first).
    pub attempt: u32,
    /// Why.
    pub error: TaskError,
    /// When.
    pub at: Timestamp,
}

/// One task with what the inspector shows beyond its record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskDetail {
    /// The durable record.
    pub record: TaskRecord,
    /// Earlier attempts that failed, oldest first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub failures: Vec<AttemptFailure>,
    /// The child session an agent step runs in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub child_session: Option<String>,
    /// What the agent step's session waited on a person for when the step last looked, while
    /// the task is live. An observation for display; it never affects the task's status.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waiting_on: Option<PersonWait>,
}

impl TaskDetail {
    /// A task with nothing beyond its record.
    #[must_use]
    pub const fn new(record: TaskRecord) -> Self {
        Self {
            record,
            failures: Vec::new(),
            child_session: None,
            waiting_on: None,
        }
    }
}

#[allow(clippy::trivially_copy_pass_by_ref)] // serde's `skip_serializing_if` passes a reference
const fn is_zero(value: &u32) -> bool {
    *value == 0
}

/// What a gate asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GateKind {
    /// A yes or no answer ([`approval_value`]).
    Approval,
    /// A value matching the gate's schema.
    Input,
}

/// A task waiting for a signal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Gate {
    /// The waiting task.
    pub task: TaskId,
    /// Its step.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step_key: Option<StepKey>,
    /// The signal it waits for.
    pub key: SignalKey,
    /// What it asks for.
    pub kind: GateKind,
    /// Schema of the value, for [`GateKind::Input`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema: Option<Schema>,
    /// What to show the person answering.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
}

/// The value an approval gate receives: `{"approved": true}` or `{"approved": false}`.
#[must_use]
pub fn approval_value(approved: bool) -> Value {
    json!({ "approved": approved })
}

/// One run as the run view shows it, at one commit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunSnapshot {
    /// The run's list entry.
    pub summary: RunSummary,
    /// The run graph, keyed by step.
    pub graph: RunGraph,
    /// The ownership tree.
    pub tree: TaskTree,
    /// Every task, in creation order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tasks: Vec<TaskDetail>,
    /// Gates waiting for a signal.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub gates: Vec<Gate>,
    /// Output records the run produced, for lineage.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub outputs: Vec<OutputRecord>,
    /// The pinned definition.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub definition: Option<Workflow>,
    /// The run input.
    #[serde(default)]
    pub input: Value,
    /// The run output, once it completed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<Value>,
    /// Why it failed, once it failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<TaskError>,
}

impl RunSnapshot {
    /// The task `id`.
    #[must_use]
    pub fn task(&self, id: TaskId) -> Option<&TaskDetail> {
        self.tasks.iter().find(|task| task.record.id == id)
    }

    /// The latest task executing `step_key`.
    #[must_use]
    pub fn task_of_step(&self, step_key: &StepKey) -> Option<&TaskDetail> {
        self.tasks
            .iter()
            .rev()
            .find(|task| task.record.step_key.as_ref() == Some(step_key))
    }

    /// Live tasks blocked on a person, in creation order.
    pub fn blocked_tasks(&self) -> impl Iterator<Item = (&TaskDetail, PersonWait)> {
        self.tasks.iter().filter_map(|task| {
            task.waiting_on
                .filter(|_| task.record.is_live())
                .map(|wait| (task, wait))
        })
    }

    /// What the task executing `step_key` waits on a person for, if anything.
    #[must_use]
    pub fn step_waiting_on(&self, step_key: &StepKey) -> Option<PersonWait> {
        self.task_of_step(step_key)
            .filter(|task| task.record.is_live())
            .and_then(|task| task.waiting_on)
    }

    /// The gates of the task executing `step_key`.
    pub fn gates_of_step<'a>(&'a self, step_key: &'a StepKey) -> impl Iterator<Item = &'a Gate> {
        let task = self.task_of_step(step_key).map(|task| task.record.id);
        self.gates
            .iter()
            .filter(move |gate| gate.step_key.as_ref() == Some(step_key) || Some(gate.task) == task)
    }
}

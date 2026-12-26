//! Runs as the UI lists and inspects them.

use serde_json::{Value, json};

use crate::workflow::{AttemptFailure, StepKey, TaskId, TaskOutcome, TaskRecord};
use crate::{Gate, PersonWait, RunSnapshot, TaskDetail};

impl TaskDetail {
    /// A task with what its record tells: its failures, including the one that ended it.
    #[must_use]
    pub fn new(record: TaskRecord) -> Self {
        let mut failures = record.failures.clone();
        if let Some(TaskOutcome::Failed { error } | TaskOutcome::Faulted { error }) =
            record.terminal_outcome()
        {
            failures.push(AttemptFailure {
                attempt: record.attempt,
                error: error.clone(),
                at: record.ended_at.unwrap_or(record.created_at),
            });
        }
        Self {
            record,
            failures,
            child_session: None,
            waiting_on: None,
        }
    }
}

#[allow(clippy::trivially_copy_pass_by_ref)] // serde's `skip_serializing_if` passes a reference
/// The value an approval gate receives: `{"approved": true}` or `{"approved": false}`.
#[must_use]
pub fn approval_value(approved: bool) -> Value {
    json!({ "approved": approved })
}

impl RunSnapshot {
    /// The run's pinned definition, when the snapshot carries it and it decodes: the canonical
    /// model it carries as JSON.
    #[must_use]
    pub fn workflow(&self) -> Option<crate::workflow::Workflow> {
        serde_json::from_value(self.definition.clone()?).ok()
    }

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

    /// What the latest task executing `step_key` waits on a person for, if anything.
    #[must_use]
    pub fn step_waiting_on(&self, step_key: &StepKey) -> Option<PersonWait> {
        self.task_of_step(step_key)
            .filter(|task| task.record.is_live())
            .and_then(|task| task.waiting_on)
    }

    /// The gates that name `step_key`, and those of the latest task executing it.
    pub fn gates_of_step<'a>(&'a self, step_key: &'a StepKey) -> impl Iterator<Item = &'a Gate> {
        let task = self.task_of_step(step_key).map(|task| task.record.id);
        self.gates
            .iter()
            .filter(move |gate| gate.step_key.as_ref() == Some(step_key) || Some(gate.task) == task)
    }
}

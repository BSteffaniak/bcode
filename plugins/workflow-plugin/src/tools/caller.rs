//! Which workflow step a calling session belongs to.
//!
//! An `agent` step commits its session's id as a memo on its task before admitting a turn in
//! it, so the live agent task whose memo names a session is the step that session works for.
//! Only active runs are searched, and only their live agent tasks.

use bcode_workflow::Engine;
use bcode_workflow::models::{RunId, RunRecord, RunStatus, StepKey, TaskId, TaskRecord};
use bcode_workflow::steps::AGENT_KIND;
use bcode_workflow::storage::RunQuery;

use crate::agent::memoed_session;

/// Active runs searched at most for one lookup.
const MAX_ACTIVE_RUNS: usize = 2_000;

/// The workflow step a session works for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Caller {
    /// The step's run.
    pub run: RunRecord,
    /// The step's task.
    pub task: TaskRecord,
}

impl Caller {
    /// The run's id.
    #[must_use]
    pub const fn run_id(&self) -> &RunId {
        &self.run.id
    }

    /// The task's id.
    #[must_use]
    pub const fn task_id(&self) -> TaskId {
        self.task.id
    }

    /// The step key, when the task executes one.
    #[must_use]
    pub fn step_key(&self) -> Option<&str> {
        self.task.step_key.as_ref().map(StepKey::as_str)
    }
}

/// The live agent step `session` works for, if any.
///
/// # Errors
///
/// * A storage failure, as text.
pub async fn find_caller(engine: &Engine, session: &str) -> Result<Option<Caller>, String> {
    let reader = engine.reader();
    let runs = reader
        .runs(&RunQuery {
            status: Some(RunStatus::Active),
            limit: MAX_ACTIVE_RUNS,
            ..RunQuery::default()
        })
        .await
        .map_err(|error| error.to_string())?;
    for run in runs {
        let tasks = reader
            .tasks(&run.id)
            .await
            .map_err(|error| error.to_string())?;
        if let Some(task) = tasks.into_iter().find(|task| {
            task.kind == AGENT_KIND
                && task.is_live()
                && memoed_session(task).is_some_and(|memoed| memoed.session == session)
        }) {
            return Ok(Some(Caller { run, task }));
        }
    }
    Ok(None)
}

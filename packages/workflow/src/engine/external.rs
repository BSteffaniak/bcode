//! Work added to a running task from outside its phases: dynamic child tasks and child runs.
//!
//! An agent step's session runs while its task sleeps, so the work it adds cannot come from the
//! task's own phase. These operations commit it on the task's behalf:
//!
//! * [`spawn_tasks`] adds owned child tasks under a live task, under the run's lease, with a
//!   join policy committed beside them ([`JoinGroup`]). They run like any other task; the
//!   scheduler applies the join
//!   policy (a failure under `fail_fast`, or a completion under `any`, aborts the rest), when the
//!   parent finishes its `completing` hold waits for them to drain, and aborting the parent
//!   aborts them bottom-up.
//! * [`submit_child`] admits a run as a child of a live task, inheriting the parent run's
//!   pinned policy, so the run's depth and descendant limits govern recursion. The child run is
//!   owned work of the task: the task's `completing` hold waits for it, and aborting the task
//!   aborts the child run first.

use std::collections::BTreeSet;

use bcode_workflow_models::{
    AgentStep, CommitRecord, DefinitionRef, DocumentId, DocumentRecord, DocumentScope, JoinPolicy,
    MapStep, RetryPolicy, RunId, RunParent, Schema, Submission, TaskId, TaskRecord, TaskState,
    step_key_problem,
};
use serde_json::{Value, json};

use super::admission::{self, Submitted};
use super::core::Core;
use super::reconcile::{JOIN_DOCUMENT_KIND, JoinGroup};
use crate::error::{EngineError, Refusal};
use crate::steps::scope::step_path;
use crate::steps::{AGENT_KIND, CALL_KIND, MAP_KIND};
use crate::storage::{AdmitOutcome, Authority, CommitBatch, CommitOutcome, Precondition};

/// What a spawned task does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SpawnedWork {
    /// A child agent session.
    Agent {
        /// The agent step.
        step: AgentStep,
        /// Its input.
        input: Value,
    },
    /// A child run of a pinned definition.
    Call {
        /// The definition, pinned in the store.
        definition: DefinitionRef,
        /// The run input.
        input: Value,
        /// The run parameters.
        params: Value,
    },
    /// A fan-out of `map.body` over `items`.
    Map {
        /// The map step; its `over` expression is not evaluated.
        map: MapStep,
        /// The elements.
        items: Vec<Value>,
        /// What the body sees as `input`.
        input: Value,
    },
}

/// One task to add under a live task.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpawnedTask {
    /// Its key, unique among the parent's children; its step key is `<parent step>/<key>`, or
    /// just `<key>` when the parent has none.
    pub key: String,
    /// What it does.
    pub work: SpawnedWork,
    /// Schema its output must match.
    pub output: Option<Schema>,
    /// Maximum time from first start to outcome, in milliseconds.
    pub timeout_ms: Option<u64>,
    /// Retry policy for transient failures; the run's default when absent.
    pub retry: Option<RetryPolicy>,
}

/// A task that was added.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Spawned {
    /// Its key.
    pub key: String,
    /// Its task.
    pub task: TaskId,
    /// Its step key.
    pub step_key: String,
}

fn task_input(work: &SpawnedWork) -> (&'static str, Value) {
    match work {
        SpawnedWork::Agent { step, input } => (AGENT_KIND, json!({ "step": step, "input": input })),
        SpawnedWork::Call {
            definition,
            input,
            params,
        } => (
            CALL_KIND,
            json!({ "definition": definition, "input": input, "params": params }),
        ),
        SpawnedWork::Map { map, items, input } => (
            MAP_KIND,
            json!({ "map": map, "items": items, "scope": { "input": input, "params": Value::Null } }),
        ),
    }
}

/// The live parent `task` of `run`, refusing one that no longer accepts work.
async fn live_parent(core: &Core, run: &RunId, task: TaskId) -> Result<TaskRecord, EngineError> {
    let parent = core
        .storage
        .task(run, task)
        .await?
        .ok_or(EngineError::TaskNotFound(task))?;
    if !parent.is_live()
        || parent.abort_requested
        || matches!(parent.state, TaskState::Completing { .. })
    {
        return Err(EngineError::Refused(Refusal::TaskNotLive(task)));
    }
    Ok(parent)
}

/// Add `tasks` as owned children of the live `parent` task of `run`, joined by `join`, in one
/// commit.
pub async fn spawn_tasks(
    core: &Core,
    run: &RunId,
    parent: TaskId,
    tasks: Vec<SpawnedTask>,
    join: JoinPolicy,
) -> Result<Vec<Spawned>, EngineError> {
    if tasks.is_empty() {
        return Err(EngineError::Invalid("nothing to spawn".into()));
    }
    let parent_record = live_parent(core, run, parent).await?;
    let owned = core
        .owned_run(run)
        .await
        .ok_or_else(|| EngineError::NotOwner(run.clone()))?;
    let mut taken: BTreeSet<String> = core
        .storage
        .tasks(run)
        .await?
        .into_iter()
        .filter_map(|task| task.step_key.map(|key| key.as_str().to_owned()))
        .collect();
    let now = core.clock.now();
    let mut spawned = Vec::with_capacity(tasks.len());
    let mut records = Vec::with_capacity(tasks.len());
    for task in tasks {
        if let Some(problem) = step_key_problem(&task.key) {
            return Err(EngineError::Invalid(problem));
        }
        let step_key = step_path(parent_record.step_key.as_ref(), &task.key);
        if !taken.insert(step_key.as_str().to_owned()) {
            return Err(EngineError::Invalid(format!(
                "step {step_key} already exists in this run; choose another key"
            )));
        }
        let (kind, input) = task_input(&task.work);
        let registered = core.registry.get(kind);
        let id = owned.allocate();
        spawned.push(Spawned {
            key: task.key,
            task: id,
            step_key: step_key.as_str().to_owned(),
        });
        records.push(CommitRecord::Task(TaskRecord {
            run_id: run.clone(),
            id,
            kind: kind.to_owned(),
            version: registered.as_ref().map_or(1, |kind| kind.version()),
            owner: Some(parent),
            step_key: Some(step_key),
            partition_key: None,
            definition: Some(owned.run.definition.clone()),
            upstream: Vec::new(),
            input,
            state: TaskState::pending(Value::Null),
            memos: std::collections::BTreeMap::new(),
            effect: registered.as_ref().map_or_default(|kind| kind.effect()),
            effect_open: None,
            retry: task.retry.or_else(|| owned.run.policy.retry.clone()),
            attempt: 0,
            failures: Vec::new(),
            output_schema: task.output,
            timeout_ms: task.timeout_ms,
            timed_out: false,
            abort_requested: false,
            abort_reason: None,
            aborting: false,
            restarts: 0,
            created_at: now,
            started_at: None,
            ended_at: None,
            revision: 1,
        }));
    }
    let group = JoinGroup {
        policy: join,
        tasks: spawned.iter().map(|spawned| spawned.task).collect(),
    };
    records.push(CommitRecord::Document(DocumentRecord {
        run_id: run.clone(),
        id: DocumentId::from(format!("join/{}/{}", parent, group.tasks[0])),
        scope: DocumentScope::Task { task: parent },
        kind: JOIN_DOCUMENT_KIND.to_owned(),
        version: 1,
        value: serde_json::to_value(&group).unwrap_or(Value::Null),
        retired: false,
        revision: 1,
    }));
    let outcome = core
        .commit(CommitBatch {
            run_id: run.clone(),
            authority: Authority::Lease(owned.lease.clone()),
            preconditions: vec![Precondition::TaskLive(parent)],
            records,
            deliveries: Vec::new(),
            at: now,
        })
        .await?;
    match outcome {
        CommitOutcome::Stored { .. } => Ok(spawned),
        CommitOutcome::Refused(refusal) => Err(refusal.into()),
    }
}

/// Admit `submission` as a child run of the live `parent` task of `run`.
///
/// The child inherits the parent run's pinned policy (its own definition's retry default
/// aside), call tree and, unless the submission names one, working directory; its depth is one
/// more than the parent run's and must stay within `max_depth`, and the tree's descendant count
/// within `max_descendants`.
pub async fn submit_child(
    core: &Core,
    run: &RunId,
    parent: TaskId,
    submission: Submission,
) -> Result<Submitted, EngineError> {
    let parent_run = core
        .storage
        .run(run)
        .await?
        .ok_or_else(|| EngineError::RunNotFound(run.clone()))?;
    live_parent(core, run, parent).await?;
    if let Some(key) = &submission.idempotency_key
        && let Some(existing) = core.storage.submission(key).await?
        && let Some(run) = core.storage.run(&existing).await?
    {
        return Ok(Submitted {
            run,
            created: false,
        });
    }
    let depth = parent_run.depth + 1;
    if let Some(max) = parent_run.policy.limits.max_depth
        && depth > max
    {
        return Err(EngineError::Refused(Refusal::LimitExceeded(format!(
            "run depth {depth} exceeds the limit of {max}"
        ))));
    }
    let working_directory = submission
        .working_directory
        .clone()
        .or_else(|| parent_run.working_directory.clone());
    let launch_context = submission
        .launch_context
        .clone()
        .or_else(|| parent_run.launch_context.clone());
    let mut admission = admission::prepare(core, submission).await?;
    let retry = admission
        .workflow
        .as_ref()
        .and_then(|workflow| workflow.policy.retry.clone());
    admission.run.parent = Some(RunParent {
        run_id: parent_run.id.clone(),
        task_id: parent,
    });
    admission.run.root_run = parent_run.root_run.clone();
    admission.run.depth = depth;
    admission.run.policy = parent_run.policy.clone();
    admission.run.policy.retry = retry;
    admission.run.working_directory = working_directory;
    admission.run.launch_context = launch_context;
    admission.max_descendants = parent_run.policy.limits.max_descendants;
    match admission::store(core, admission).await? {
        AdmitOutcome::Admitted(child) => {
            // The parent may have ended or been aborted while the child was admitted. Its
            // owner then aborts the child on its next pass; asking here as well spares the
            // child from starting work no one will wait for.
            if live_parent(core, run, parent).await.is_err() {
                let _ = admission::request_abort(core, &child.id, None, Some("owner ended".into()))
                    .await;
            }
            Ok(Submitted {
                run: child,
                created: true,
            })
        }
        AdmitOutcome::Existing(run) => Ok(Submitted {
            run,
            created: false,
        }),
        AdmitOutcome::Refused(refusal) => Err(refusal.into()),
    }
}

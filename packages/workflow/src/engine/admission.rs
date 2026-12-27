//! Admission of runs and lease-free inputs to runs.
//!
//! Admission is where policy is pinned: limits, pool, priority and permissions are fixed on
//! the run header and inherited by child runs. Signal deliveries and abort requests are inputs
//! any caller may append to a run's line without holding its lease; the lease holder applies
//! them.

use std::collections::BTreeMap;
use std::sync::Arc;

use bcode_workflow_models::{
    AdmissionPolicy, Body, CommitRecord, DefinitionRef, Diagnostic, EffectClass, IdempotencyKey,
    LeaseState, LoopStep, MapStep, RunId, RunParent, RunRecord, RunStatus, Schema, SignalDelivery,
    SignalKey, SignalRecord, SignalState, Step, StepKind, Submission, SubmissionTarget, TaskError,
    TaskId, TaskRecord, TaskState, Timestamp, Workflow,
};
use serde_json::{Value, json};

use super::core::{Core, OwnedRun};
use crate::error::{EngineError, Refusal};
use crate::hash::definition_ref;
use crate::runtime::PhaseError;
use crate::steps::{BLOCK_KIND, WAIT_KIND};
use crate::storage::{
    Admission, AdmitOutcome, Authority, CommitBatch, CommitOutcome, Precondition,
};
use crate::validate;

/// The result of a submission.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Submitted {
    /// The run's header.
    pub run: RunRecord,
    /// `false` when the idempotency key named an existing run.
    pub created: bool,
}

fn new_run_id() -> RunId {
    RunId::from(format!("run-{}", uuid::Uuid::new_v4().simple()))
}

fn root_task(
    run: &RunId,
    definition: &DefinitionRef,
    workflow: &Workflow,
    scope: &Value,
    now: Timestamp,
) -> TaskRecord {
    TaskRecord {
        run_id: run.clone(),
        id: TaskId(1),
        kind: BLOCK_KIND.into(),
        version: 1,
        owner: None,
        step_key: None,
        partition_key: None,
        definition: Some(definition.clone()),
        upstream: Vec::new(),
        input: json!({ "definition": definition, "scope": scope }),
        state: TaskState::pending(Value::Null),
        memos: BTreeMap::new(),
        effect: EffectClass::Pure,
        effect_open: None,
        retry: None,
        attempt: 0,
        failures: Vec::new(),
        output_schema: workflow.output.clone(),
        timeout_ms: None,
        timed_out: false,
        abort_requested: false,
        abort_reason: None,
        aborting: false,
        restarts: 0,
        created_at: now,
        started_at: None,
        ended_at: None,
        revision: 1,
    }
}

fn pin_policy(
    core: &Core,
    submitted: Option<AdmissionPolicy>,
    workflow: &Workflow,
) -> AdmissionPolicy {
    let defaults = &workflow.policy;
    let mut policy = AdmissionPolicy {
        limits: defaults.limits.clone().or(&core.config.default_limits),
        pool: defaults.pool.clone(),
        priority: defaults.priority,
        permissions: defaults.permissions.clone(),
        retry: defaults.retry.clone(),
    };
    if let Some(submitted) = submitted {
        policy.limits = submitted.limits.or(&policy.limits);
        policy.pool = submitted.pool.or(policy.pool);
        if submitted.priority != 0 {
            policy.priority = submitted.priority;
        }
        policy.permissions = submitted.permissions.or(policy.permissions);
        policy.retry = submitted.retry.or(policy.retry);
    }
    policy
}

fn lease_for(core: &Core, now: Timestamp) -> LeaseState {
    LeaseState {
        owner: core.config.owner.clone(),
        epoch: 1,
        heartbeat_at: now,
        ttl_ms: core.config.lease_ttl_ms,
        released: false,
    }
}

async fn adopt(core: &Core, run: &RunRecord, now: Timestamp) {
    if let Some(lease) = &run.lease {
        core.owned.lock().await.insert(
            run.id.clone(),
            Arc::new(OwnedRun::new(lease.token(), run.clone(), 2, now)),
        );
    }
    core.announce();
}

/// The definition a submission runs, and its pinned identity.
async fn resolve(
    core: &Core,
    target: SubmissionTarget,
) -> Result<(Workflow, DefinitionRef), EngineError> {
    match target {
        SubmissionTarget::Definition { workflow } => {
            let definition = definition_ref(&workflow)
                .map_err(|error| EngineError::Invalid(error.to_string()))?;
            Ok((*workflow, definition))
        }
        SubmissionTarget::Reference { definition } => {
            let workflow = core
                .storage
                .definition(&definition)
                .await?
                .ok_or_else(|| EngineError::DefinitionNotFound(definition.to_string()))?;
            Ok((workflow, definition))
        }
    }
}

/// Plugin steps, at any depth, whose kind no registered task kind provides: their plugin is
/// disabled or missing, so a run would wait on them until it was enabled.
fn unavailable_steps(core: &Core, steps: &[Step]) -> Vec<Diagnostic> {
    let mut diagnostics = Vec::new();
    for step in steps {
        match &step.kind {
            StepKind::Plugin(plugin) => {
                let kind = format!("{}.{}", plugin.plugin, plugin.op);
                if core.registry.get(&kind).is_none() {
                    diagnostics.push(
                        Diagnostic::error(
                            "step_kind_unavailable",
                            format!(
                                "no enabled plugin provides the step kind {kind}; enable the \
                                 plugin that contributes it"
                            ),
                        )
                        .at_step(step.key.clone()),
                    );
                }
            }
            StepKind::Map(MapStep { body, .. }) | StepKind::Loop(LoopStep { body, .. }) => {
                match body {
                    Body::Step(step) => {
                        diagnostics.extend(unavailable_steps(core, std::slice::from_ref(step)));
                    }
                    Body::Block(block) => diagnostics.extend(unavailable_steps(core, &block.steps)),
                }
            }
            _ => {}
        }
    }
    diagnostics
}

/// Validate a resolved submission and build its admission.
fn build(
    core: &Core,
    submission: Submission,
    workflow: Workflow,
    pinned: DefinitionRef,
) -> Result<Admission, EngineError> {
    let mut diagnostics: Vec<Diagnostic> =
        validate::validate_workflow_with(&workflow, &*core.expressions, &core.triggers.kinds)
            .into_iter()
            .filter(Diagnostic::is_error)
            .collect();
    diagnostics.extend(validate::check_run_values(
        &workflow,
        &submission.input,
        &submission.params,
    ));
    diagnostics.extend(unavailable_steps(core, &workflow.steps));
    let submitted = submission.policy.as_ref();
    diagnostics.extend(
        submitted
            .and_then(|policy| policy.permissions.as_deref())
            .map(validate::unsupported_permissions),
    );
    if !diagnostics.is_empty() {
        return Err(EngineError::Validation(diagnostics));
    }
    let now = core.clock.now();
    let id = new_run_id();
    let policy = pin_policy(core, submission.policy, &workflow);
    let scope = json!({ "input": submission.input, "params": submission.params });
    let mut root = root_task(&id, &pinned, &workflow, &scope, now);
    root.partition_key = submission.partition_key;
    let run = RunRecord {
        id: id.clone(),
        definition: pinned,
        status: RunStatus::Active,
        root_task: root.id,
        parent: None,
        root_run: id,
        depth: 0,
        policy,
        idempotency_key: submission.idempotency_key,
        session: submission.session,
        working_directory: submission.working_directory,
        pre_approved_tools: submission.pre_approved_tools,
        launch_context: submission.launch_context,
        lease: Some(lease_for(core, now)),
        head_seq: 0,
        created_at: now,
        ended_at: None,
    };
    Ok(Admission {
        run,
        workflow: Some(workflow),
        root_task: root,
        max_descendants: None,
        trigger: None,
    })
}

/// Resolve and validate a submission into an admission, without consulting its idempotency
/// key.
pub async fn prepare(core: &Core, submission: Submission) -> Result<Admission, EngineError> {
    let (workflow, pinned) = resolve(core, submission.target.clone()).await?;
    build(core, submission, workflow, pinned)
}

/// Store an admission, taking the lease of a newly admitted run.
pub async fn store(core: &Core, admission: Admission) -> Result<AdmitOutcome, EngineError> {
    let now = admission.run.created_at;
    let outcome = core.storage.admit(admission).await?;
    if let AdmitOutcome::Admitted(run) = &outcome {
        adopt(core, run, now).await;
    }
    Ok(outcome)
}

/// Admit a submission.
pub async fn submit(core: &Core, submission: Submission) -> Result<Submitted, EngineError> {
    let (workflow, pinned) = resolve(core, submission.target.clone()).await?;
    if let Some(key) = &submission.idempotency_key
        && let Some(existing) = core.storage.submission(key).await?
        && let Some(run) = core.storage.run(&existing).await?
    {
        return Ok(Submitted {
            run,
            created: false,
        });
    }
    let admission = build(core, submission, workflow, pinned)?;
    match store(core, admission).await? {
        AdmitOutcome::Admitted(run) => Ok(Submitted { run, created: true }),
        AdmitOutcome::Existing(run) => Ok(Submitted {
            run,
            created: false,
        }),
        AdmitOutcome::Refused(refusal) => Err(refusal.into()),
    }
}

fn limit_failure(message: String) -> PhaseError {
    PhaseError::Task(TaskError::terminal("limit_exceeded", message))
}

/// Refuse a called workflow that names a permission profile, which nothing would enforce.
fn refuse_permission_profile(
    workflow: &Workflow,
    definition: &DefinitionRef,
) -> Result<(), PhaseError> {
    workflow
        .policy
        .permissions
        .as_ref()
        .map_or(Ok(()), |profile| {
            let problem = validate::unsupported_permissions(profile).message;
            Err(PhaseError::Task(TaskError::terminal(
                "permission_profile_unsupported",
                format!("the called workflow {definition} cannot run: {problem}"),
            )))
        })
}

/// Admit a child run for a `call` task, idempotently per calling task.
pub async fn admit_child(
    core: &Core,
    parent: &OwnedRun,
    task: TaskId,
    definition: DefinitionRef,
    input: Value,
    params: Value,
) -> Result<RunId, PhaseError> {
    let key = IdempotencyKey::new(format!(
        "call/{}/{}",
        parent.run.id,
        crate::models::task_label(task)
    ));
    if let Some(existing) = core
        .storage
        .submission(&key)
        .await
        .map_err(|error| PhaseError::Runtime(error.into()))?
    {
        return Ok(existing);
    }
    let depth = parent.run.depth + 1;
    if let Some(max) = parent.run.policy.limits.max_depth
        && depth > max
    {
        return Err(limit_failure(format!(
            "call depth {depth} exceeds the limit of {max}"
        )));
    }
    let workflow = core
        .storage
        .definition(&definition)
        .await
        .map_err(|error| PhaseError::Runtime(error.into()))?
        .ok_or_else(|| {
            PhaseError::Task(TaskError::terminal(
                "definition_not_found",
                format!("definition {definition} is not pinned"),
            ))
        })?;
    refuse_permission_profile(&workflow, &definition)?;
    let invalid = validate::check_run_values(&workflow, &input, &params);
    if !invalid.is_empty() {
        return Err(PhaseError::Task(
            TaskError::terminal(
                "invalid_call_input",
                format!(
                    "the called workflow {definition} rejects its input: {}",
                    validate::summarize(&invalid)
                ),
            )
            .with_detail(serde_json::to_value(&invalid).unwrap_or(Value::Null)),
        ));
    }
    let now = core.clock.now();
    let id = new_run_id();
    let scope = json!({ "input": input, "params": params });
    let root = root_task(&id, &definition, &workflow, &scope, now);
    let mut policy = parent.run.policy.clone();
    policy.retry.clone_from(&workflow.policy.retry);
    let run = RunRecord {
        id,
        definition,
        status: RunStatus::Active,
        root_task: root.id,
        parent: Some(RunParent {
            run_id: parent.run.id.clone(),
            task_id: task,
        }),
        root_run: parent.run.root_run.clone(),
        depth,
        policy,
        idempotency_key: Some(key),
        session: None,
        working_directory: parent.run.working_directory.clone(),
        // A pre-approval covers the run the person launched, not runs it calls.
        pre_approved_tools: Vec::new(),
        launch_context: parent.run.launch_context.clone(),
        lease: Some(lease_for(core, now)),
        head_seq: 0,
        created_at: now,
        ended_at: None,
    };
    let outcome = core
        .storage
        .admit(Admission {
            run,
            workflow: Some(workflow),
            root_task: root,
            max_descendants: parent.run.policy.limits.max_descendants,
            trigger: None,
        })
        .await
        .map_err(|error| PhaseError::Runtime(error.into()))?;
    match outcome {
        AdmitOutcome::Admitted(run) => {
            adopt(core, &run, now).await;
            Ok(run.id)
        }
        AdmitOutcome::Existing(run) => Ok(run.id),
        AdmitOutcome::Refused(Refusal::LimitExceeded(message)) => Err(limit_failure(message)),
        AdmitOutcome::Refused(refusal) => Err(PhaseError::Task(TaskError::terminal(
            "admission_refused",
            refusal.to_string(),
        ))),
    }
}

/// Append an abort request to a run's line. The lease holder applies it.
pub async fn request_abort(
    core: &Core,
    run: &RunId,
    task: Option<TaskId>,
    reason: Option<String>,
) -> Result<(), EngineError> {
    let outcome = core
        .commit(CommitBatch {
            run_id: run.clone(),
            authority: Authority::External,
            preconditions: task.map(Precondition::TaskLive).into_iter().collect(),
            records: vec![CommitRecord::AbortRequested { task, reason }],
            deliveries: Vec::new(),
            at: core.clock.now(),
        })
        .await?;
    match outcome {
        CommitOutcome::Stored { .. } => Ok(()),
        CommitOutcome::Refused(Refusal::RunNotFound) => Err(EngineError::RunNotFound(run.clone())),
        CommitOutcome::Refused(refusal) => Err(refusal.into()),
    }
}

/// Deliver a signal to a task.
pub async fn deliver_signal(
    core: &Core,
    run: &RunId,
    task: TaskId,
    key: SignalKey,
    value: Value,
) -> Result<SignalDelivery, EngineError> {
    if !key.is_deliverable() {
        return Ok(SignalDelivery::Invalid);
    }
    if let Some(record) = core.storage.task(run, task).await?
        && record.kind == WAIT_KIND
        && let Some(schema) = record
            .input
            .get("schema")
            .filter(|schema| !schema.is_null())
    {
        let schema = Schema(schema.clone());
        let invalid = validate::check_value(Some(&schema), &value, "invalid_signal_value", "value");
        if !invalid.is_empty() {
            return Err(EngineError::Validation(invalid));
        }
    }
    let now = core.clock.now();
    let outcome = core
        .commit(CommitBatch {
            run_id: run.clone(),
            authority: Authority::External,
            preconditions: vec![Precondition::TaskLive(task)],
            records: vec![CommitRecord::Signal(SignalRecord {
                run_id: run.clone(),
                task_id: task,
                key,
                value: Some(value),
                state: SignalState::Delivered,
                at: now,
                revision: 1,
            })],
            deliveries: Vec::new(),
            at: now,
        })
        .await?;
    Ok(match outcome {
        CommitOutcome::Stored { .. } => SignalDelivery::Delivered,
        CommitOutcome::Refused(Refusal::RunNotFound | Refusal::TaskNotFound(_)) => {
            SignalDelivery::NotFound
        }
        CommitOutcome::Refused(
            Refusal::RunEnded
            | Refusal::TaskNotLive(_)
            | Refusal::SignalExists(SignalState::Expired),
        ) => SignalDelivery::Closed,
        CommitOutcome::Refused(Refusal::SignalExists(_)) => SignalDelivery::Duplicate,
        CommitOutcome::Refused(refusal) => return Err(refusal.into()),
    })
}

/// Detach a run from its session. Needs no lease.
pub async fn detach_session(core: &Core, run: &RunId) -> Result<(), EngineError> {
    let outcome = core
        .commit(CommitBatch {
            run_id: run.clone(),
            authority: Authority::External,
            preconditions: Vec::new(),
            records: vec![CommitRecord::SessionDetached],
            deliveries: Vec::new(),
            at: core.clock.now(),
        })
        .await?;
    match outcome {
        CommitOutcome::Stored { .. } => Ok(()),
        CommitOutcome::Refused(Refusal::RunNotFound) => Err(EngineError::RunNotFound(run.clone())),
        CommitOutcome::Refused(refusal) => Err(refusal.into()),
    }
}

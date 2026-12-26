//! `bcode.script`: runs a script's entry point and commits what its `wf.*` calls asked for.
//!
//! Each phase is one execution from the top. The execution runs on a blocking thread against a
//! snapshot of the task's committed state; then one commit records its documents and log, aborts
//! what it abandoned, and either finishes the task or creates the children it started, records
//! its memos and parks the task waiting on the children it awaited.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use bcode_workflow_models::{
    DocumentId, DocumentScope, JoinPolicy, ScriptStep, StepKey, TaskError, TaskId, TaskOutcome,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::context::{
    DocumentView, Execution, LogLine, MAX_LOG_LINES, ScriptContext, Snapshot, Target,
};
use super::{
    ScriptLimits, ScriptModule, ScriptResult, ScriptRuntime, ScriptRuntimes, ScriptSource,
};
use crate::hash::content_hash;
use crate::registry::{PhaseResult, TaskKind};
use crate::runtime::{ChildSpec, DocumentWrite, NextState, TaskRuntime};
use crate::steps::SCRIPT_KIND;

/// Loaded modules kept per kind, by language and source hash.
const MODULE_CACHE: usize = 64;
/// The document kind of script-written run documents.
const DOCUMENT_KIND: &str = "bcode.script.document";
/// The document kind of a script task's log.
const LOG_KIND: &str = "bcode.script.log";

/// The `bcode.script` task kind, dispatching to registered [`ScriptRuntime`]s by the step's
/// `runtime` language.
pub struct ScriptKind {
    runtimes: ScriptRuntimes,
    limits: ScriptLimits,
    modules: Mutex<BTreeMap<String, Arc<ScriptModule>>>,
}

impl std::fmt::Debug for ScriptKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScriptKind")
            .field("runtimes", &self.runtimes)
            .field("limits", &self.limits)
            .finish_non_exhaustive()
    }
}

impl ScriptKind {
    /// A script kind running `runtimes` under the default limits.
    #[must_use]
    pub fn new(runtimes: ScriptRuntimes) -> Self {
        Self {
            runtimes,
            limits: ScriptLimits::default(),
            modules: Mutex::new(BTreeMap::new()),
        }
    }

    /// Use `limits` for every execution.
    #[must_use]
    pub const fn with_limits(mut self, limits: ScriptLimits) -> Self {
        self.limits = limits;
        self
    }

    /// The document id of a script task's log.
    #[must_use]
    pub fn log_document(task: TaskId) -> DocumentId {
        DocumentId::from(format!(
            "bcode.script.log/{}",
            crate::models::task_label(task)
        ))
    }

    fn module(
        &self,
        runtime: &Arc<dyn ScriptRuntime>,
        step: &ScriptStep,
        source: &str,
    ) -> Result<Arc<ScriptModule>, TaskError> {
        let cache_key = format!(
            "{}:{}",
            runtime.language(),
            content_hash(&json!([step.entry, source]))
        );
        if let Some(module) = self
            .modules
            .lock()
            .ok()
            .and_then(|modules| modules.get(&cache_key).cloned())
        {
            return Ok(module);
        }
        let module = runtime
            .load(&ScriptSource::new(step.entry.clone(), source), &self.limits)
            .map_err(|diagnostics| {
                let messages: Vec<String> = diagnostics
                    .iter()
                    .map(|diagnostic| diagnostic.message.clone())
                    .collect();
                TaskError::terminal(
                    "script_invalid",
                    format!("{} does not load: {}", step.entry, messages.join("; ")),
                )
                .with_detail(serde_json::to_value(&diagnostics).unwrap_or(Value::Null))
            })?;
        if !module.exports.runnable {
            return Err(TaskError::terminal(
                "script_invalid",
                format!(
                    "{} has no entry point: export a default function or main",
                    step.entry
                ),
            ));
        }
        let module = Arc::new(module);
        if let Ok(mut modules) = self.modules.lock() {
            if modules.len() >= MODULE_CACHE {
                modules.clear();
            }
            modules.insert(cache_key, Arc::clone(&module));
        }
        Ok(module)
    }
}

#[derive(Debug, Deserialize)]
struct ScriptInput {
    step: ScriptStep,
    #[serde(default)]
    input: Value,
    #[serde(default)]
    params: Value,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Progress {
    #[serde(default)]
    executions: u32,
}

async fn snapshot(
    runtime: &TaskRuntime,
    input: &ScriptInput,
    limits: ScriptLimits,
) -> Result<Snapshot, crate::runtime::PhaseError> {
    let children = runtime
        .children()
        .await?
        .into_iter()
        .map(|task| (task.id, task.terminal_outcome().cloned()))
        .collect();
    let documents = runtime
        .documents()
        .await?
        .into_iter()
        .filter(|document| document.scope == DocumentScope::Run && !document.retired)
        .map(|document| {
            (
                document.id.into_inner(),
                DocumentView {
                    revision: document.revision,
                    kind: document.kind,
                    version: document.version,
                    value: document.value,
                },
            )
        })
        .collect();
    Ok(Snapshot {
        input: input.input.clone(),
        params: input.params.clone(),
        limits,
        now: runtime.now(),
        memos: runtime.record().memos.clone(),
        children,
        documents,
        kinds: runtime.registered_kinds(),
    })
}

/// Run one execution on a blocking thread.
async fn execute(
    language: Arc<dyn ScriptRuntime>,
    module: Arc<ScriptModule>,
    snapshot: Snapshot,
) -> Result<(ScriptResult, Execution), TaskError> {
    tokio::task::spawn_blocking(move || {
        let context = ScriptContext::new(snapshot);
        let result = language.run(&module, context.clone());
        (result, context.take())
    })
    .await
    .map_err(|error| {
        TaskError::terminal(
            "script_runtime_failed",
            format!("the script runtime stopped unexpectedly: {error}"),
        )
    })
}

/// What one commit does, computed before the commit closure, which may run more than once.
struct Plan {
    /// New children to create: script key, fingerprint and task spec. `None` specs are claimed
    /// without a task.
    children: Vec<(String, String, Option<ChildSpec>)>,
    scope_claims: Vec<String>,
    memos: Vec<(String, Value)>,
    documents: Vec<DocumentWrite>,
    aborts: Vec<TaskId>,
    next: Next,
}

enum Next {
    Finish(TaskOutcome),
    /// Wait on these targets, or run again at once when none is live.
    Wait {
        targets: Vec<Target>,
        policy: JoinPolicy,
        progress: Value,
    },
}

fn child_step_key(task_key: Option<&StepKey>, key: &str) -> StepKey {
    task_key.map_or_else(
        || StepKey::from(key),
        |prefix| StepKey::from(format!("{prefix}/{key}")),
    )
}

fn log_write(
    runtime: &TaskRuntime,
    existing: Option<(u64, usize)>,
    logs: &[LogLine],
) -> Option<DocumentWrite> {
    let (base, written) = existing.map_or((None, 0), |(revision, lines)| (Some(revision), lines));
    if logs.len() <= written {
        return None;
    }
    let lines: Vec<&LogLine> = logs.iter().take(MAX_LOG_LINES).collect();
    Some(DocumentWrite {
        id: ScriptKind::log_document(runtime.task_id()),
        scope: DocumentScope::Task {
            task: runtime.task_id(),
        },
        kind: LOG_KIND.into(),
        version: 1,
        value: json!({ "lines": lines }),
        base,
    })
}

/// The document writes an execution makes: its run documents and its log.
async fn document_writes(
    runtime: &TaskRuntime,
    execution: &mut Execution,
) -> Result<Vec<DocumentWrite>, crate::runtime::PhaseError> {
    let log = runtime
        .document(&ScriptKind::log_document(runtime.task_id()))
        .await?
        .map(|document| {
            let lines = document.value["lines"].as_array().map_or(0, Vec::len);
            (document.revision, lines)
        });
    let mut documents: Vec<DocumentWrite> = std::mem::take(&mut execution.documents)
        .into_iter()
        .map(|(id, set)| DocumentWrite {
            id: DocumentId::from(id),
            scope: DocumentScope::Run,
            kind: set
                .base
                .as_ref()
                .map_or_else(|| DOCUMENT_KIND.to_owned(), |base| base.kind.clone()),
            version: set.base.as_ref().map_or(1, |base| base.version),
            value: set.value,
            base: set.base.map(|base| base.revision),
        })
        .collect();
    documents.extend(log_write(runtime, log, &execution.logs));
    Ok(documents)
}

/// The targets an execution ended waiting on, without those it abandoned, and the policy.
fn wait_targets(execution: &Execution) -> (Vec<Target>, JoinPolicy) {
    let skipped: BTreeSet<usize> = execution
        .spawned
        .iter()
        .enumerate()
        .filter(|(_, child)| child.skipped)
        .map(|(index, _)| index)
        .collect();
    let mut targets: Vec<Target> = Vec::new();
    for pending in &execution.awaits {
        for target in &pending.targets {
            let dropped = match target {
                Target::New(index) => skipped.contains(index),
                Target::Task(task) => execution.aborts.contains(task),
            };
            if !dropped && !targets.contains(target) {
                targets.push(*target);
            }
        }
    }
    let policy = match execution.awaits.as_slice() {
        [single] => single.policy,
        _ => JoinPolicy::Any,
    };
    (targets, policy)
}

async fn plan(
    runtime: &TaskRuntime,
    input: &ScriptInput,
    progress: &Progress,
    result: ScriptResult,
    mut execution: Execution,
    live: Vec<TaskId>,
) -> Result<Plan, crate::runtime::PhaseError> {
    let task_key = runtime.record().step_key.clone();
    let documents = document_writes(runtime, &mut execution).await?;
    let finish = |outcome: TaskOutcome, documents: Vec<DocumentWrite>| {
        // Children the script never awaited end with it: committed ones are aborted, new ones
        // are never started.
        let mut aborts: BTreeSet<TaskId> = execution.aborts.clone();
        aborts.extend(live.iter().copied());
        Plan {
            children: Vec::new(),
            scope_claims: Vec::new(),
            memos: Vec::new(),
            documents,
            aborts: aborts.into_iter().collect(),
            next: Next::Finish(outcome),
        }
    };
    if let Some(fatal) = execution.fatal.clone() {
        return Ok(finish(TaskOutcome::Failed { error: fatal }, documents));
    }
    match result {
        ScriptResult::Completed(result) => {
            return Ok(finish(TaskOutcome::Completed { result }, documents));
        }
        ScriptResult::Failed(failure) => {
            let error = TaskError::terminal(failure.kind.code(), failure.message);
            return Ok(finish(TaskOutcome::Failed { error }, documents));
        }
        ScriptResult::Suspended => {}
    }
    if execution.awaits.is_empty() {
        let error = TaskError::terminal(
            "script_stalled",
            "the script stopped awaiting something that is not a wf call",
        );
        return Ok(finish(TaskOutcome::Failed { error }, documents));
    }
    let scope = json!({ "input": input.input, "params": input.params });
    let mut children = Vec::with_capacity(execution.spawned.len());
    for child in &execution.spawned {
        let spec = if child.skipped {
            None
        } else {
            let step_key = child_step_key(task_key.as_ref(), &child.key);
            match child
                .request
                .child_spec(runtime, step_key, &child.key, &scope)
                .await
            {
                Ok(spec) => Some(spec),
                Err(error) => return Ok(finish(TaskOutcome::Failed { error }, documents)),
            }
        };
        children.push((child.key.clone(), child.fingerprint.clone(), spec));
    }
    let (targets, policy) = wait_targets(&execution);
    Ok(Plan {
        children,
        scope_claims: execution.scope_claims,
        memos: execution.memos,
        documents,
        aborts: execution.aborts.into_iter().collect(),
        next: Next::Wait {
            targets,
            policy,
            progress: json!(Progress {
                executions: progress.executions + 1,
            }),
        },
    })
}

#[async_trait]
impl TaskKind for ScriptKind {
    fn name(&self) -> &str {
        SCRIPT_KIND
    }

    async fn run_phase(&self, runtime: &mut TaskRuntime) -> PhaseResult {
        let input: ScriptInput =
            serde_json::from_value(runtime.input().clone()).map_err(|error| {
                TaskError::terminal("invalid_input", format!("script input: {error}"))
            })?;
        let progress: Progress = if runtime.checkpoint().is_null() {
            Progress::default()
        } else {
            serde_json::from_value(runtime.checkpoint().clone()).map_err(|error| {
                TaskError::terminal("invalid_input", format!("script checkpoint: {error}"))
            })?
        };
        if progress.executions >= self.limits.max_executions {
            return Err(TaskError::terminal(
                "script_rerun_limit",
                format!(
                    "the script ran {} times without finishing; the limit is {}",
                    progress.executions, self.limits.max_executions
                ),
            )
            .into());
        }
        let language = self.runtimes.get(&input.step.runtime).ok_or_else(|| {
            TaskError::terminal(
                "unknown_runtime",
                format!("no script runtime for {} is registered", input.step.runtime),
            )
        })?;
        let source = input.step.source.clone().ok_or_else(|| {
            TaskError::terminal(
                "script_source_missing",
                format!(
                    "the script step's source was not resolved from {}; discovery inlines it",
                    input.step.entry
                ),
            )
        })?;
        let module = self.module(&language, &input.step, &source)?;
        let snapshot = snapshot(runtime, &input, self.limits).await?;
        let live: Vec<TaskId> = snapshot
            .children
            .iter()
            .filter(|(_, outcome)| outcome.is_none())
            .map(|(id, _)| *id)
            .collect();
        let (result, execution) = execute(language, module, snapshot).await?;
        let plan = plan(runtime, &input, &progress, result, execution, live).await?;
        runtime
            .commit(move |tx, _| {
                let mut created: Vec<Option<TaskId>> = Vec::with_capacity(plan.children.len());
                for (key, fingerprint, spec) in &plan.children {
                    let id = spec.as_ref().map(|spec| tx.create_child(spec.clone()));
                    tx.memo(
                        Execution::claim_name(key),
                        Execution::claim(id, fingerprint),
                    );
                    created.push(id);
                }
                for key in &plan.scope_claims {
                    tx.memo(Execution::claim_name(key), Execution::scope_claim());
                }
                for (name, value) in &plan.memos {
                    tx.memo(name.clone(), value.clone());
                }
                for write in &plan.documents {
                    tx.write_document(write.clone());
                }
                for id in &plan.aborts {
                    tx.abort_child(*id);
                }
                Ok(Some(match &plan.next {
                    Next::Finish(outcome) => NextState::Finish(outcome.clone()),
                    Next::Wait {
                        targets,
                        policy,
                        progress,
                    } => {
                        let on: Vec<TaskId> = targets
                            .iter()
                            .filter_map(|target| match target {
                                Target::Task(task) => Some(*task),
                                Target::New(index) => created.get(*index).copied().flatten(),
                            })
                            .collect();
                        if on.is_empty() {
                            NextState::Checkpoint(progress.clone())
                        } else {
                            NextState::Wait {
                                on,
                                policy: *policy,
                                checkpoint: progress.clone(),
                            }
                        }
                    }
                }))
            })
            .await
    }
}

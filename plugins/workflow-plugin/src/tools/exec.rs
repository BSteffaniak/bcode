//! Running one tool call against the hosted engine.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use bcode_tool::{ToolArtifact, ToolInvocationResponse, ToolInvocationResult};
use bcode_workflow::catalog::RegisterError;
use bcode_workflow::models::{
    AgentContext, AgentResponse, AgentStep, Body, DefinitionRef, Expr, JoinPolicy, MapStep,
    PlanEdit, PlanOp, RunId, RunRecord, Schema, SignalKey, Step, StepKey, StepKind, Submission,
    SubmissionTarget, TaskId, TaskOutcome, TaskRecord, Workflow,
};
use bcode_workflow::steps::AGENT_KIND;
use bcode_workflow::{EngineError, SpawnedTask, SpawnedWork};
use bcode_workflow_plugin_models::WORKFLOW_PLUGIN_ID;
use bcode_workflow_ui_models::RunSnapshot;
use serde::Deserialize;
use serde_json::{Map, Value, json};

use super::caller::{Caller, find_caller};
use super::{
    CONTEXT, Descriptor, EDIT_PLAN, MAX_OUTPUT_BYTES, RUN, RUN_ARTIFACT_SCHEMA, SIGNAL, SPAWN,
    failure,
};
use crate::host::Hosted;
use crate::host::snapshot;

/// How long one wait for news lasts before the state is read again.
const WAIT_SLICE: Duration = Duration::from_millis(500);

/// Graph nodes a run result lists at most.
const MAX_RESULT_STEPS: usize = 40;

/// One tool call as the plugin received it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolCall {
    /// The model's call id.
    pub tool_call_id: String,
    /// The tool.
    pub name: String,
    /// Its arguments.
    pub arguments: Value,
    /// Who calls, from preparation.
    pub descriptor: Descriptor,
}

/// A tool failure the model can act on.
#[derive(Debug)]
struct ToolError(String);

impl From<EngineError> for ToolError {
    fn from(error: EngineError) -> Self {
        Self(match error {
            EngineError::NotOwner(run) => format!(
                "run {run} is driven by another daemon; call the tool from a session of that daemon"
            ),
            EngineError::Validation(diagnostics) => {
                bcode_workflow::validate::summarize(&diagnostics)
            }
            other => other.to_string(),
        })
    }
}

impl From<String> for ToolError {
    fn from(message: String) -> Self {
        Self(message)
    }
}

impl From<&str> for ToolError {
    fn from(message: &str) -> Self {
        Self(message.to_owned())
    }
}

type ToolResult<T> = Result<T, ToolError>;

fn arguments<T: serde::de::DeserializeOwned>(value: &Value) -> ToolResult<T> {
    let value = if value.is_null() {
        Value::Object(Map::new())
    } else {
        value.clone()
    };
    serde_json::from_value(value).map_err(|error| ToolError(format!("invalid arguments: {error}")))
}

/// `value` as compact JSON, cut to [`MAX_OUTPUT_BYTES`] on a character boundary.
fn bounded(value: &Value) -> String {
    let mut output = serde_json::to_string(value).unwrap_or_default();
    if output.len() > MAX_OUTPUT_BYTES {
        let mut end = MAX_OUTPUT_BYTES;
        while !output.is_char_boundary(end) {
            end -= 1;
        }
        output.truncate(end);
        output.push_str("\n… output cut; narrow it with `pointer`, `offset` or `limit`");
    }
    output
}

fn success(value: &Value) -> ToolInvocationResponse {
    ToolInvocationResponse {
        output: bounded(value),
        is_error: false,
        content: Vec::new(),
        full_output: None,
        result: None,
    }
}

/// A run result, with the run card the transcript shows for it.
fn run_success(tool_call_id: &str, value: &Value, card: Value) -> ToolInvocationResponse {
    let mut response = success(value);
    response.result = Some(ToolInvocationResult::Artifact {
        artifact: ToolArtifact {
            artifact_id: format!("{tool_call_id}-workflow-run"),
            producer_plugin_id: WORKFLOW_PLUGIN_ID.to_owned(),
            schema: RUN_ARTIFACT_SCHEMA.to_owned(),
            schema_version: 1,
            tool_call_id: Some(tool_call_id.to_owned()),
            title: Some("Workflow run".to_owned()),
            metadata: card,
            refs: Vec::new(),
        },
    });
    response
}

/// Run `call` on `hosted`.
pub(super) async fn run(hosted: &Hosted, call: ToolCall) -> ToolInvocationResponse {
    let caller = match &call.descriptor.session_id {
        Some(session) => match find_caller(&hosted.engine, session).await {
            Ok(caller) => caller,
            Err(error) => return failure(format!("cannot read workflow state: {error}")),
        },
        None => None,
    };
    let context = Context {
        hosted,
        descriptor: &call.descriptor,
        caller,
    };
    let result = match call.name.as_str() {
        RUN => context.run(&call.tool_call_id, &call.arguments).await,
        SPAWN => context
            .spawn(&call.arguments)
            .await
            .map(|value| success(&value)),
        EDIT_PLAN => context
            .edit_plan(&call.arguments)
            .await
            .map(|value| success(&value)),
        CONTEXT => context
            .context(&call.arguments)
            .await
            .map(|value| success(&value)),
        SIGNAL => context
            .signal(&call.arguments)
            .await
            .map(|value| success(&value)),
        other => Err(ToolError(format!("unknown workflow tool {other}"))),
    };
    result.unwrap_or_else(|error| failure(error.0))
}

struct Context<'a> {
    hosted: &'a Hosted,
    descriptor: &'a Descriptor,
    caller: Option<Caller>,
}

/// A task named as `t<N>`.
fn task_id(text: &str) -> Option<TaskId> {
    text.strip_prefix('t')?.parse().ok().map(TaskId)
}

fn task_label(id: TaskId) -> String {
    format!("t{}", id.0)
}

/// What a task's outcome says, for a result: status and output or error.
fn outcome_json(task: &TaskRecord) -> Value {
    match task.terminal_outcome() {
        Some(TaskOutcome::Completed { result }) => {
            json!({ "status": "completed", "output": result })
        }
        Some(TaskOutcome::Failed { error } | TaskOutcome::Faulted { error }) => json!({
            "status": task.terminal_outcome().map_or("failed", TaskOutcome::status_name),
            "error": { "code": error.code, "message": error.message },
        }),
        Some(TaskOutcome::Aborted { reason }) => json!({ "status": "aborted", "reason": reason }),
        Some(TaskOutcome::Orphaned { reason }) => json!({ "status": "orphaned", "reason": reason }),
        None => json!({ "status": task.status().as_str() }),
    }
}

fn project(value: &Value, pointer: Option<&str>) -> Value {
    match pointer {
        Some(pointer) if !pointer.is_empty() => {
            value.pointer(pointer).cloned().unwrap_or(Value::Null)
        }
        _ => value.clone(),
    }
}

/// Whether `outcome` ends a join.
fn join_done(policy: JoinPolicy, tasks: &[TaskRecord]) -> bool {
    let ended = |task: &&TaskRecord| !task.is_live();
    match policy {
        JoinPolicy::AllSettled => tasks.iter().all(|task| !task.is_live()),
        JoinPolicy::FailFast => {
            tasks.iter().all(|task| !task.is_live())
                || tasks.iter().filter(ended).any(|task| {
                    !task
                        .terminal_outcome()
                        .is_some_and(TaskOutcome::is_completed)
                })
        }
        JoinPolicy::Any => {
            tasks.iter().all(|task| !task.is_live())
                || tasks.iter().filter(ended).any(|task| {
                    task.terminal_outcome()
                        .is_some_and(TaskOutcome::is_completed)
                })
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RunArgs {
    #[serde(default)]
    workflow: Option<String>,
    #[serde(default)]
    definition: Option<Value>,
    #[serde(default)]
    input: Value,
    #[serde(default)]
    params: Value,
    #[serde(default)]
    wait: bool,
    #[serde(default)]
    timeout_ms: Option<u64>,
    #[serde(default)]
    idempotency_key: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum SpawnArg {
    Agent {
        key: String,
        prompt: String,
        #[serde(default)]
        input: Value,
        #[serde(default)]
        model: Option<String>,
        #[serde(default)]
        profile: Option<String>,
        #[serde(default)]
        output_schema: Option<Value>,
        #[serde(default)]
        timeout_ms: Option<u64>,
    },
    Call {
        key: String,
        workflow: String,
        #[serde(default)]
        input: Value,
        #[serde(default)]
        params: Value,
        #[serde(default)]
        timeout_ms: Option<u64>,
    },
    Map {
        key: String,
        items: Vec<Value>,
        #[serde(default)]
        prompt: Option<String>,
        #[serde(default)]
        workflow: Option<String>,
        #[serde(default)]
        model: Option<String>,
        #[serde(default)]
        profile: Option<String>,
        #[serde(default)]
        output_schema: Option<Value>,
        #[serde(default)]
        concurrency: Option<u32>,
        #[serde(default)]
        timeout_ms: Option<u64>,
    },
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SpawnArgs {
    tasks: Vec<SpawnArg>,
    #[serde(default)]
    join: JoinPolicy,
    #[serde(default = "yes")]
    wait: bool,
    #[serde(default)]
    timeout_ms: Option<u64>,
}

const fn yes() -> bool {
    true
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct EditPlanArgs {
    #[serde(default)]
    run: Option<String>,
    #[serde(default)]
    block: Option<String>,
    ops: Vec<PlanOp>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct ContextArgs {
    #[serde(default)]
    run: Option<String>,
    #[serde(default)]
    view: Option<String>,
    #[serde(default)]
    task: Option<String>,
    #[serde(default)]
    pointer: Option<String>,
    #[serde(default)]
    offset: Option<usize>,
    #[serde(default)]
    limit: Option<usize>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SignalArgs {
    #[serde(default)]
    run: Option<String>,
    #[serde(default)]
    step: Option<String>,
    #[serde(default)]
    task: Option<String>,
    signal: String,
    #[serde(default)]
    value: Value,
}

fn agent_step(
    prompt: String,
    model: Option<String>,
    profile: Option<String>,
    output_schema: Option<Value>,
) -> AgentStep {
    AgentStep {
        prompt,
        profile,
        model,
        tools: None,
        context: AgentContext::Fresh,
        response: output_schema.map_or(AgentResponse::Text, |schema| AgentResponse::Schema {
            schema: Schema(schema),
            max_corrections: None,
        }),
    }
}

impl Context<'_> {
    const fn engine(&self) -> &bcode_workflow::Engine {
        &self.hosted.engine
    }

    fn session(&self) -> Option<&str> {
        self.descriptor.session_id.as_deref()
    }

    /// The workspace catalogs are discovered from: the caller's run's, else the session's.
    fn workspace(&self) -> Option<PathBuf> {
        self.caller
            .as_ref()
            .and_then(|caller| caller.run.working_directory.clone())
            .or_else(|| self.descriptor.working_directory.clone())
    }

    fn require_caller(&self, tool: &str) -> ToolResult<&Caller> {
        self.caller.as_ref().ok_or_else(|| {
            ToolError(format!(
                "{tool} works only inside a workflow agent step's session; start a run with \
                 workflow.run instead"
            ))
        })
    }

    async fn run_record(&self, run: &RunId) -> ToolResult<RunRecord> {
        self.engine()
            .reader()
            .run(run)
            .await
            .map_err(|error| ToolError(error.to_string()))?
            .ok_or_else(|| ToolError(format!("no run {run}")))
    }

    /// The run `named`, or the caller's.
    async fn target_run(&self, named: Option<&str>) -> ToolResult<RunRecord> {
        match (named, &self.caller) {
            (Some(run), _) => self.run_record(&RunId::new(run)).await,
            (None, Some(caller)) => self.run_record(caller.run_id()).await,
            (None, None) => Err("name the `run`: this session is not a workflow step".into()),
        }
    }

    /// Refuse a run the caller may not change: outside its call tree and not associated
    /// with its session.
    fn addressable(&self, run: &RunRecord) -> ToolResult<()> {
        let in_tree = self
            .caller
            .as_ref()
            .is_some_and(|caller| caller.run.root_run == run.root_run);
        let own_session = self
            .session()
            .is_some_and(|session| run.session.as_deref() == Some(session));
        if in_tree || own_session {
            Ok(())
        } else {
            Err(ToolError(format!(
                "run {} is neither in your workflow's call tree nor started by this session",
                run.id
            )))
        }
    }

    /// Pin catalog entry `name`, seen from the caller's workspace.
    async fn pin(&self, name: &str) -> ToolResult<DefinitionRef> {
        let snapshot = self
            .hosted
            .discover(self.hosted.roots(self.workspace().as_deref()))
            .await;
        self.engine()
            .register(&snapshot.catalog, name)
            .await
            .map_err(|failure| {
                ToolError(match failure {
                    RegisterError::NotFound(name) => format!(
                        "no workflow named {name}; workflow.context cannot list the catalog, \
                         but `bcode workflows list` can"
                    ),
                    RegisterError::NotRunnable {
                        name, diagnostics, ..
                    } => format!(
                        "workflow {name} cannot run: {}",
                        bcode_workflow::validate::summarize(&diagnostics)
                    ),
                    other => other.to_string(),
                })
            })
    }

    /// The configured cap on one wait, applied to a requested timeout.
    fn wait_limit(&self, requested: Option<u64>) -> Duration {
        let cap = self.hosted.config.tools.max_wait_ms;
        Duration::from_millis(requested.map_or(cap, |requested| requested.min(cap)))
    }

    async fn snapshot(&self, run: &RunId) -> ToolResult<RunSnapshot> {
        let inspection = self.engine().inspect(run).await?;
        Ok(snapshot::snapshot(self.engine(), inspection).await?)
    }

    /// Wait until `run` ends or `limit` passes; whether it ended.
    async fn wait_for_run(&self, run: &RunId, limit: Duration) -> ToolResult<bool> {
        let deadline = Instant::now() + limit;
        loop {
            let record = self.run_record(run).await?;
            if record.status.is_terminal() {
                return Ok(true);
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Ok(false);
            }
            let mut watch = self.engine().watch(run, record.head_seq);
            let _ = tokio::time::timeout(remaining.min(WAIT_SLICE), watch.next()).await;
        }
    }

    async fn run(
        &self,
        tool_call_id: &str,
        arguments: &Value,
    ) -> ToolResult<ToolInvocationResponse> {
        let args: RunArgs = self::arguments(arguments)?;
        let target = match (args.workflow, args.definition) {
            (Some(name), None) => SubmissionTarget::Reference {
                definition: self.pin(&name).await?,
            },
            (None, Some(definition)) => SubmissionTarget::Definition {
                workflow: Box::new(
                    serde_json::from_value::<Workflow>(definition)
                        .map_err(|error| ToolError(format!("invalid definition: {error}")))?,
                ),
            },
            _ => return Err("give exactly one of `workflow` and `definition`".into()),
        };
        let session = self
            .caller
            .as_ref()
            .and_then(|caller| caller.run.session.clone())
            .or_else(|| self.session().map(str::to_owned));
        let submission = Submission {
            target,
            input: args.input,
            params: args.params,
            idempotency_key: args.idempotency_key.map(Into::into),
            policy: None,
            partition_key: None,
            session,
            working_directory: self.workspace(),
            // An agent starting a run never pre-approves anything: only a person launching a
            // run can, from a client.
            pre_approved_tools: Vec::new(),
            launch_context: self
                .caller
                .as_ref()
                .and_then(|caller| caller.run.launch_context.clone()),
        };
        let submitted = match &self.caller {
            Some(caller) => {
                self.engine()
                    .submit_child(caller.run_id(), caller.task_id(), submission)
                    .await?
            }
            None => self.engine().submit(submission).await?,
        };
        let run = submitted.run.id;
        let ended = if args.wait {
            self.wait_for_run(&run, self.wait_limit(args.timeout_ms))
                .await?
        } else {
            false
        };
        let snapshot = self.snapshot(&run).await?;
        let mut result = run_result(&snapshot);
        if !submitted.created {
            result["existing"] = Value::Bool(true);
        }
        if args.wait && !ended {
            result["note"] = Value::String(
                "still running after the wait; call workflow.context with this run to check later"
                    .into(),
            );
        }
        Ok(run_success(tool_call_id, &result, run_card(&snapshot)))
    }

    /// Agent tasks in the caller's ancestry, the caller included.
    async fn agent_depth(&self, caller: &Caller) -> ToolResult<u32> {
        let tasks: BTreeMap<TaskId, TaskRecord> = self
            .engine()
            .reader()
            .tasks(caller.run_id())
            .await
            .map_err(|error| ToolError(error.to_string()))?
            .into_iter()
            .map(|task| (task.id, task))
            .collect();
        let mut depth = 0;
        let mut current = Some(caller.task_id());
        while let Some(id) = current {
            let Some(task) = tasks.get(&id) else { break };
            if task.kind == AGENT_KIND {
                depth += 1;
            }
            current = task.owner;
        }
        Ok(depth)
    }

    async fn spawned_work(&self, arg: SpawnArg) -> ToolResult<(SpawnedTask, usize)> {
        Ok(match arg {
            SpawnArg::Agent {
                key,
                prompt,
                input,
                model,
                profile,
                output_schema,
                timeout_ms,
            } => (
                SpawnedTask {
                    key,
                    work: SpawnedWork::Agent {
                        step: agent_step(prompt, model, profile, output_schema),
                        input,
                    },
                    output: None,
                    timeout_ms,
                    retry: None,
                },
                1,
            ),
            SpawnArg::Call {
                key,
                workflow,
                input,
                params,
                timeout_ms,
            } => (
                SpawnedTask {
                    key,
                    work: SpawnedWork::Call {
                        definition: self.pin(&workflow).await?,
                        input,
                        params,
                    },
                    output: None,
                    timeout_ms,
                    retry: None,
                },
                1,
            ),
            SpawnArg::Map {
                key,
                items,
                prompt,
                workflow,
                model,
                profile,
                output_schema,
                concurrency,
                timeout_ms,
            } => {
                let kind = match (prompt, workflow) {
                    (Some(prompt), None) => {
                        StepKind::Agent(agent_step(prompt, model, profile, output_schema))
                    }
                    (None, Some(workflow)) => {
                        let pinned = self.pin(&workflow).await?;
                        StepKind::Call(bcode_workflow::models::CallStep {
                            workflow: pinned.name,
                            hash: Some(pinned.hash),
                            params: None,
                        })
                    }
                    _ => {
                        return Err(ToolError(format!(
                            "map task {key} needs exactly one of `prompt` and `workflow`"
                        )));
                    }
                };
                let count = items.len();
                let body = Step::new("item".into(), kind).with_input("item");
                (
                    SpawnedTask {
                        key,
                        work: SpawnedWork::Map {
                            map: MapStep {
                                over: Expr::from("items"),
                                body: Body::Step(Box::new(body)),
                                join: JoinPolicy::AllSettled,
                                concurrency,
                            },
                            items,
                            input: Value::Null,
                        },
                        output: None,
                        timeout_ms,
                        retry: None,
                    },
                    count,
                )
            }
        })
    }

    async fn spawn(&self, arguments: &Value) -> ToolResult<Value> {
        let args: SpawnArgs = self::arguments(arguments)?;
        let caller = self.require_caller(super::SPAWN)?.clone();
        let limits = &self.hosted.config.tools;
        let depth = self.agent_depth(&caller).await?;
        let max = limits.max_spawn_depth;
        if depth >= max {
            return Err(ToolError(format!(
                "spawning here would nest agents {} deep, past the configured limit of {max} \
                 (tools.max_spawn_depth); do the work yourself",
                depth + 1
            )));
        }
        let mut tasks = Vec::with_capacity(args.tasks.len());
        let mut count = 0;
        for arg in args.tasks {
            let (task, units) = self.spawned_work(arg).await?;
            count += units;
            tasks.push(task);
        }
        let max = limits.max_spawn_tasks;
        if count > max {
            return Err(ToolError(format!(
                "{count} tasks exceed the configured limit of {max} per call \
                 (tools.max_spawn_tasks); split the work"
            )));
        }
        let spawned = self
            .engine()
            .spawn_tasks(caller.run_id(), caller.task_id(), tasks, args.join)
            .await?;
        let ids: Vec<TaskId> = spawned.iter().map(|spawned| spawned.task).collect();
        let waited = if args.wait {
            self.wait_for_join(caller.run_id(), &ids, args.join, args.timeout_ms)
                .await?
        } else {
            false
        };
        let tasks = self.task_records(caller.run_id(), &ids).await?;
        let results: Vec<Value> = spawned
            .iter()
            .zip(&tasks)
            .map(|(spawned, task)| {
                let mut entry = outcome_json(task);
                entry["key"] = Value::String(spawned.key.clone());
                entry["task"] = Value::String(task_label(spawned.task));
                entry
            })
            .collect();
        let mut result = json!({ "join": args.join, "tasks": results });
        if args.wait && !waited {
            result["note"] = Value::String(
                "the join did not settle within the wait; read the tasks later with \
                 workflow.context view=children"
                    .into(),
            );
        }
        Ok(result)
    }

    async fn task_records(&self, run: &RunId, ids: &[TaskId]) -> ToolResult<Vec<TaskRecord>> {
        let all = self
            .engine()
            .reader()
            .tasks(run)
            .await
            .map_err(|error| ToolError(error.to_string()))?;
        Ok(ids
            .iter()
            .filter_map(|id| all.iter().find(|task| task.id == *id).cloned())
            .collect())
    }

    /// Wait for `ids` to satisfy `join`; whether they did. The engine applies the join itself
    /// (it aborts the rest once a `fail_fast` or `any` join settles), so this only watches.
    async fn wait_for_join(
        &self,
        run: &RunId,
        ids: &[TaskId],
        join: JoinPolicy,
        timeout_ms: Option<u64>,
    ) -> ToolResult<bool> {
        let deadline = Instant::now() + self.wait_limit(timeout_ms);
        loop {
            let tasks = self.task_records(run, ids).await?;
            if join_done(join, &tasks) {
                return Ok(true);
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Ok(false);
            }
            let head = self.run_record(run).await?.head_seq;
            let mut watch = self.engine().watch(run, head);
            let _ = tokio::time::timeout(remaining.min(WAIT_SLICE), watch.next()).await;
        }
    }

    async fn edit_plan(&self, arguments: &Value) -> ToolResult<Value> {
        let args: EditPlanArgs = self::arguments(arguments)?;
        let run = self.target_run(args.run.as_deref()).await?;
        self.addressable(&run)?;
        let target = match args.block.as_deref() {
            Some(block) => Some(
                task_id(block)
                    .ok_or_else(|| ToolError(format!("`block` must be t<N>, got {block}")))?,
            ),
            None => self
                .caller
                .as_ref()
                .filter(|caller| caller.run.id == run.id)
                .and_then(|caller| caller.task.owner),
        };
        let ops = args.ops.len();
        self.engine()
            .edit_plan(
                &run.id,
                PlanEdit {
                    target,
                    ops: args.ops,
                },
            )
            .await?;
        Ok(json!({
            "run": run.id,
            "block": task_label(target.unwrap_or(run.root_task)),
            "applied": ops,
        }))
    }

    async fn signal(&self, arguments: &Value) -> ToolResult<Value> {
        let args: SignalArgs = self::arguments(arguments)?;
        let run = self.target_run(args.run.as_deref()).await?;
        self.addressable(&run)?;
        let (signal, key) = match args.signal.split_once('/') {
            Some((signal, key)) => (signal.to_owned(), Some(key.to_owned())),
            None => (args.signal.clone(), None),
        };
        let delivery = match (args.task.as_deref(), args.step.as_deref()) {
            (Some(task), None) => {
                let id = task_id(task)
                    .ok_or_else(|| ToolError(format!("`task` must be t<N>, got {task}")))?;
                let key = key.ok_or("a `task` target needs the signal as name/key")?;
                self.engine()
                    .signal(&run.id, id, SignalKey::new(signal, key), args.value)
                    .await?
            }
            (None, Some(step)) => {
                // A wait is keyed by its step unless its definition says otherwise.
                let key = key.unwrap_or_else(|| step.to_owned());
                self.engine()
                    .signal_step(&run.id, step, SignalKey::new(signal, key), args.value)
                    .await?
            }
            _ => return Err("give exactly one of `step` and `task`".into()),
        };
        Ok(json!({ "run": run.id, "delivery": delivery }))
    }

    async fn context(&self, arguments: &Value) -> ToolResult<Value> {
        let args: ContextArgs = self::arguments(arguments)?;
        let run = self.target_run(args.run.as_deref()).await?;
        let page = Page {
            pointer: args.pointer.as_deref(),
            offset: args.offset.unwrap_or(0),
            limit: args.limit.unwrap_or(50).clamp(1, 200),
        };
        let reader = self.engine().reader();
        let tasks = reader
            .tasks(&run.id)
            .await
            .map_err(|error| ToolError(error.to_string()))?;
        let own = self
            .caller
            .as_ref()
            .filter(|caller| caller.run.id == run.id);
        match args.view.as_deref().unwrap_or("overview") {
            "overview" => Ok(overview(&run, &tasks, own, page.pointer)),
            "tasks" => Ok(page.of(tasks.iter().map(task_row).collect())),
            "task" => {
                let named = args.task.as_deref().ok_or("view=task needs `task`")?;
                task_view(&run, &tasks, named, page.pointer)
            }
            "outputs" => Ok(page.of(tasks
                .iter()
                .filter_map(|task| match task.terminal_outcome() {
                    Some(TaskOutcome::Completed { result }) if task.step_key.is_some() => {
                        Some(json!({
                            "step": step_of(task),
                            "task": task_label(task.id),
                            "output": project(result, page.pointer),
                        }))
                    }
                    _ => None,
                })
                .collect())),
            "documents" => {
                let documents = reader
                    .documents(&run.id)
                    .await
                    .map_err(|error| ToolError(error.to_string()))?;
                Ok(page.of(documents
                    .iter()
                    .filter(|document| !document.retired)
                    .map(|document| {
                        json!({
                            "id": document.id,
                            "kind": document.kind,
                            "scope": document.scope,
                            "value": project(&document.value, page.pointer),
                        })
                    })
                    .collect()))
            }
            "children" => {
                let caller = own.ok_or(
                    "view=children reads the tasks your own step spawned; call it from a \
                     workflow step",
                )?;
                Ok(page.of(tasks
                    .iter()
                    .filter(|task| task.owner == Some(caller.task_id()))
                    .map(|task| {
                        let mut entry = outcome_json(task);
                        entry["task"] = Value::String(task_label(task.id));
                        entry["step"] = json!(step_of(task));
                        if let Some(output) = entry.get("output").cloned() {
                            entry["output"] = project(&output, page.pointer);
                        }
                        entry
                    })
                    .collect()))
            }
            other => Err(ToolError(format!(
                "unknown view {other}; use overview, tasks, task, outputs, documents or children"
            ))),
        }
    }
}

/// Pagination and projection of a context read.
struct Page<'a> {
    pointer: Option<&'a str>,
    offset: usize,
    limit: usize,
}

impl Page<'_> {
    /// One page of `items`, with the total and the next offset when more follow.
    fn of(&self, items: Vec<Value>) -> Value {
        let total = items.len();
        let items: Vec<Value> = items
            .into_iter()
            .skip(self.offset)
            .take(self.limit)
            .collect();
        let next = self.offset + items.len();
        let mut page = json!({ "items": items, "total": total });
        if next < total {
            page["next_offset"] = json!(next);
        }
        page
    }
}

fn step_of(task: &TaskRecord) -> Option<&str> {
    task.step_key.as_ref().map(StepKey::as_str)
}

fn status_of(task: &TaskRecord) -> &'static str {
    task.terminal_outcome()
        .map_or_else(|| task.status().as_str(), TaskOutcome::status_name)
}

fn task_row(task: &TaskRecord) -> Value {
    json!({
        "task": task_label(task.id),
        "step": step_of(task),
        "kind": task.kind,
        "status": status_of(task),
        "owner": task.owner.map(task_label),
    })
}

/// One task in full: `named` is `t<N>` or a step key.
fn task_view(
    run: &RunRecord,
    tasks: &[TaskRecord],
    named: &str,
    pointer: Option<&str>,
) -> ToolResult<Value> {
    let task = task_id(named)
        .and_then(|id| tasks.iter().find(|task| task.id == id))
        .or_else(|| tasks.iter().rev().find(|task| step_of(task) == Some(named)))
        .ok_or_else(|| ToolError(format!("no task or step {named} in run {}", run.id)))?;
    let mut entry = outcome_json(task);
    entry["task"] = Value::String(task_label(task.id));
    entry["step"] = json!(step_of(task));
    entry["kind"] = Value::String(task.kind.clone());
    entry["input"] = task
        .input
        .get("input")
        .cloned()
        .unwrap_or_else(|| task.input.clone());
    entry["attempt"] = json!(task.attempt);
    entry["children"] = json!(
        tasks
            .iter()
            .filter(|child| child.owner == Some(task.id))
            .map(|child| task_label(child.id))
            .collect::<Vec<_>>()
    );
    Ok(project(&entry, pointer))
}

/// The run, and for the caller's own run its step, input and upstream outputs.
fn overview(
    run: &RunRecord,
    tasks: &[TaskRecord],
    own: Option<&Caller>,
    pointer: Option<&str>,
) -> Value {
    let root = tasks.iter().find(|task| task.id == run.root_task);
    let mut overview = json!({
        "run": run.id,
        "workflow": run.definition.name,
        "status": run.status.as_str(),
        "input": project(&snapshot::run_input(root), pointer),
    });
    if let Some(parent) = &run.parent {
        overview["parent_run"] = json!(parent.run_id);
    }
    if let Some(root) = root
        && root.terminal_outcome().is_some()
    {
        let outcome = outcome_json(root);
        for field in ["output", "error"] {
            if let Some(value) = outcome.get(field) {
                overview[field] = value.clone();
            }
        }
    }
    if let Some(caller) = own {
        let task = tasks
            .iter()
            .find(|task| task.id == caller.task_id())
            .unwrap_or(&caller.task);
        // Upstream: completed siblings in the same block, which the step's input reads.
        let upstream: Map<String, Value> = tasks
            .iter()
            .filter(|other| other.owner == task.owner && other.id != task.id)
            .filter_map(|other| match other.terminal_outcome() {
                Some(TaskOutcome::Completed { result }) => Some((
                    step_of(other).map_or_else(
                        || task_label(other.id),
                        |key| key.rsplit('/').next().unwrap_or_default().to_owned(),
                    ),
                    project(result, pointer),
                )),
                _ => None,
            })
            .collect();
        overview["you"] = json!({
            "task": task_label(task.id),
            "step": step_of(task),
            "input": project(task.input.get("input").unwrap_or(&Value::Null), pointer),
            "upstream": upstream,
            "children": tasks.iter().filter(|child| child.owner == Some(task.id)).count(),
        });
    }
    overview
}

/// The model-facing result of a run: status, output or error, and its steps' statuses.
fn run_result(snapshot: &RunSnapshot) -> Value {
    let steps: Map<String, Value> = snapshot
        .graph
        .nodes
        .iter()
        .take(MAX_RESULT_STEPS)
        .map(|node| {
            (
                node.step_key.as_str().to_owned(),
                serde_json::to_value(node.status).unwrap_or(Value::Null),
            )
        })
        .collect();
    let mut result = json!({
        "run": snapshot.summary.run_id,
        "workflow": snapshot.summary.definition.name,
        "status": snapshot.summary.status.as_str(),
        "steps": steps,
    });
    if let Some(output) = &snapshot.output {
        result["output"] = output.clone();
    }
    if let Some(error) = &snapshot.error {
        result["error"] = json!({ "code": error.code, "message": error.message });
    }
    result
}

/// What the transcript card of a run shows: the run, its status, its steps in plan order and
/// the steps blocked on a person (`blocked`, each with `waiting_on`).
fn run_card(snapshot: &RunSnapshot) -> Value {
    let nodes: Vec<Value> = snapshot
        .graph
        .nodes
        .iter()
        .take(MAX_RESULT_STEPS)
        .map(|node| {
            let mut step = json!({
                "step": node.step_key.as_str(),
                "label": node.label,
                "kind": node.kind,
                "status": node.status,
                "depth": node.step_key.as_str().matches('/').count(),
            });
            if let Some(wait) = snapshot.step_waiting_on(&node.step_key) {
                step["waiting_on"] = json!(wait);
            }
            step
        })
        .collect();
    let blocked: Vec<Value> = snapshot
        .blocked_tasks()
        .map(|(task, wait)| {
            json!({
                "step": task
                    .record
                    .step_key
                    .as_ref()
                    .map_or_else(|| bcode_workflow::models::task_label(task.record.id), ToString::to_string),
                "waiting_on": wait,
            })
        })
        .collect();
    json!({
        "run": snapshot.summary.run_id,
        "workflow": snapshot.summary.definition.name,
        "status": snapshot.summary.status.as_str(),
        "blocked": blocked,
        "steps": nodes,
        "more_steps": snapshot.graph.nodes.len().saturating_sub(MAX_RESULT_STEPS),
        "error": snapshot.error.as_ref().map(|error| error.message.clone()),
    })
}

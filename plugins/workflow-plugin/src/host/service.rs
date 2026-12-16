//! The operations of `bcode.workflow/v1`, run on the host's runtime.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use bcode_workflow::catalog::RegisterError;
use bcode_workflow::hash::content_hash;
use bcode_workflow::models::{Diagnostic, Format, RunId, Submission, SubmissionTarget, TaskId};
use bcode_workflow::representation;
use bcode_workflow::storage::{RunCursor, RunOrder, RunQuery};
use bcode_workflow::{EngineError, TriggerError};
use bcode_workflow_plugin_models::approvals::{ApprovalPreview, PreviewApprovalsRequest};
use bcode_workflow_plugin_models::{
    AbortRequest, CatalogRequest, CatalogResponse, DetachRequest, Done, EditPlanRequest,
    EmitTriggerEventRequest, EmitTriggerEventResponse, EmittedTriggerEvent, InspectRunRequest,
    ListRunsRequest, MAX_RUN_LIST, MAX_WATCH_COMMITS, MAX_WATCH_WAIT_MS, RetryRequest,
    RetryResponse, RunLaunchContext, RunListCursor, RunListResponse, SaveDefinitionRequest,
    SaveDefinitionResponse, SignalRequest, SignalResponse, StartRunRequest, StartRunResponse,
    TriggerStatusRequest, TriggerStatusResponse, ValidateRequest, ValidateResponse,
    WatchCatalogRequest, WatchCatalogResponse, WatchRunRequest, WatchRunResponse, WatchRunsRequest,
    WatchRunsResponse, error, op,
};
use bcode_workflow_ui_models::{
    AbortTarget, CatalogSnapshot, RetryTarget, RunList, RunSnapshot, TaskTarget,
};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

use super::Hosted;
use super::snapshot;

/// How often a watch rechecks a catalog or run list.
const WATCH_POLL: Duration = Duration::from_millis(500);

/// A failed operation: a code from [`bcode_workflow_plugin_models::error`] and a message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceFailure {
    /// Stable code.
    pub code: String,
    /// What went wrong.
    pub message: String,
}

impl ServiceFailure {
    /// A failure with `code`.
    #[must_use]
    pub fn new(code: &str, message: impl Into<String>) -> Self {
        Self {
            code: code.to_owned(),
            message: message.into(),
        }
    }
}

impl std::fmt::Display for ServiceFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for ServiceFailure {}

type Result<T> = std::result::Result<T, ServiceFailure>;

fn rejected(message: impl Into<String>) -> ServiceFailure {
    ServiceFailure::new(error::REJECTED, message)
}

fn engine_failure(failure: EngineError) -> ServiceFailure {
    match failure {
        EngineError::RunNotFound(run) => {
            ServiceFailure::new(error::NOT_FOUND, format!("no run {run}"))
        }
        EngineError::TaskNotFound(task) => {
            ServiceFailure::new(error::NOT_FOUND, format!("no task t{}", task.0))
        }
        EngineError::DefinitionNotFound(name) => {
            ServiceFailure::new(error::NOT_FOUND, format!("no definition {name}"))
        }
        EngineError::NotOwner(run) => ServiceFailure::new(
            error::NOT_OWNER,
            format!("another daemon drives run {run}; edit it there"),
        ),
        EngineError::Validation(diagnostics) => {
            rejected(bcode_workflow::validate::summarize(&diagnostics))
        }
        EngineError::PlanEdit(message) => rejected(message),
        EngineError::Refused(refusal) => rejected(refusal.to_string()),
        other => ServiceFailure::new(error::FAILED, other.to_string()),
    }
}

fn trigger_failure(failure: TriggerError) -> ServiceFailure {
    match failure {
        TriggerError::UnknownSignal(name) => ServiceFailure::new(
            error::NOT_FOUND,
            format!("no signal binding is named {name}"),
        ),
        TriggerError::NotExternal(binding) => {
            rejected(format!("binding {binding} does not accept external events"))
        }
        TriggerError::Engine(failure) => engine_failure(failure),
        other => ServiceFailure::new(error::FAILED, other.to_string()),
    }
}

fn decode<T: DeserializeOwned>(payload: &[u8]) -> Result<T> {
    let payload = if payload.is_empty() { b"{}" } else { payload };
    serde_json::from_slice(payload)
        .map_err(|failure| ServiceFailure::new(error::INVALID_REQUEST, failure.to_string()))
}

fn encode<T: Serialize>(value: &T) -> Result<Vec<u8>> {
    serde_json::to_vec(value)
        .map_err(|failure| ServiceFailure::new(error::FAILED, failure.to_string()))
}

fn wait_of(wait_ms: u64) -> Duration {
    Duration::from_millis(wait_ms.min(MAX_WATCH_WAIT_MS))
}

fn absolute(path: Option<PathBuf>, what: &str) -> Result<Option<PathBuf>> {
    match path {
        Some(path) if !path.is_absolute() => Err(rejected(format!(
            "{what} must be an absolute path: {}",
            path.display()
        ))),
        other => Ok(other),
    }
}

/// Run `operation` on `hosted`.
pub(super) async fn dispatch(
    hosted: Arc<Hosted>,
    operation: String,
    payload: Vec<u8>,
) -> Result<Vec<u8>> {
    let hosted = &*hosted;
    match operation.as_str() {
        op::CATALOG => encode(&catalog(hosted, decode(&payload)?).await?),
        op::WATCH_CATALOG => encode(&watch_catalog(hosted, decode(&payload)?).await?),
        op::VALIDATE => encode(&validate(hosted, decode(&payload)?).await?),
        op::SAVE_DEFINITION => encode(&save_definition(decode(&payload)?)?),
        op::START => encode(&start(hosted, decode(&payload)?).await?),
        op::INSPECT => {
            let request: InspectRunRequest = decode(&payload)?;
            encode(&inspect(hosted, &request.run).await?)
        }
        op::WATCH_RUN => encode(&watch_run(hosted, decode(&payload)?).await?),
        op::LIST_RUNS => encode(&list_runs(hosted, &decode(&payload)?).await?),
        op::WATCH_RUNS => encode(&watch_runs(hosted, decode(&payload)?).await?),
        op::ABORT => {
            abort(hosted, decode(&payload)?).await?;
            encode(&Done {})
        }
        op::SIGNAL => encode(&signal(hosted, decode(&payload)?).await?),
        op::RETRY => encode(&retry(hosted, decode(&payload)?).await?),
        op::DETACH => {
            let request: DetachRequest = decode(&payload)?;
            hosted
                .engine
                .detach_session(&request.run)
                .await
                .map_err(engine_failure)?;
            encode(&Done {})
        }
        op::EDIT_PLAN => {
            let request: EditPlanRequest = decode(&payload)?;
            hosted
                .engine
                .edit_plan(&request.run, request.edit)
                .await
                .map_err(engine_failure)?;
            encode(&Done {})
        }
        op::TRIGGER_STATUS => {
            let _: TriggerStatusRequest = decode(&payload)?;
            let bindings = hosted
                .engine
                .trigger_status()
                .await
                .map_err(engine_failure)?;
            encode(&TriggerStatusResponse { bindings })
        }
        op::EMIT_TRIGGER_EVENT => encode(&emit(hosted, decode(&payload)?).await?),
        op::PREVIEW_APPROVALS => encode(&preview_approvals(hosted, decode(&payload)?).await?),
        other => Err(ServiceFailure::new(
            error::UNSUPPORTED_OPERATION,
            format!("unknown workflow operation {other}"),
        )),
    }
}

fn catalog_revision(snapshot: &CatalogSnapshot) -> String {
    content_hash(&serde_json::to_value(snapshot).unwrap_or(Value::Null))
}

async fn catalog(hosted: &Hosted, request: CatalogRequest) -> Result<CatalogResponse> {
    let workspace = absolute(request.workspace, "workspace")?;
    let snapshot = hosted.discover(hosted.roots(workspace.as_deref())).await;
    Ok(CatalogResponse {
        revision: catalog_revision(&snapshot),
        snapshot,
    })
}

async fn watch_catalog(
    hosted: &Hosted,
    request: WatchCatalogRequest,
) -> Result<WatchCatalogResponse> {
    let workspace = absolute(request.workspace, "workspace")?;
    let deadline = Instant::now() + wait_of(request.wait_ms);
    loop {
        let snapshot = hosted.discover(hosted.roots(workspace.as_deref())).await;
        let revision = catalog_revision(&snapshot);
        if request.after_revision.as_ref() != Some(&revision) {
            return Ok(WatchCatalogResponse {
                revision,
                snapshot: Some(snapshot),
            });
        }
        if Instant::now() + WATCH_POLL > deadline {
            return Ok(WatchCatalogResponse {
                revision,
                snapshot: None,
            });
        }
        tokio::time::sleep(WATCH_POLL).await;
    }
}

async fn validate(hosted: &Hosted, request: ValidateRequest) -> Result<ValidateResponse> {
    let path = absolute(Some(request.path), "path")?.unwrap_or_default();
    let Some(directory) = path.parent().map(Path::to_owned) else {
        return Err(rejected("the path names no file"));
    };
    let snapshot = hosted
        .discover(vec![bcode_workflow::models::DiscoveryRoot {
            path: directory,
            kind: bcode_workflow::models::RootKind::Repository,
            tier: 0,
        }])
        .await;
    let canonical = std::fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
    let matches = |candidate: &Path| {
        candidate == path || std::fs::canonicalize(candidate).is_ok_and(|c| c == canonical)
    };
    if let Some(entry) = snapshot
        .catalog
        .entries
        .iter()
        .find(|entry| entry.path.as_deref().is_some_and(matches))
    {
        return Ok(ValidateResponse {
            diagnostics: entry.diagnostics.clone(),
        });
    }
    let file_name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let findings: Vec<Diagnostic> = snapshot
        .catalog
        .diagnostics
        .iter()
        .filter(|finding| !file_name.is_empty() && finding.message.contains(&file_name))
        .cloned()
        .collect();
    if !findings.is_empty() {
        return Ok(ValidateResponse {
            diagnostics: findings,
        });
    }
    if !path.exists() {
        return Err(ServiceFailure::new(
            error::NOT_FOUND,
            format!("{} does not exist", path.display()),
        ));
    }
    Ok(ValidateResponse {
        diagnostics: vec![Diagnostic::error(
            "not_a_workflow",
            format!(
                "{} is not a workflow definition (`<name>.workflow.<toml|yaml|json>` or a \
                 script with an installed runtime)",
                path.display()
            ),
        )],
    })
}

fn save_definition(request: SaveDefinitionRequest) -> Result<SaveDefinitionResponse> {
    let path = match (
        absolute(request.path, "path")?,
        absolute(request.workspace, "workspace")?,
    ) {
        (Some(path), _) => path,
        (None, Some(workspace)) => workspace
            .join(".bcode")
            .join("workflows")
            .join(format!("{}.workflow.toml", request.workflow.name)),
        (None, None) => return Err(rejected("a save needs a path or a workspace")),
    };
    let format = Format::from_workflow_path(&path).unwrap_or(Format::Toml);
    let text = representation::to_string(&request.workflow, format)
        .map_err(|failure| rejected(failure.to_string()))?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|failure| ServiceFailure::new(error::FAILED, failure.to_string()))?;
    }
    std::fs::write(&path, text)
        .map_err(|failure| ServiceFailure::new(error::FAILED, failure.to_string()))?;
    Ok(SaveDefinitionResponse { path })
}

/// Register the catalog entry `name` and return its pinned identity.
async fn register(
    hosted: &Hosted,
    catalog: &bcode_workflow::models::Catalog,
    name: &str,
) -> Result<bcode_workflow::models::DefinitionRef> {
    hosted
        .engine
        .register(catalog, name)
        .await
        .map_err(|failure| match failure {
            RegisterError::NotFound(name) => ServiceFailure::new(
                error::NOT_FOUND,
                format!("no workflow named {name} was discovered"),
            ),
            RegisterError::NotRunnable {
                name, diagnostics, ..
            } => rejected(format!(
                "workflow {name} cannot run: {}",
                bcode_workflow::validate::summarize(&diagnostics)
            )),
            RegisterError::Hash(message) => rejected(message),
            RegisterError::Storage(failure) => {
                ServiceFailure::new(error::FAILED, failure.to_string())
            }
        })
}

/// What the agents of the catalog entry a start would run will likely ask about. Read-only.
async fn preview_approvals(
    hosted: &Hosted,
    request: PreviewApprovalsRequest,
) -> Result<ApprovalPreview> {
    let workspace = absolute(request.workspace, "workspace")?;
    let snapshot = hosted.discover(hosted.roots(workspace.as_deref())).await;
    let definition = register(hosted, &snapshot.catalog, &request.definition).await?;
    let workflow = hosted
        .engine
        .reader()
        .definition(&definition)
        .await
        .map_err(|failure| ServiceFailure::new(error::FAILED, failure.to_string()))?
        .ok_or_else(|| {
            ServiceFailure::new(error::NOT_FOUND, format!("no definition {definition}"))
        })?;
    Ok(super::approvals::preview(hosted.plugin_services.as_ref(), &workflow).await)
}

async fn start(hosted: &Hosted, request: StartRunRequest) -> Result<StartRunResponse> {
    let workspace = absolute(request.workspace, "workspace")?;
    // Checked before anything is registered or admitted: a list a turn would refuse is refused
    // when the person chooses it, not when an agent step first runs.
    if !bcode_session_models::valid_pre_approved_tools(&request.pre_approved_tools) {
        return Err(rejected(
            "pre-approved tools must be at most 256 distinct exact tool names (no patterns)",
        ));
    }
    let snapshot = hosted.discover(hosted.roots(workspace.as_deref())).await;
    let reader = hosted.engine.reader();
    let definition = register(hosted, &snapshot.catalog, &request.definition).await?;
    let existing = match &request.idempotency_key {
        Some(key) => reader
            .submission(&key.as_str().into())
            .await
            .map_err(|failure| ServiceFailure::new(error::FAILED, failure.to_string()))?
            .is_some(),
        None => false,
    };
    let submission = Submission {
        target: SubmissionTarget::Reference { definition },
        input: request.input,
        params: request.params,
        idempotency_key: request.idempotency_key.map(Into::into),
        policy: None,
        partition_key: None,
        session: request.session,
        working_directory: workspace,
        pre_approved_tools: request.pre_approved_tools,
        launch_context: request
            .execution_recipe
            .map(|recipe| serde_json::to_value(RunLaunchContext::new(Some(recipe))))
            .transpose()
            .map_err(|error| rejected(format!("invalid launch context: {error}")))?,
    };
    let submitted = hosted
        .engine
        .submit(submission)
        .await
        .map_err(engine_failure)?;
    Ok(StartRunResponse {
        run_id: submitted.run.id,
        existing,
    })
}

async fn inspect(hosted: &Hosted, run: &RunId) -> Result<RunSnapshot> {
    let inspection = hosted.engine.inspect(run).await.map_err(engine_failure)?;
    snapshot::snapshot(&hosted.engine, inspection)
        .await
        .map_err(engine_failure)
}

async fn watch_run(hosted: &Hosted, request: WatchRunRequest) -> Result<WatchRunResponse> {
    let Some(after) = request.after_seq else {
        let snapshot = inspect(hosted, &request.run).await?;
        return Ok(WatchRunResponse {
            head_seq: snapshot_head(hosted, &request.run).await?,
            commits: Vec::new(),
            more_commits: false,
            snapshot: Some(Box::new(snapshot)),
        });
    };
    let head = snapshot_head(hosted, &request.run).await?;
    if head <= after {
        let mut watch = hosted.engine.watch(&request.run, after);
        let waited = tokio::time::timeout(wait_of(request.wait_ms), watch.next()).await;
        match waited {
            Err(_) => {
                return Ok(WatchRunResponse {
                    head_seq: head,
                    commits: Vec::new(),
                    more_commits: false,
                    snapshot: None,
                });
            }
            Ok(Err(failure)) => {
                return Err(ServiceFailure::new(error::FAILED, failure.to_string()));
            }
            Ok(Ok(_)) => {}
        }
    }
    let mut commits = hosted
        .engine
        .reader()
        .commits(&request.run, after, MAX_WATCH_COMMITS + 1)
        .await
        .map_err(|failure| ServiceFailure::new(error::FAILED, failure.to_string()))?;
    let more_commits = commits.len() > MAX_WATCH_COMMITS;
    commits.truncate(MAX_WATCH_COMMITS);
    let snapshot = inspect(hosted, &request.run).await?;
    Ok(WatchRunResponse {
        head_seq: snapshot
            .graph
            .seq
            .max(commits.last().map_or(after, |c| c.seq)),
        commits,
        more_commits,
        snapshot: Some(Box::new(snapshot)),
    })
}

async fn snapshot_head(hosted: &Hosted, run: &RunId) -> Result<u64> {
    hosted
        .engine
        .reader()
        .run(run)
        .await
        .map_err(|failure| ServiceFailure::new(error::FAILED, failure.to_string()))?
        .map(|record| record.head_seq)
        .ok_or_else(|| ServiceFailure::new(error::NOT_FOUND, format!("no run {run}")))
}

/// A page of the run list, newest first, and its revision.
async fn run_list(hosted: &Hosted, request: &ListRunsRequest) -> Result<RunListResponse> {
    let limit = request.limit.unwrap_or(MAX_RUN_LIST).min(MAX_RUN_LIST) as usize;
    let reader = hosted.engine.reader();
    let runs = reader
        .runs(&RunQuery {
            status: request.status,
            order: RunOrder::NewestFirst,
            before: request.before.as_ref().map(|cursor| RunCursor {
                created_at: cursor.created_at,
                run_id: cursor.run.clone(),
            }),
            limit,
            ..RunQuery::default()
        })
        .await
        .map_err(|failure| ServiceFailure::new(error::FAILED, failure.to_string()))?;
    let next = (runs.len() == limit)
        .then(|| runs.last())
        .flatten()
        .map(|last| RunListCursor {
            created_at: last.created_at,
            run: last.id.clone(),
        });
    let mut summaries = Vec::with_capacity(runs.len());
    for run in &runs {
        // Gate and failure counts come from tasks; read them only for runs still active.
        if run.status.is_terminal() {
            summaries.push(snapshot::header_summary(run));
        } else {
            let tasks = reader
                .tasks(&run.id)
                .await
                .map_err(|failure| ServiceFailure::new(error::FAILED, failure.to_string()))?;
            summaries.push(snapshot::summary(run, &tasks));
        }
    }
    let list = RunList { runs: summaries };
    let revision = content_hash(&serde_json::to_value(&list).unwrap_or(Value::Null));
    Ok(RunListResponse {
        revision,
        list,
        next,
    })
}

async fn list_runs(hosted: &Hosted, request: &ListRunsRequest) -> Result<RunListResponse> {
    run_list(hosted, request).await
}

async fn watch_runs(hosted: &Hosted, request: WatchRunsRequest) -> Result<WatchRunsResponse> {
    let deadline = Instant::now() + wait_of(request.wait_ms);
    loop {
        let current = run_list(hosted, &request.query).await?;
        if request.after_revision.as_ref() != Some(&current.revision) {
            return Ok(WatchRunsResponse {
                revision: current.revision,
                list: Some(current.list),
            });
        }
        if Instant::now() + WATCH_POLL > deadline {
            return Ok(WatchRunsResponse {
                revision: current.revision,
                list: None,
            });
        }
        tokio::time::sleep(WATCH_POLL).await;
    }
}

async fn abort(hosted: &Hosted, request: AbortRequest) -> Result<()> {
    match request.target {
        AbortTarget::Run { run } => hosted.engine.abort_run(&run, request.reason).await,
        AbortTarget::Task { run, task } => {
            hosted.engine.abort_task(&run, task, request.reason).await
        }
    }
    .map_err(engine_failure)
}

async fn signal(hosted: &Hosted, request: SignalRequest) -> Result<SignalResponse> {
    let target = request.target;
    let delivery = match target.task {
        TaskTarget::Task(task) => {
            hosted
                .engine
                .signal(&target.run, task, target.key, request.value)
                .await
        }
        TaskTarget::Step(step) => {
            hosted
                .engine
                .signal_step(&target.run, step.as_str(), target.key, request.value)
                .await
        }
    }
    .map_err(engine_failure)?;
    Ok(SignalResponse { delivery })
}

async fn retry(hosted: &Hosted, request: RetryRequest) -> Result<RetryResponse> {
    let run = request.target.run().clone();
    let inspection = hosted.engine.inspect(&run).await.map_err(engine_failure)?;
    if let RetryTarget::Task { task, .. } = &request.target
        && !inspection.tasks.iter().any(|record| record.id == *task)
    {
        return Err(engine_failure(EngineError::TaskNotFound(TaskId(task.0))));
    }
    let root = inspection
        .tasks
        .iter()
        .find(|task| task.id == inspection.run.root_task);
    let submission = Submission {
        target: SubmissionTarget::Reference {
            definition: inspection.run.definition.clone(),
        },
        input: snapshot::run_input(root),
        params: snapshot::run_params(root),
        idempotency_key: None,
        policy: Some(inspection.run.policy.clone()),
        partition_key: root.and_then(|task| task.partition_key.clone()),
        session: inspection.run.session.clone(),
        working_directory: inspection.run.working_directory.clone(),
        // A retry is a new run: its pre-approvals are chosen again when it is launched.
        pre_approved_tools: Vec::new(),
        launch_context: inspection.run.launch_context.clone(),
    };
    let submitted = hosted
        .engine
        .submit(submission)
        .await
        .map_err(engine_failure)?;
    Ok(RetryResponse {
        run_id: submitted.run.id,
    })
}

async fn emit(
    hosted: &Hosted,
    request: EmitTriggerEventRequest,
) -> Result<EmitTriggerEventResponse> {
    let event_id = request
        .event_id
        .filter(|id| !id.is_empty())
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let emitted = hosted
        .engine
        .emit_trigger_event(&request.target, &event_id, request.payload)
        .await
        .map_err(trigger_failure)?;
    Ok(EmitTriggerEventResponse {
        event_id,
        emitted: emitted
            .into_iter()
            .map(|event| EmittedTriggerEvent {
                binding: event.binding,
                outcome: event.outcome,
            })
            .collect(),
    })
}

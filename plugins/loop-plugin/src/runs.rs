//! Starting, following and stopping loop and goal runs through the daemon's workflow service
//! (`workflow/v1`), and describing their progress.

use std::fmt::Write as _;
use std::path::PathBuf;
use std::time::Duration;

use bcode_client::BcodeClient;
use bcode_plugin_sdk::application::{PluginApplication, PluginApplicationFailure};
use bcode_workflow_models::{RunId, RunStatus, SignalDelivery, TaskOutcome};
use bcode_workflow_plugin_models::approvals::{ApprovalPreview, PreviewApprovalsRequest};
use bcode_workflow_plugin_models::contract::client as endpoint;
use bcode_workflow_plugin_models::ui::{
    AbortTarget, RunSnapshot, RunSummary, SignalTarget, TaskTarget,
};
use bcode_workflow_plugin_models::workflow::contract::TypedServiceEndpoint;
use bcode_workflow_plugin_models::{
    AbortRequest, InspectRunRequest, ListRunsRequest, MAX_WATCH_WAIT_MS, SignalRequest,
    StartRunRequest, StartRunResponse, WORKFLOW_PLUGIN_ID, WatchRunRequest, WatchRunResponse,
    contract,
};
use serde_json::Value;

use crate::continuation;
use crate::judge::{JudgeOutput, Outcome};
use crate::templates;

/// How long one watch call waits.
const WATCH_WAIT_MS: u64 = 5_000;

/// The daemon's workflow service, reached through `application`, the daemon's plugin
/// application.
#[derive(Debug, Clone)]
pub struct Workflows<A = BcodeClient> {
    application: A,
}

impl Workflows {
    /// The service of the daemon `client` talks to. The request timeout is raised so a watch
    /// never times out before the service answers it.
    #[must_use]
    pub const fn new(client: BcodeClient) -> Self {
        Self::over(client.with_request_timeout(Duration::from_millis(MAX_WATCH_WAIT_MS + 20_000)))
    }

    /// The service of this process's default daemon.
    #[must_use]
    pub fn default_endpoint() -> Self {
        Self::new(BcodeClient::default_endpoint())
    }
}

/// What a loop or goal reports when the daemon offers no workflow service.
#[must_use]
pub fn workflow_service_unavailable() -> String {
    // Short enough for a status line, which is where a terminal UI shows a failed command.
    format!(
        "loops and goals need the {WORKFLOW_PLUGIN_ID} plugin, which is not enabled; enable it in [plugins]"
    )
}

impl<A: PluginApplication> Workflows<A> {
    /// The service reached through `application`.
    #[must_use]
    pub const fn over(application: A) -> Self {
        Self { application }
    }

    /// The application the service is reached through.
    #[must_use]
    pub const fn application(&self) -> &A {
        &self.application
    }

    /// Call `E` of `workflow/v1` with `request` through its checked frames.
    async fn call<E: TypedServiceEndpoint>(
        &self,
        request: &E::Request,
    ) -> Result<E::Response, String> {
        let operation_id = E::OPERATION;
        let operation = operation_id.as_str();
        let payload = bcode_plugin_sdk::endpoint_request_payload::<E>(request)
            .map_err(|error| error.to_string())?;
        let response = match self
            .application
            .invoke_plugin_service(
                WORKFLOW_PLUGIN_ID.to_owned(),
                E::INTERFACE_ID.as_str().to_owned(),
                operation.to_owned(),
                payload,
            )
            .await
        {
            Ok(response) => response,
            Err(failure) => return Err(self.routing_failure(&failure).await),
        };
        if let Some(error) = response.error {
            return Err(error.message);
        }
        bcode_plugin_sdk::decode_endpoint_response_payload::<E>(&response.payload)
            .map_err(|error| format!("unreadable {operation} response: {error}"))
    }

    /// Explain a call the daemon could not route: a disabled workflow plugin is named, so the
    /// fix is plain; anything else is reported as the daemon gave it.
    async fn routing_failure(&self, failure: &PluginApplicationFailure) -> String {
        let offered = self
            .application
            .list_plugin_services()
            .await
            .map(|services| {
                services.iter().any(|service| {
                    service.plugin_id == WORKFLOW_PLUGIN_ID
                        && service.interface_id == contract::INTERFACE_ID.as_str()
                })
            });
        if offered == Ok(false) {
            workflow_service_unavailable()
        } else {
            format!(
                "the workflow service is unreachable: {} ({})",
                failure.message, failure.code
            )
        }
    }

    /// What the agents of a `template` run working in `workspace` will likely ask about.
    ///
    /// # Errors
    ///
    /// * The service's refusal or a transport failure, as text.
    pub async fn preview_approvals(
        &self,
        template: &str,
        workspace: Option<PathBuf>,
    ) -> Result<ApprovalPreview, String> {
        self.call::<endpoint::PreviewApprovalsEndpoint>(&endpoint::PreviewApprovalsRequest {
            request: PreviewApprovalsRequest {
                definition: template.to_owned(),
                workspace: workspace.map(|path| path.to_string_lossy().into_owned()),
            },
        })
        .await
    }

    /// The tools to pre-approve for a `template` run launched with `launch`, from `choice`,
    /// and the permission preview when one was read: for [`PreApproval::Listed`] (an error
    /// when it cannot be read) and for [`PreApproval::Nothing`], to show (best effort).
    ///
    /// # Errors
    ///
    /// * The preview could not be read for [`PreApproval::Listed`].
    pub async fn pre_approvals(
        &self,
        template: &str,
        launch: &Launch,
        choice: PreApproval,
    ) -> Result<(Vec<String>, Option<ApprovalPreview>), String> {
        match choice {
            PreApproval::Named(tools) => Ok((tools, None)),
            PreApproval::Listed => {
                let preview = self
                    .preview_approvals(template, launch.workspace.clone())
                    .await
                    .map_err(|error| format!("the permission preview failed: {error}"))?;
                Ok((preview.tools(), Some(preview)))
            }
            PreApproval::Nothing => Ok((
                Vec::new(),
                self.preview_approvals(template, launch.workspace.clone())
                    .await
                    .ok(),
            )),
        }
    }

    /// Start a run.
    ///
    /// # Errors
    ///
    /// * The service's refusal or a transport failure, as text.
    pub async fn start(&self, request: &StartRunRequest) -> Result<StartRunResponse, String> {
        self.call::<endpoint::StartRunEndpoint>(&endpoint::StartRunRequest {
            request: request.clone(),
        })
        .await
    }

    /// Read a run.
    ///
    /// # Errors
    ///
    /// * The service's refusal or a transport failure, as text.
    pub async fn inspect(&self, run: &RunId) -> Result<RunSnapshot, String> {
        self.call::<endpoint::InspectRunEndpoint>(&endpoint::InspectRunRequest {
            request: InspectRunRequest { run: run.clone() },
        })
        .await
    }

    /// Wait up to five seconds for a run's commits after `after_seq`; the response has no
    /// snapshot when none arrived. `None` answers at once with the current snapshot.
    ///
    /// # Errors
    ///
    /// * The service's refusal or a transport failure, as text.
    pub async fn watch(
        &self,
        run: &RunId,
        after_seq: Option<u64>,
    ) -> Result<WatchRunResponse, String> {
        self.call::<endpoint::WatchRunEndpoint>(&endpoint::WatchRunRequest {
            request: WatchRunRequest {
                run: run.clone(),
                after_seq,
                wait_ms: WATCH_WAIT_MS,
            },
        })
        .await
    }

    /// Abort a run.
    ///
    /// # Errors
    ///
    /// * The service's refusal or a transport failure, as text.
    pub async fn abort(&self, run: &RunId, reason: &str) -> Result<(), String> {
        self.call::<endpoint::AbortEndpoint>(&endpoint::AbortRequest {
            request: AbortRequest {
                target: AbortTarget::Run { run: run.clone() },
                reason: Some(reason.to_owned()),
            },
        })
        .await
    }

    /// Answer the clarification question `run` waits on with `answer`.
    ///
    /// # Errors
    ///
    /// * The run is not waiting for an answer, the answer was refused, or the service's
    ///   refusal or a transport failure, as text.
    pub async fn answer(&self, run: &RunId, answer: &str) -> Result<(), String> {
        let snapshot = self.inspect(run).await?;
        let Some(gate) = continuation::clarification(&snapshot) else {
            return Err(format!(
                "{} run {run} is not waiting for an answer",
                snapshot.summary.definition.name
            ));
        };
        let response = self
            .call::<endpoint::SignalEndpoint>(&endpoint::SignalRequest {
                request: SignalRequest {
                    target: SignalTarget {
                        run: run.clone(),
                        task: TaskTarget::Task(gate.task),
                        key: gate.key.clone(),
                    },
                    value: continuation::answer_value(answer),
                },
            })
            .await?;
        match response.delivery {
            SignalDelivery::Delivered => Ok(()),
            SignalDelivery::Duplicate | SignalDelivery::Closed => {
                Err(format!("run {run} already has its answer"))
            }
            SignalDelivery::NotFound => Err(format!("run {run} is gone")),
            SignalDelivery::Invalid => Err("the answer must not be empty".to_owned()),
        }
    }

    /// Start the run that continues the finished `template` run `run`, granting
    /// `max_iterations` (the template's default when `None`). It acts with `launch`'s model
    /// selection, and works in `launch`'s workspace when `run` recorded no directory; the rest
    /// of `launch` is ignored. Continuing `run` again returns the run that already continues it,
    /// whatever the new arguments.
    ///
    /// # Errors
    ///
    /// * Why `run` cannot be continued, that the model selection cannot be recorded, or the
    ///   service's refusal or a transport failure, as text.
    pub async fn continue_run(
        &self,
        template: &str,
        run: &RunId,
        max_iterations: Option<u64>,
        launch: &Launch,
    ) -> Result<StartRunResponse, String> {
        let snapshot = self.inspect(run).await?;
        let name = &snapshot.summary.definition.name;
        if name != template {
            return Err(format!("run {run} is a {name} run, not a {template} run"));
        }
        let mut request = continuation::continuation(&snapshot, max_iterations)?;
        if request.workspace.is_none() {
            request.workspace = launch.workspace_text();
        }
        // The continuation acts with the selection of whoever continues it.
        request.execution_recipe = launch.execution.recipe()?;
        self.start(&request).await
    }

    /// The newest run of `template` associated with `session`, searching only the 200 newest
    /// runs of the service.
    ///
    /// # Errors
    ///
    /// * The service's refusal or a transport failure, as text.
    pub async fn latest_for_session(
        &self,
        template: &str,
        session: &str,
    ) -> Result<Option<RunSummary>, String> {
        let list = self
            .call::<endpoint::ListRunsEndpoint>(&endpoint::ListRunsRequest {
                request: ListRunsRequest {
                    status: None,
                    limit: Some(200),
                    before: None,
                },
            })
            .await?;
        Ok(list
            .list
            .runs
            .into_iter()
            .find(|run| run.definition.name == template && run.session.as_deref() == Some(session)))
    }
}

/// What starting a loop or goal needs besides its parameters.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Launch {
    /// The workspace the run works in; the service refuses a relative path.
    pub workspace: Option<PathBuf>,
    /// The session the run belongs to.
    pub session: Option<String>,
    /// Exact tools the person pre-approved for the run's agent turns.
    pub pre_approved_tools: Vec<String>,
    /// The model selection the run's agents act with.
    pub execution: LaunchExecution,
}

/// The model selection a loop or goal run acts with.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum LaunchExecution {
    /// The daemon's configuration: the launcher has no selection of its own.
    #[default]
    Daemon,
    /// The launcher's selection, as a recipe resolved again for every turn.
    Recipe(Box<bcode_session_models::SubmissionExecutionDescriptor>),
    /// The launcher's selection cannot be recorded; why.
    Unavailable(String),
}

impl From<Option<bcode_command::CallerExecution>> for LaunchExecution {
    fn from(caller: Option<bcode_command::CallerExecution>) -> Self {
        match caller {
            None => Self::Daemon,
            Some(bcode_command::CallerExecution::Recipe { recipe }) => Self::Recipe(recipe),
            Some(bcode_command::CallerExecution::Unavailable { reason }) => {
                Self::Unavailable(reason)
            }
        }
    }
}

impl LaunchExecution {
    /// This process's own model selection, offering on an interactive terminal to save an
    /// environment-variable credential to the vault first and switch the model selection to it.
    #[must_use]
    pub fn current() -> Self {
        match bcode_client::execution_recipe::current_offering_to_save() {
            Ok(recipe) => Self::Recipe(Box::new(recipe)),
            Err(error) => Self::Unavailable(error.to_string()),
        }
    }

    /// The recipe to start a run with.
    ///
    /// # Errors
    ///
    /// * The selection cannot be recorded: starting would silently use the daemon's
    ///   configuration instead.
    pub fn recipe(&self) -> Result<Option<Value>, String> {
        match self {
            Self::Daemon => Ok(None),
            Self::Recipe(recipe) => serde_json::to_value(recipe)
                .map(Some)
                .map_err(|error| format!("the model selection was not recorded: {error}")),
            Self::Unavailable(reason) => Err(format!(
                "the run would act with your model selection, but {reason}"
            )),
        }
    }
}

impl Launch {
    /// The workspace as the workflow service carries it.
    #[must_use]
    pub fn workspace_text(&self) -> Option<String> {
        self.workspace
            .as_deref()
            .map(|path| path.to_string_lossy().into_owned())
    }

    /// The start request for `template` with `params`.
    ///
    /// # Errors
    ///
    /// * The launcher's model selection cannot be recorded; see [`LaunchExecution::recipe`].
    pub fn request(&self, template: &str, params: Value) -> Result<StartRunRequest, String> {
        Ok(StartRunRequest {
            params,
            workspace: self.workspace_text(),
            session: self.session.clone(),
            pre_approved_tools: self.pre_approved_tools.clone(),
            execution_recipe: self.execution.recipe()?,
            ..StartRunRequest::new(template, Value::Null)
        })
    }
}

/// What the person chose to pre-approve for a run they launch.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum PreApproval {
    /// Nothing (the default): the run's agents ask as usual.
    #[default]
    Nothing,
    /// Every tool the permission preview lists.
    Listed,
    /// Exactly these tools.
    Named(Vec<String>),
}

impl PreApproval {
    /// The choice `--pre-approve` values (comma-separated tool names) and `--pre-approve-listed`
    /// make; any named tool overrides `listed`.
    #[must_use]
    pub fn from_flags<S: AsRef<str>>(named: &[S], listed: bool) -> Self {
        let named = bcode_workflow_plugin_models::approvals::parse_tool_list(named);
        if !named.is_empty() {
            Self::Named(named)
        } else if listed {
            Self::Listed
        } else {
            Self::Nothing
        }
    }
}

/// The judged iterations of a run, oldest first.
#[must_use]
pub fn iterations(snapshot: &RunSnapshot) -> Vec<JudgeOutput> {
    let mut judged: Vec<JudgeOutput> = snapshot
        .tasks
        .iter()
        .filter(|task| {
            task.record.kind == format!("{}.{}", crate::judge::NAMESPACE, crate::judge::OP)
        })
        .filter_map(|task| match task.record.terminal_outcome() {
            Some(TaskOutcome::Completed { result }) => {
                serde_json::from_value::<JudgeOutput>(result.clone()).ok()
            }
            _ => None,
        })
        .collect();
    judged.sort_by_key(|output| output.iteration);
    judged
}

const fn outcome_name(outcome: Outcome) -> &'static str {
    match outcome {
        Outcome::Complete => "complete",
        Outcome::Continue => "continuing",
        Outcome::Blocked => "blocked",
        Outcome::Stalled => "stalled",
        Outcome::Exhausted => "exhausted",
    }
}

fn first_line(text: &str) -> &str {
    text.lines()
        .find(|line| !line.trim().is_empty())
        .unwrap_or("")
        .trim()
}

/// One line about one judged iteration.
#[must_use]
pub fn iteration_line(output: &JudgeOutput, max_iterations: Option<u64>) -> String {
    let allowance = max_iterations.map_or_else(String::new, |max| format!("/{max}"));
    let mut line = format!(
        "iteration {}{allowance} · {}",
        output.iterations,
        outcome_name(output.outcome)
    );
    if !output.checkpoints.is_empty() {
        let done = output
            .checkpoints
            .iter()
            .filter(|checkpoint| checkpoint.done)
            .count();
        let _ = write!(line, " · checkpoints {done}/{}", output.checkpoints.len());
    }
    let summary = first_line(&output.summary);
    if !summary.is_empty() {
        line.push_str(" · ");
        line.push_str(summary);
    }
    line
}

/// What `command` (`/loop`, `bcode goal`) says when `run` already had a continuation, so that
/// nothing started. `limit` is the iteration limit the caller asked for, as they wrote it.
#[must_use]
pub fn already_continued(
    command: &str,
    run: &RunId,
    continuation: &RunId,
    limit: Option<&str>,
) -> String {
    let mut text =
        format!("Run {continuation} already continues run {run}; no new run was started.");
    if let Some(limit) = limit {
        let _ = write!(
            text,
            "\nIt keeps the limit it was started with; `{limit}` did not change it. If it ends \
             without reaching its goal, `{command} continue {continuation} {limit}` grants it \
             more iterations."
        );
    }
    text
}

/// Where a run is: its status, its iterations and what it produced.
#[must_use]
pub fn describe(snapshot: &RunSnapshot) -> String {
    let summary = &snapshot.summary;
    let mut text = format!(
        "{} run {} · {}",
        summary.definition.name,
        summary.run_id,
        summary.status.as_str()
    );
    let judged = iterations(snapshot);
    let params = continuation::run_params(snapshot);
    if let Some(earlier) = continuation::continued_run(snapshot) {
        let _ = write!(text, "\ncontinues run {earlier}");
        if let Some(count) = params
            .pointer("/continues/iterations")
            .and_then(Value::as_u64)
        {
            let _ = write!(text, " after {count} iterations");
        }
    }
    if let Some(stop) = plan(snapshot)
        .as_ref()
        .and_then(|plan| plan.get("stop_condition"))
        .and_then(Value::as_str)
    {
        let _ = write!(text, "\nstop condition: {}", first_line(stop));
    }
    for output in &judged {
        text.push('\n');
        text.push_str(&iteration_line(output, None));
    }
    match summary.status {
        RunStatus::Active => {
            if let Some(gate) = continuation::clarification(snapshot) {
                let _ = write!(
                    text,
                    "\nwaiting for your answer: {}\nanswer with `/goal answer <text>`, \
                     `bcode goal answer {run} <text>` or in `/workflows {run}`",
                    gate.prompt.as_deref().unwrap_or("(no question given)"),
                    run = summary.run_id
                );
            } else if judged.is_empty() {
                text.push_str("\nworking on the first iteration");
            }
        }
        RunStatus::Completed => {
            if let Some(status) = snapshot
                .output
                .as_ref()
                .and_then(|output| output.get("status").or_else(|| output.get("outcome")))
                .and_then(Value::as_str)
            {
                let _ = write!(text, "\nresult: {status}");
                if let Some(question) = snapshot
                    .output
                    .as_ref()
                    .and_then(|output| output.get("question"))
                    .and_then(Value::as_str)
                {
                    let _ = write!(text, "\nunanswered question: {question}");
                }
            }
            if !succeeded(snapshot) {
                let _ = write!(
                    text,
                    "\ncontinue it with `/{name} continue [--max <iterations>]`",
                    name = summary.definition.name
                );
            }
        }
        _ => {
            if let Some(error) = &snapshot.error {
                let _ = write!(text, "\nerror: {} ({})", error.message, error.code);
            }
        }
    }
    let _ = write!(
        text,
        "\nfollow it with `/workflows {run}` or `bcode workflows watch {run}`",
        run = summary.run_id
    );
    text
}

/// A goal run's plan: what its planning produced, or the plan it continues.
#[must_use]
pub fn plan(snapshot: &RunSnapshot) -> Option<Value> {
    snapshot
        .tasks
        .iter()
        .rev()
        .filter(|task| {
            task.record
                .step_key
                .as_ref()
                .is_some_and(|key| key.as_str().rsplit('/').next() == Some("plan"))
        })
        .find_map(|task| match task.record.terminal_outcome() {
            Some(TaskOutcome::Completed { result }) => Some(result.clone()),
            _ => None,
        })
        .or_else(|| {
            continuation::run_params(snapshot)
                .pointer("/continues/plan")
                .cloned()
        })
}

/// The result a finished loop or goal run reports: `complete` or `achieved` for success.
#[must_use]
pub fn result_status(snapshot: &RunSnapshot) -> Option<String> {
    let output = snapshot.output.as_ref()?;
    let status = if snapshot.summary.definition.name == templates::GOAL {
        output.get("status")
    } else {
        output.get("outcome")
    };
    status.and_then(Value::as_str).map(str::to_owned)
}

/// Whether a finished run reached its stop condition.
#[must_use]
pub fn succeeded(snapshot: &RunSnapshot) -> bool {
    snapshot.summary.status == RunStatus::Completed
        && matches!(
            result_status(snapshot).as_deref(),
            Some("complete" | "achieved")
        )
}

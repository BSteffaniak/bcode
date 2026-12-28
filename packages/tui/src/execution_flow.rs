//! In-session execution selection, reusing the startup picker and managed admission.

#[cfg(test)]
mod tests;

use crate::model_switcher::inventory::Access;
use crate::terminal_shell::Opening;
use crate::{StartedAgent, TerminalShell, TuiError};
use bcode_harness_models::{HarnessInstance, HarnessOpenRequest};
use bcode_model::execution::{ExecutionModelSelection, ExecutionRoute};
use bcode_session_models::SessionId;
use std::{collections::BTreeMap, path::PathBuf};

/// Chat state needed to return from execution selection without transferring history.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecutionPickerRequest {
    /// Conversation to retain when selection is cancelled or fails.
    pub session_id: Option<SessionId>,
    /// The agent that could not be used in a conversation without a session. Whoever returns
    /// there still has to choose, so that no text goes to Bcode's own agent instead.
    pub unstarted: Option<Box<crate::agent_start::ChosenAgent>>,
    /// Unsubmitted input retained only when returning to this conversation.
    pub draft: String,
    /// Workspace for a newly selected backend.
    pub working_directory: PathBuf,
    /// The conversation's current model, marked in the switcher.
    pub current: crate::model_switcher::inventory::CurrentChoice,
    /// The conversation's current reasoning effort.
    pub current_effort: Option<String>,
    /// What the in-conversation switcher already decided, if anything.
    pub pending: Option<PendingSwitch>,
}

impl ExecutionPickerRequest {
    /// The conversation that the request came from.
    pub(crate) fn origin(&self) -> Opening {
        match &self.unstarted {
            Some(chosen) if self.session_id.is_none() => {
                Opening::Unstarted(chosen.as_ref().clone())
            }
            _ => Opening::Session(self.session_id),
        }
    }
}

/// A decision made in the conversation's switcher that needs the terminal to carry out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PendingSwitch {
    /// Apply this choice; it needs a new conversation or a native tool.
    Apply(Box<crate::model_switcher::Choice>),
    /// Open native tool setup, then choose again.
    Setup,
}

fn unavailable(message: &str) -> TuiError {
    std::io::Error::other(message).into()
}

pub fn managed_start_call(
    instance: HarnessInstance,
    session_id: SessionId,
    open_id: String,
    cwd: &std::path::Path,
) -> Result<bcode_plugin_sdk::managed_session::ManagedSessionCall, TuiError> {
    let cwd = std::fs::canonicalize(cwd)?;
    let working_directory = cwd
        .to_str()
        .ok_or_else(|| unavailable("Workspace must be UTF-8"))?
        .into();
    Ok(bcode_plugin_sdk::managed_session::ManagedSessionCall {
        session_id: Some(session_id.into()),
        parent_session_id: None,
        assistance_destination_session_id: None,
        harness: bcode_harness_models::HarnessRequest {
            schema_version: bcode_harness_models::HARNESS_SCHEMA_VERSION,
            request_id: open_id.clone(),
            instance,
            kind: bcode_harness_models::HarnessRequestKind::Open {
                request: HarnessOpenRequest {
                    context: None,
                    open_id,
                    session_id: session_id.to_string(),
                    generation: 1,
                    working_directory,
                    resume: None,
                    parent_assistance: None,
                    bridged_tools: Vec::new(),
                },
            },
        },
    })
}

pub fn managed_started_session(
    response: &bcode_harness_models::HarnessServiceResponse,
    session_id: SessionId,
    request_id: &str,
    instance_id: &str,
) -> Result<SessionId, TuiError> {
    response
        .validate()
        .map_err(|_| unavailable("Invalid native start response"))?;
    let matches = match &response.kind {
        bcode_harness_models::HarnessServiceResponseKind::Prepared { response: t } => {
            t.session_id == session_id.to_string()
                && t.open_id == request_id
                && t.instance_id == instance_id
                && t.generation == 1
        }
        bcode_harness_models::HarnessServiceResponseKind::Opened { response: t } => {
            t.session_id == session_id.to_string()
                && t.instance_id == instance_id
                && t.generation == 1
        }
        _ => false,
    };
    if !matches
        || response.request_id != request_id
        || response.operation != bcode_harness_models::HarnessOperation::Open
    {
        return Err(unavailable(
            "Native start unavailable or uncertain; inspect Sessions before retrying",
        ));
    }
    Ok(session_id)
}

/// Run the setup choices: native installations, other agents' credentials, or provider setup.
///
/// Does nothing when `no_discovery` is set. Signing in to a native tool starts a session to
/// carry the login. A `launch` lets the setup end with the start of a conversation.
/// # Errors
/// Returns setup, configuration, authentication or terminal errors.
pub async fn run_native_setup_in_shell(
    shell: &mut TerminalShell,
    no_discovery: bool,
    launch: Option<crate::TuiLaunchOptions>,
) -> Result<crate::native_setup::NativeSetupOutcome, TuiError> {
    crate::native_setup::run(shell, no_discovery, launch).await
}

impl TerminalShell {
    pub(crate) async fn run_execution_selection(
        &mut self,
        request: ExecutionPickerRequest,
        plugins: &[bcode_plugin::StaticBundledPlugin],
        options: crate::TuiLaunchOptions,
    ) -> Result<(), TuiError> {
        let opening = Box::pin(self.select_or_return(&request)).await?;
        Box::pin(self.run_chosen(opening, request, plugins, options)).await
    }

    pub(crate) async fn select_execution(
        &mut self,
        request: &ExecutionPickerRequest,
    ) -> Result<Opening, TuiError> {
        let mut pending = request.pending.clone();
        let mut revision = None;
        loop {
            let exit = match pending.take() {
                Some(PendingSwitch::Apply(choice)) => crate::SwitcherExit::Chose(choice),
                Some(PendingSwitch::Setup) => crate::SwitcherExit::Setup,
                None => {
                    if let Some(id) = request.session_id {
                        revision = Some(
                            bcode_client::BcodeClient::default_endpoint()
                                .session_model_revision(id)
                                .await?,
                        );
                    }
                    Box::pin(crate::execution_picker::run_model_switcher(
                        self,
                        request.current.clone(),
                        request.current_effort.clone(),
                        request.session_id.is_some(),
                    ))
                    .await?
                }
            };
            match exit {
                crate::SwitcherExit::Close => return Ok(request.origin()),
                crate::SwitcherExit::Setup => {
                    // The conversation goes on, so that the setup offers no other start.
                    run_native_setup_in_shell(self, false, None).await?;
                }
                crate::SwitcherExit::Chose(choice) => {
                    if let ExecutionRoute::ManagedHarness { plugin_id, .. } =
                        &choice.entry.model.route
                    {
                        let label = bcode_session_view::external_projection::harness_display_label(
                            plugin_id,
                        );
                        let model = choice.entry.title().to_owned();
                        let area = self.terminal()?.area();
                        let start = start_agent(request.clone(), *choice, area);
                        return Ok(Opening::Agent(crate::AgentStart::begin(
                            label, model, start,
                        )));
                    }
                    let applied = Box::pin(self.wait(
                        "Switching model…",
                        Box::pin(apply_provider(request, &choice, revision)),
                    ))
                    .await?;
                    return Ok(Opening::Session(applied));
                }
            }
            if self.stop_requested() {
                return Ok(request.origin());
            }
        }
    }
}

async fn provider_session(
    client: &bcode_client::BcodeClient,
    request: &ExecutionPickerRequest,
    revision: Option<u64>,
    managed: bool,
) -> Result<(SessionId, u64), TuiError> {
    if let (false, Some(id)) = (managed, request.session_id) {
        let revision = revision
            .ok_or_else(|| unavailable("Reopen the model picker to refresh the session"))?;
        return Ok((id, revision));
    }
    let id = client
        .create_session_in_working_directory(None, request.working_directory.clone())
        .await?
        .id;
    Ok((id, client.session_model_revision(id).await?))
}

/// Use a model of Bcode's own agent; returns the session that uses it.
async fn apply_provider(
    request: &ExecutionPickerRequest,
    choice: &crate::model_switcher::Choice,
    revision: Option<u64>,
) -> Result<SessionId, TuiError> {
    let model = &choice.entry.model;
    let ExecutionRoute::ModelProvider { provider_plugin_id } = &model.route else {
        return Err(unavailable("Exact execution route required"));
    };
    let client = bcode_client::BcodeClient::default_endpoint();
    let managed = if let Some(id) = request.session_id {
        client.managed_session_binding(id).await?.is_some()
    } else {
        false
    };
    let (account, binding) = match &choice.entry.access {
        Access::Account { account_reference } => (Some(account_reference.clone()), None),
        Access::Connection { binding_id, .. } => (None, Some(binding_id.clone())),
        Access::Direct => (None, None),
        Access::Connect(_) | Access::Setup { .. } => {
            return Err(unavailable("Complete setup before choosing this model"));
        }
    };
    let (session_id, expected_revision) =
        provider_session(&client, request, revision, managed).await?;
    client
        .set_session_model_checked(
            session_id,
            expected_revision,
            Some(provider_plugin_id.clone()),
            model.model.model_id.clone(),
            account,
            binding,
        )
        .await?;
    if choice.effort.is_some() {
        client
            .set_session_reasoning(session_id, choice.effort.clone(), None)
            .await?;
    }
    Ok(session_id)
}

/// Start the agent of `choice`, or give the conversation's own agent the chosen model.
async fn start_agent(
    request: ExecutionPickerRequest,
    choice: crate::model_switcher::Choice,
    area: bmux_tui::geometry::Rect,
) -> Result<StartedAgent, String> {
    match Box::pin(open_agent(&request, &choice, area)).await {
        Ok(started) => Ok(started),
        Err(error) => {
            let mut reason = start_failure(&error);
            if request.session_id.is_some() {
                reason.push_str(". Your earlier conversation is unchanged in Sessions");
            }
            Err(reason)
        }
    }
}

/// Why an agent did not start, in words for the user. After an answer that does not tell, a
/// session may exist, so that the user looks before choosing again.
#[must_use]
pub fn start_failure(error: &TuiError) -> String {
    use bcode_client::ClientError;
    match error {
        TuiError::Client(ClientError::Server { code, .. })
            if code == "managed_session_unavailable" =>
        {
            "it did not answer, is not signed in, or no longer offers this model. Setup in the model list signs in".into()
        }
        TuiError::Client(ClientError::Server { code, .. })
            if code == "managed_session_uncertain" || code == "managed_session_deadline" =>
        {
            UNKNOWN_START.into()
        }
        TuiError::Client(ClientError::Protocol(message)) => message.clone(),
        TuiError::Client(ClientError::Server { .. }) | TuiError::Io(_) => {
            crate::failure_reason(error)
        }
        error => format!("{}; {UNKNOWN_START}", crate::failure_reason(error)),
    }
}

/// Told when nobody can say whether a session was created.
const UNKNOWN_START: &str =
    "it is not known whether it started. Look in Sessions before choosing again";

async fn open_agent(
    request: &ExecutionPickerRequest,
    choice: &crate::model_switcher::Choice,
    area: bmux_tui::geometry::Rect,
) -> Result<StartedAgent, TuiError> {
    let model = &choice.entry.model;
    let ExecutionRoute::ManagedHarness { instance_id, .. } = &model.route else {
        return Err(unavailable("Exact execution route required"));
    };
    let instance = configured_instances()
        .await?
        .remove(instance_id)
        .ok_or_else(|| unavailable("Selected instance is no longer configured"))?;
    let client = bcode_client::ManagedSessionClient::default_endpoint().waiting_for_start();
    if let Some(id) = request.session_id {
        // Reuse canonical attachment and configuration for same-instance model changes.
        if let Some(binding) = client.session_binding(id).await?
            && binding.instance == instance
        {
            let (connection, _) = client
                .attach_session_projection_window(
                    id,
                    crate::history_flow::initial_transcript_window_request(area),
                )
                .await?;
            let commands = connection.command_handle();
            let result = commands
                .managed_session_configure(
                    binding.target.generation(),
                    uuid::Uuid::new_v4().to_string(),
                    bcode_harness_models::HarnessSessionSetting::Model {
                        model_id: model.native_model_id.clone(),
                    },
                )
                .await;
            commands.detach_commands().await;
            let response = result?;
            if !matches!(
                response.kind,
                bcode_harness_models::HarnessServiceResponseKind::Acknowledged { .. }
            ) {
                return Err(unavailable(
                    "Native model change was not acknowledged; no fallback",
                ));
            }
            return Ok(StartedAgent {
                session_id: id,
                target: None,
            });
        }
    }
    let selection = ExecutionModelSelection {
        model_id: model.model.model_id.clone(),
        route: Some(model.route.clone()),
        account_reference: model.account_reference.clone(),
    };
    start_managed(request, selection, instance, &client).await
}

async fn start_managed(
    request: &ExecutionPickerRequest,
    selection: ExecutionModelSelection,
    instance: HarnessInstance,
    client: &bcode_client::ManagedSessionClient,
) -> Result<StartedAgent, TuiError> {
    let id = SessionId::new();
    let call = managed_start_call(
        instance.clone(),
        id,
        uuid::Uuid::new_v4().to_string(),
        &request.working_directory,
    )?;
    let bcode_harness_models::HarnessRequestKind::Open { request: open } = call.harness.kind else {
        unreachable!()
    };
    let response = client
        .start_selected_session(
            bcode_plugin_sdk::managed_session::ManagedSelectedStartRequest {
                selection: selection.into(),
                instance,
                open,
                parent_session_id: None,
            },
        )
        .await?;
    let bcode_harness_models::HarnessModelsResponseKind::Selected { target, .. } =
        response.response.kind
    else {
        return Err(unavailable(
            "Native creation uncertain; inspect Sessions before retrying",
        ));
    };
    target
        .validate_owner(&id.to_string(), 1)
        .map_err(|_| unavailable("Foreign selected session"))?;
    Ok(StartedAgent {
        session_id: id,
        target: Some(target),
    })
}

pub async fn configured_instances() -> Result<BTreeMap<String, HarnessInstance>, TuiError> {
    let resolution = bcode_client::ManagedSessionClient::default_endpoint()
        .native_registration_resolution()
        .await?;
    let value = resolution
        .configurations
        .get("bcode.harness")
        .ok_or_else(|| unavailable("Native registration catalog unavailable"))?;
    let mut instances = BTreeMap::new();
    if value.get("enabled") == Some(&serde_json::json!(false)) {
        return Ok(instances);
    }
    if let Some(entries) = value
        .get("instances")
        .and_then(serde_json::Value::as_object)
    {
        for (id, entry) in entries {
            if entry.get("enabled") == Some(&serde_json::json!(false)) {
                continue;
            }
            let instance = serde_json::from_value(entry["instance"].clone())?;
            instances.insert(id.clone(), instance);
        }
    }
    Ok(instances)
}

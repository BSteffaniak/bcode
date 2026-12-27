//! The plugin's services, answered with the hosted engine.

use std::sync::{Arc, PoisonError};
use std::time::Duration;

use bcode_client::BcodeClient;
use bcode_command::contract::v1::Commands;
use bcode_command::{CommandList, InvokeCommandRequest, InvokeCommandResponse};
use bcode_model_provider_runtime::ProviderRuntimeError;
use bcode_plugin_sdk::composer::contract as composer;
use bcode_plugin_sdk::{ServiceEventEmitter, activation};
use bcode_tool::{
    ToolEvent, ToolInvocationRequest, ToolInvocationResponse, ToolList, ToolPreparationRequest,
    ToolPreparationResponse,
};
use bcode_workflow_plugin_models::contract::{self, client};
use bcode_workflow_plugin_models::{WORKFLOW_PLUGIN_ID, error};
use bcode_workflow_ui_models::bpdl::workflow_ui_model as ui;
use bmux_plugin_sdk::ServiceCancellation;
use bmux_plugin_sdk::author::{self, Call, Declarations, Plugin};
use bmux_plugin_sdk::typed_dispatch::TypedServiceEventSink;

use crate::host::service::Operation;
use crate::host::{ServiceFailure, WorkflowHost};
use crate::{
    OPEN_COMMAND, SURFACE_KIND, TARGET_OPTION, WorkflowPlugin, completion, daemon_clients, glance,
    open_command, start_host, tools,
};

/// How long deactivation waits for calls that are ending, once the engine has stopped.
const RELEASE_TIMEOUT: Duration = Duration::from_secs(5);

fn runtime_unavailable(_: ProviderRuntimeError) -> author::Error {
    author::Error::service(error::UNAVAILABLE, "workflow runtime unavailable")
}

impl WorkflowPlugin {
    fn host(&self) -> Option<Arc<WorkflowHost>> {
        self.host
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn engine(&self) -> author::Result<Arc<WorkflowHost>> {
        self.host().ok_or_else(|| {
            author::Error::service(
                error::UNAVAILABLE,
                "the workflow engine is not hosted in this process",
            )
        })
    }

    /// Await `work`, which waits for the engine, on the plugin's own runtime.
    async fn wait<F>(&self, work: F) -> author::Result<F::Output>
    where
        F: Future<Output: Send + 'static> + Send + 'static,
    {
        self.runtime
            .get()
            .map_err(runtime_unavailable)?
            .execute(work)
            .await
            .map_err(runtime_unavailable)
    }

    async fn answer<E>(&self, request: E::Request) -> author::Result<E::Response>
    where
        E: Operation<Request: Send + 'static, Response: Send + 'static>,
    {
        let host = self.engine()?;
        self.wait(async move { host.call::<E>(request).await })
            .await?
            .map_err(Into::into)
    }
}

impl Plugin for WorkflowPlugin {
    fn declare(d: &mut Declarations<Self>) {
        d.provide::<dyn contract::v1::Workflow>()
            .provide::<dyn bcode_tool::contract::v2::Tool>()
            .provide::<dyn Commands>()
            .provide::<dyn composer::v1::Composer>()
            .extend::<activation::point::Point>();
    }

    /// Start the engine host. Activation runs only for the backend component; the engine
    /// begins driving runs (and the webhook listener, when configured) after the configured
    /// start delay in the registered daemon, or at the first service call.
    fn activate(
        &self,
        _cx: &mut author::Activation,
    ) -> impl Future<Output = author::Result<()>> + Send {
        let mut host = self.host.lock().unwrap_or_else(PoisonError::into_inner);
        if host.is_none() {
            match start_host() {
                Ok(started) => *host = started.map(Arc::new),
                // Workflows are unavailable; the rest of bcode keeps working.
                Err(error) => tracing::warn!(%error, "workflow: engine host not started"),
            }
        }
        drop(host);
        std::future::ready(Ok(()))
    }

    /// Stop the engine host, its triggers and its webhook listener, then the calls that waited
    /// for them.
    async fn deactivate(&self, _cx: &mut author::Deactivation) -> author::Result<()> {
        let host = self
            .host
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        let stopped = match host {
            Some(host) => self.runtime.run_blocking(move || host.stop()).await,
            None => Ok(()),
        };
        self.runtime
            .release(RELEASE_TIMEOUT)
            .await
            .and(stopped)
            .map_err(|error| author::Error::failed(error.to_string()))
    }
}

/// `/workflows`, contributed when the plugin activates.
impl activation::point::Behavior for WorkflowPlugin {
    fn contributions(
        &self,
        _cx: &Call,
    ) -> impl Future<Output = author::Result<activation::ActivationContributions>> + Send {
        std::future::ready(activation::contributions(&[open_command()], &[]))
    }
}

impl Commands for WorkflowPlugin {
    fn list(&self, _cx: &Call) -> impl Future<Output = author::Result<CommandList>> + Send {
        std::future::ready(Err(author::Error::service(
            "unsupported_operation",
            "workflow commands are contributed, not listed",
        )))
    }

    fn invoke(
        &self,
        _cx: &Call,
        request: InvokeCommandRequest,
    ) -> impl Future<Output = author::Result<InvokeCommandResponse>> + Send {
        std::future::ready(invoke_command(&request))
    }
}

/// Answer `/workflows`: open the workflow surface, at the catalog entry or run its argument
/// names.
pub fn invoke_command(request: &InvokeCommandRequest) -> author::Result<InvokeCommandResponse> {
    if request.command_id != OPEN_COMMAND {
        return Err(author::Error::service(
            "unknown_command",
            "unknown workflow command",
        ));
    }
    let target = ["arguments", "target"]
        .iter()
        .find_map(|name| request.args.get(*name))
        .map(|text| text.trim())
        .filter(|text| !text.is_empty());
    let options = target.map_or_else(
        || serde_json::json!({}),
        |target| serde_json::json!({ TARGET_OPTION: target }),
    );
    Ok(InvokeCommandResponse {
        success: true,
        message: None,
        updated_model: None,
        updated_provider: None,
        updated_thinking: None,
        effects: vec![bcode_command::CommandEffect::OpenPluginSurface {
            surface_kind: SURFACE_KIND.into(),
            instance_id: SURFACE_KIND.into(),
            options,
        }],
    })
}

/// The `workflow.*` agent tools.
impl bcode_tool::contract::v2::Tool for WorkflowPlugin {
    fn list_tools(&self, _cx: &Call) -> impl Future<Output = author::Result<ToolList>> + Send {
        std::future::ready(Ok(tools::list()))
    }

    fn prepare_tool(
        &self,
        _cx: &Call,
        request: ToolPreparationRequest,
    ) -> impl Future<Output = author::Result<ToolPreparationResponse>> + Send {
        std::future::ready(tools::prepare_call(&request))
    }

    async fn invoke_tool(
        &self,
        _cx: &Call,
        request: ToolInvocationRequest,
        _events: TypedServiceEventSink<ToolEvent>,
        cancellation: ServiceCancellation,
    ) -> author::Result<ToolInvocationResponse> {
        let host = self.host();
        self.wait(async move { tools::invoke(host.as_deref(), request, &cancellation).await })
            .await
    }
}

/// Completion of `/workflows <target>`.
impl composer::v1::Composer for WorkflowPlugin {
    async fn search(
        &self,
        cx: &Call,
        request: composer::ComposerSearchRequest,
    ) -> author::Result<composer::ComposerSnapshot> {
        let request = bcode_plugin_sdk::composer::ComposerSearchRequest::from(request);
        if (!request.contribution_id.is_empty()
            && request.contribution_id != completion::CONTRIBUTION_ID)
            || request.validate().is_err()
        {
            return Err(author::Error::service(
                "invalid_request",
                "invalid composer request",
            ));
        }
        let context = bcode_plugin_sdk::definition::product_service_context(
            cx,
            WORKFLOW_PLUGIN_ID,
            composer::INTERFACE_ID_STR,
            composer::OP_SEARCH.as_str(),
            ServiceEventEmitter::default(),
        )?;
        let workspace = self
            .runtime
            .run_blocking(move || completion::workspace(&context))
            .await
            .map_err(runtime_unavailable)?;
        let host = self.host();
        self.wait(async move { completion::search(host.as_deref(), workspace, &request).await })
            .await
            .map(Into::into)
    }
}

/// Glance at an agent step's session, read through this process's daemon clients.
async fn session_glance(
    host: &WorkflowHost,
    clients: [BcodeClient; 2],
    session: &str,
) -> Result<ui::SessionGlance, ServiceFailure> {
    let mut failures = Vec::new();
    for client in clients {
        let session = session.to_owned();
        match host
            .run(|_| async move { glance::read(&client, &session).await })
            .await?
        {
            Ok(glance) => return Ok(glance),
            Err(message) => failures.push(message),
        }
    }
    Err(ServiceFailure::new(error::NOT_FOUND, failures.join("; ")))
}

impl contract::v1::Workflow for WorkflowPlugin {
    async fn catalog(
        &self,
        _cx: &Call,
        request: contract::CatalogRequest,
    ) -> author::Result<contract::CatalogResponse> {
        self.answer::<client::CatalogEndpoint>(client::CatalogRequest { request })
            .await
    }

    async fn watch_catalog(
        &self,
        _cx: &Call,
        request: contract::WatchCatalogRequest,
    ) -> author::Result<contract::WatchCatalogResponse> {
        self.answer::<client::WatchCatalogEndpoint>(client::WatchCatalogRequest { request })
            .await
    }

    async fn validate(
        &self,
        _cx: &Call,
        request: contract::ValidateRequest,
    ) -> author::Result<contract::ValidateResponse> {
        self.answer::<client::ValidateEndpoint>(client::ValidateRequest { request })
            .await
    }

    async fn save_definition(
        &self,
        _cx: &Call,
        request: contract::SaveDefinitionRequest,
    ) -> author::Result<contract::SaveDefinitionResponse> {
        self.answer::<client::SaveDefinitionEndpoint>(client::SaveDefinitionRequest { request })
            .await
    }

    async fn start_run(
        &self,
        _cx: &Call,
        request: contract::StartRunRequest,
    ) -> author::Result<contract::StartRunResponse> {
        self.answer::<client::StartRunEndpoint>(client::StartRunRequest { request })
            .await
    }

    async fn preview_approvals(
        &self,
        _cx: &Call,
        request: ui::PreviewApprovalsRequest,
    ) -> author::Result<ui::ApprovalPreview> {
        self.answer::<client::PreviewApprovalsEndpoint>(client::PreviewApprovalsRequest { request })
            .await
    }

    async fn inspect_run(
        &self,
        _cx: &Call,
        request: contract::InspectRunRequest,
    ) -> author::Result<ui::RunSnapshot> {
        self.answer::<client::InspectRunEndpoint>(client::InspectRunRequest { request })
            .await
    }

    async fn watch_run(
        &self,
        _cx: &Call,
        request: contract::WatchRunRequest,
    ) -> author::Result<contract::WatchRunResponse> {
        self.answer::<client::WatchRunEndpoint>(client::WatchRunRequest { request })
            .await
    }

    async fn list_runs(
        &self,
        _cx: &Call,
        request: contract::ListRunsRequest,
    ) -> author::Result<contract::RunListResponse> {
        self.answer::<client::ListRunsEndpoint>(client::ListRunsRequest { request })
            .await
    }

    async fn watch_runs(
        &self,
        _cx: &Call,
        request: contract::WatchRunsRequest,
    ) -> author::Result<contract::WatchRunsResponse> {
        self.answer::<client::WatchRunsEndpoint>(client::WatchRunsRequest { request })
            .await
    }

    async fn abort(&self, _cx: &Call, request: contract::AbortRequest) -> author::Result<()> {
        self.answer::<client::AbortEndpoint>(client::AbortRequest { request })
            .await
    }

    async fn signal(
        &self,
        _cx: &Call,
        request: contract::SignalRequest,
    ) -> author::Result<contract::SignalResponse> {
        self.answer::<client::SignalEndpoint>(client::SignalRequest { request })
            .await
    }

    async fn retry(
        &self,
        _cx: &Call,
        request: contract::RetryRequest,
    ) -> author::Result<contract::RetryResponse> {
        self.answer::<client::RetryEndpoint>(client::RetryRequest { request })
            .await
    }

    async fn detach(&self, _cx: &Call, request: contract::DetachRequest) -> author::Result<()> {
        self.answer::<client::DetachEndpoint>(client::DetachRequest { request })
            .await
    }

    async fn session_glance(
        &self,
        _cx: &Call,
        request: contract::SessionGlanceRequest,
    ) -> author::Result<ui::SessionGlance> {
        let host = self.engine()?;
        let clients = daemon_clients()
            .map_err(|message| author::Error::service(error::UNAVAILABLE, message))?;
        self.wait(Box::pin(async move {
            session_glance(&host, clients, &request.session).await
        }))
        .await?
        .map_err(Into::into)
    }

    async fn edit_plan(
        &self,
        _cx: &Call,
        request: contract::EditPlanRequest,
    ) -> author::Result<()> {
        self.answer::<client::EditPlanEndpoint>(client::EditPlanRequest { request })
            .await
    }

    async fn trigger_status(&self, _cx: &Call) -> author::Result<contract::TriggerStatusResponse> {
        self.answer::<client::TriggerStatusEndpoint>(()).await
    }

    async fn emit_trigger_event(
        &self,
        _cx: &Call,
        request: contract::EmitTriggerEventRequest,
    ) -> author::Result<contract::EmitTriggerEventResponse> {
        self.answer::<client::EmitTriggerEventEndpoint>(client::EmitTriggerEventRequest { request })
            .await
    }
}

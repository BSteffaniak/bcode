//! Client-owned, invocation-bound generic plugin service plumbing.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use bcode_plugin_sdk::workspace_access::contract::client::{
    AuthorizeEndpoint, AuthorizeExternalResourceEndpoint, AuthorizeResourceEndpoint,
};
use bcode_plugin_sdk::workspace_access::{
    WorkspaceAccessGrant, WorkspaceResourceGrant, contract as workspace_access, grant_payload,
    read_call,
};
use bcode_plugin_sdk::{
    ServiceBridgeRequest, ServiceBridgeResponse, ServiceCancellation, ServiceOutcome,
};
use bcode_session_models::{ClientId, SessionId};
use bcode_tool::ToolInvocationServiceResolution;

use super::ServerState;
use super::nested_services;
use super::plugin_operations::{PluginServiceOperationResult, PublicPluginError};

#[derive(Debug, Default)]
pub struct InvocationRegistry {
    // Settled IDs remain tombstoned until disconnect: stale cancel cannot select new work.
    clients: BTreeMap<ClientId, BTreeMap<String, Option<ServiceCancellation>>>,
    reserved: BTreeMap<(ClientId, String), tokio::time::Instant>,
}

impl InvocationRegistry {
    fn admit(&mut self, client: ClientId, id: &str) -> Option<ServiceCancellation> {
        let entries = self.clients.entry(client).or_default();
        if entries.len() >= 4096 || entries.contains_key(id) {
            return None;
        }
        let cancellation = ServiceCancellation::default();
        entries.insert(id.into(), Some(cancellation.clone()));
        Some(cancellation)
    }

    fn reserve(&mut self, client: ClientId, id: &str, duration: Duration) -> bool {
        if self.admit(client, id).is_none() {
            return false;
        }
        self.reserved.insert(
            (client, id.to_owned()),
            tokio::time::Instant::now() + duration,
        );
        true
    }

    fn claim(&mut self, client: ClientId, id: &str) -> Option<ServiceCancellation> {
        if self.reserved.remove(&(client, id.to_owned())).is_some() {
            self.clients.get(&client)?.get(id)?.clone()
        } else {
            self.admit(client, id)
        }
    }

    fn cancel(&self, client: ClientId, id: &str) -> bool {
        let Some(Some(cancellation)) = self.clients.get(&client).and_then(|ids| ids.get(id)) else {
            return false;
        };
        cancellation.cancel();
        true
    }

    fn settle(&mut self, client: ClientId, id: &str) {
        if let Some(entry) = self
            .clients
            .get_mut(&client)
            .and_then(|ids| ids.get_mut(id))
        {
            *entry = None;
        }
    }

    fn disconnect(&mut self, client: ClientId) {
        self.reserved.retain(|(owner, _), _| *owner != client);
        if let Some(entries) = self.clients.remove(&client) {
            for cancellation in entries.into_values().flatten() {
                cancellation.cancel();
            }
        }
    }
}

pub fn reserve(
    state: &ServerState,
    client: ClientId,
    context: &bcode_ipc::PluginServiceContext,
) -> bool {
    valid_lifetime(context)
        && state
            .contextual_plugin_invocations
            .lock()
            .is_ok_and(|mut registry| {
                registry.reserve(
                    client,
                    &context.invocation_id,
                    Duration::from_millis(context.deadline_ms),
                )
            })
}

pub fn cancel(state: &ServerState, client: ClientId, id: &str) -> bool {
    state
        .contextual_plugin_invocations
        .lock()
        .is_ok_and(|registry| registry.cancel(client, id))
}

pub fn disconnect(state: &ServerState, client: ClientId) {
    if let Ok(mut registry) = state.contextual_plugin_invocations.lock() {
        registry.disconnect(client);
    }
}

struct Registration<'a> {
    state: &'a ServerState,
    client: ClientId,
    id: String,
    cancellation: ServiceCancellation,
}

impl Drop for Registration<'_> {
    fn drop(&mut self) {
        self.cancellation.cancel();
        if let Ok(mut registry) = self.state.contextual_plugin_invocations.lock() {
            registry.settle(self.client, &self.id);
        }
    }
}

fn rejected_stage(stage: &'static str) -> PublicPluginError {
    tracing::warn!(stage, "plugin invocation context rejected");
    rejected()
}

const fn rejected() -> PublicPluginError {
    PublicPluginError {
        code: "plugin_context_denied",
        message: "plugin invocation context or workspace access denied",
    }
}

fn valid_lifetime(context: &bcode_ipc::PluginServiceContext) -> bool {
    !context.invocation_id.is_empty()
        && context.invocation_id.len() <= 256
        && !context.invocation_id.chars().any(char::is_control)
        && (1..=900_000).contains(&context.deadline_ms)
}

async fn canonical_directory(path: &Path) -> Result<PathBuf, PublicPluginError> {
    if !path.is_absolute() {
        return Err(rejected());
    }
    let path = tokio::fs::canonicalize(path)
        .await
        .map_err(|_| rejected())?;
    if !tokio::fs::metadata(&path)
        .await
        .map_err(|_| rejected())?
        .is_dir()
    {
        return Err(rejected());
    }
    Ok(path)
}

/// Why a directory cannot serve as an invocation's canonical workspace.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DirectoryProblem {
    /// The recorded path is not absolute.
    NotAbsolute,
    /// Nothing exists at the path.
    Missing,
    /// The path exists but is not a directory.
    NotDirectory,
    /// The path could not be resolved, for example for lack of permission.
    Unresolvable,
}

async fn resolve_directory(path: &Path) -> Result<PathBuf, DirectoryProblem> {
    if !path.is_absolute() {
        return Err(DirectoryProblem::NotAbsolute);
    }
    let path = tokio::fs::canonicalize(path)
        .await
        .map_err(|error| match error.kind() {
            std::io::ErrorKind::NotFound => DirectoryProblem::Missing,
            std::io::ErrorKind::NotADirectory => DirectoryProblem::NotDirectory,
            _ => DirectoryProblem::Unresolvable,
        })?;
    match tokio::fs::metadata(&path).await {
        Ok(metadata) if metadata.is_dir() => Ok(path),
        Ok(_) => Err(DirectoryProblem::NotDirectory),
        Err(_) => Err(DirectoryProblem::Unresolvable),
    }
}

/// The directory an invocation acts in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvocationRoot {
    /// The canonical workspace, or the substitute for a command that declared it needs none.
    pub path: PathBuf,
    /// Whether `path` is the canonical workspace. A substitute grants no workspace access.
    pub workspace: bool,
}

/// Why an invocation has no directory to act in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InvocationRootUnavailable {
    /// The invoking session does not exist.
    SessionNotFound(SessionId),
    /// The invoking session's working directory could not be read.
    SessionUnreadable(SessionId),
    /// The invoking session's working directory cannot be used.
    SessionDirectory {
        /// The directory the session records.
        path: PathBuf,
        /// Why it cannot be used.
        problem: DirectoryProblem,
    },
    /// The client reported no working directory and no session is active.
    NoClientDirectory,
    /// The client's working directory cannot be used and no session is active.
    ClientDirectory {
        /// The directory the client reported.
        path: PathBuf,
        /// Why it cannot be used.
        problem: DirectoryProblem,
    },
    /// The directory the invocation asks for cannot be used.
    RequestedDirectory {
        /// The directory the invocation asks for.
        path: PathBuf,
        /// Why it cannot be used.
        problem: DirectoryProblem,
    },
    /// The invocation asks for a directory that is not the client's own.
    RequestedDirectoryNotAllowed {
        /// The directory the invocation asks for.
        path: PathBuf,
        /// The directory the client reported.
        client: PathBuf,
    },
}

/// Check that `requested`, the directory an invocation without a session asks for, is the
/// client's own. It selects nothing: [`resolve_invocation_root`] still takes the directory
/// from the host's record of the client.
///
/// # Errors
///
/// * [`InvocationRootUnavailable::NoClientDirectory`] when the client reported none.
/// * `RequestedDirectory` when `requested` does not resolve to a directory.
/// * `RequestedDirectoryNotAllowed` when it is another directory than the client's.
pub async fn check_requested_directory(
    client_directory: Option<&Path>,
    requested: &Path,
) -> Result<(), InvocationRootUnavailable> {
    let client = client_directory.ok_or(InvocationRootUnavailable::NoClientDirectory)?;
    // Whether the client's own directory exists is for the caller to judge: a command that
    // needs no workspace runs without it.
    if requested == client {
        return Ok(());
    }
    let resolved = resolve_directory(requested).await.map_err(|problem| {
        InvocationRootUnavailable::RequestedDirectory {
            path: requested.to_path_buf(),
            problem,
        }
    })?;
    if resolve_directory(client).await.ok().as_ref() == Some(&resolved) {
        Ok(())
    } else {
        Err(InvocationRootUnavailable::RequestedDirectoryNotAllowed {
            path: requested.to_path_buf(),
            client: client.to_path_buf(),
        })
    }
}

/// Resolve the directory a command, or any other contextual invocation, acts in.
///
/// The workspace is the session's recorded working directory, or without a session the
/// client's verified launch directory; both are host records, never payload claims. A
/// command that declared it needs no workspace still runs when that directory cannot be
/// resolved: it receives the client's launch directory when that resolves, otherwise the
/// recorded path itself, unresolved, so that any filesystem use fails rather than acting in
/// an unrelated directory. Either way the substitute is marked as not the workspace, and the
/// invocation is granted no workspace access.
///
/// # Errors
///
/// * [`InvocationRootUnavailable::SessionNotFound`] or `SessionUnreadable` when the session's
///   recorded working directory cannot be read, whatever the requirement.
/// * [`InvocationRootUnavailable::NoClientDirectory`] without a session when the client
///   reported no working directory.
/// * `SessionDirectory` or `ClientDirectory` when the workspace is required but does not
///   resolve to a directory, or when no substitute exists.
pub async fn resolve_invocation_root(
    state: &ServerState,
    client_directory: Option<&Path>,
    session: Option<SessionId>,
    requirement: bcode_command::CommandWorkspaceRequirement,
) -> Result<InvocationRoot, InvocationRootUnavailable> {
    let recorded = if let Some(session) = session {
        state
            .sessions
            .session_working_directory(session)
            .await
            .map_err(|error| match error {
                bcode_session::SessionError::NotFound(_) => {
                    InvocationRootUnavailable::SessionNotFound(session)
                }
                _ => InvocationRootUnavailable::SessionUnreadable(session),
            })?
    } else {
        client_directory
            .ok_or(InvocationRootUnavailable::NoClientDirectory)?
            .to_path_buf()
    };
    let problem = match resolve_directory(&recorded).await {
        Ok(path) => {
            return Ok(InvocationRoot {
                path,
                workspace: true,
            });
        }
        Err(problem) => problem,
    };
    let unavailable = |path: PathBuf| {
        if session.is_some() {
            InvocationRootUnavailable::SessionDirectory { path, problem }
        } else {
            InvocationRootUnavailable::ClientDirectory { path, problem }
        }
    };
    if requirement.is_required() {
        return Err(unavailable(recorded));
    }
    if session.is_some()
        && let Some(directory) = client_directory
        && let Ok(path) = resolve_directory(directory).await
    {
        return Ok(InvocationRoot {
            path,
            workspace: false,
        });
    }
    if recorded.is_absolute() {
        return Ok(InvocationRoot {
            path: recorded,
            workspace: false,
        });
    }
    Err(unavailable(recorded))
}

struct BoundContext {
    id: String,
    root: PathBuf,
    /// Whether `root` is the canonical workspace rather than a workspace-free command's
    /// substitute; only the workspace may be granted.
    workspace: bool,
    session: Option<SessionId>,
    config: bcode_config::BcodeConfig,
    agent: String,
    scope: bcode_plugin::PluginInvocationScope,
}

/// Ask the agent policy whether a read-only bridge evaluation may run.
async fn evaluate_read_only(
    state: &ServerState,
    evaluation: bcode_agent_profile::EvaluateToolCallRequest,
) -> Result<
    bcode_agent_profile::contract::EvaluateToolCallResponse,
    bcode_plugin::PluginServiceCallError,
> {
    super::call_agent_profile::<bcode_agent_profile::contract::client::EvaluateToolCallEndpoint>(
        state,
        bcode_agent_profile::wire::evaluate_tool_call_request(evaluation),
    )
    .await
}

async fn validated_agent(
    state: &ServerState,
    config: &bcode_config::BcodeConfig,
    hint: Option<&str>,
) -> Result<String, PublicPluginError> {
    if state
        .plugins
        .registry()
        .service_registry()
        .unique_provider(bcode_agent_profile::contract::INTERFACE_ID_STR)
        .is_err()
    {
        return Err(rejected_stage("agent_provider_or_identity"));
    }
    let request = super::AgentListRequest {
        effective_config_toml: Some(
            bcode_config::encode_effective_config(config)
                .map_err(|_| rejected_stage("agent_catalog_or_config"))?,
        ),
    };
    let profiles =
        super::call_agent_profile::<bcode_agent_profile::contract::client::ListAgentsEndpoint>(
            state,
            bcode_agent_profile::contract::client::ListAgentsRequest { request },
        )
        .await
        .map_err(|_| rejected_stage("agent_catalog_or_config"))?
        .agents;
    let id = hint.map_or_else(|| super::default_agent_id(&profiles), str::to_owned);
    if profiles.iter().filter(|profile| profile.id == id).count() != 1 {
        return Err(rejected_stage("agent_provider_or_identity"));
    }
    Ok(id)
}

async fn bind(
    state: &ServerState,
    client: ClientId,
    context: &bcode_ipc::PluginServiceContext,
    requirement: bcode_command::CommandWorkspaceRequirement,
) -> Result<BoundContext, PublicPluginError> {
    let runtime = state
        .client_runtime_context(client)
        .await
        .ok_or_else(|| rejected_stage("caller_runtime_or_workspace_missing"))?;
    let session = context
        .workspace
        .session_id
        .as_deref()
        .map(str::parse::<SessionId>)
        .transpose()
        .map_err(|_| rejected_stage("effective_config_decode"))?;
    let (root, config, agent, scope) = if let Some(session) = session {
        if state.attached_client_sessions.lock().await.get(&client) != Some(&session)
            || !state.sessions.session_is_owned(session).await
        {
            return Err(rejected_stage("canonical_workspace_mismatch"));
        }
        let root = resolve_invocation_root(
            state,
            runtime.working_directory.as_deref(),
            Some(session),
            requirement,
        )
        .await
        .map_err(|_| rejected_stage("canonical_workspace_unavailable"))?;
        // A hint can agree only with a canonical workspace.
        if let Some(hint) = &context.workspace.launch_root
            && (!root.workspace || canonical_directory(hint).await? != root.path)
        {
            return Err(rejected_stage("canonical_workspace_mismatch"));
        }
        let config = state.session_config(session).await;
        let selected = super::session_agent_selection(state, session).await;
        if context
            .agent_id
            .as_ref()
            .is_some_and(|hint| hint != &selected)
        {
            return Err(rejected_stage("canonical_workspace_mismatch"));
        }
        let agent = validated_agent(state, &config, Some(&selected)).await?;
        (
            root,
            config,
            agent,
            bcode_plugin::PluginInvocationScope::session(session.to_string())
                .with_client_id(client.to_string()),
        )
    } else {
        let launch = context
            .workspace
            .launch_root
            .as_ref()
            .ok_or_else(|| rejected_stage("caller_runtime_or_workspace_missing"))?;
        let root = resolve_invocation_root(
            state,
            runtime.working_directory.as_deref(),
            None,
            requirement,
        )
        .await
        .map_err(|_| rejected_stage("caller_runtime_or_workspace_missing"))?;
        // The hint names the client's own directory: canonically when it resolves, otherwise
        // exactly as the client recorded it.
        let agrees = if root.workspace {
            canonical_directory(launch).await? == root.path
        } else {
            launch == &root.path
        };
        if !agrees {
            return Err(rejected_stage("canonical_workspace_mismatch"));
        }
        let config = runtime
            .effective_config_toml
            .as_deref()
            .map(|text| bcode_config::decode_effective_config(text))
            .transpose()
            .map_err(|_| rejected_stage("effective_config_decode"))?
            .unwrap_or_else(|| state.startup_config.clone());
        let agent = validated_agent(state, &config, context.agent_id.as_deref()).await?;
        (
            root,
            config,
            agent,
            bcode_plugin::PluginInvocationScope::Global,
        )
    };
    Ok(BoundContext {
        id: context.invocation_id.clone(),
        root: root.path,
        workspace: root.workspace,
        session,
        config,
        agent,
        scope,
    })
}

#[allow(clippy::too_many_arguments)]
fn decode_command_payload(
    payload: &[u8],
) -> Result<bcode_command::InvokeCommandRequest, PublicPluginError> {
    let command = bcode_plugin_sdk::decode_endpoint_request_payload::<
        bcode_command::contract::client::InvokeEndpoint,
    >(payload)
    .map_err(|_| rejected())?
    .request;
    if command.command_id.is_empty()
        || command.command_id.len() > 256
        || command.command_id.chars().any(char::is_control)
        || command.args.len() > 1024
    {
        return Err(rejected());
    }
    // Only the gate attaches the caller's model selection; a payload cannot supply one.
    if command
        .context
        .as_ref()
        .is_some_and(|context| context.caller_execution.is_some())
    {
        return Err(rejected());
    }
    Ok(command)
}

fn canonical_command_payload(
    mut command: bcode_command::InvokeCommandRequest,
    bound: &BoundContext,
    caller_execution: Option<&bcode_command::CallerExecution>,
) -> Result<Vec<u8>, PublicPluginError> {
    if command
        .context
        .as_ref()
        .and_then(bcode_command::CommandInvocationContext::session)
        != bound.session
    {
        return Err(rejected());
    }
    command.context = Some(
        bcode_command::CommandInvocationContext::new(bound.session, &bound.root)
            .with_caller_execution(caller_execution),
    );
    let payload = bcode_plugin_sdk::endpoint_request_payload::<
        bcode_command::contract::client::InvokeEndpoint,
    >(&bcode_command::contract::client::InvokeRequest { request: command })
    .map_err(|_| rejected())?;
    if payload.len() > 256 * 1024 {
        return Err(rejected());
    }
    Ok(payload)
}

fn admitted_command(
    state: &ServerState,
    plugin: &str,
    interface: &str,
    operation: &str,
    payload: &[u8],
) -> Result<Option<bcode_command::InvokeCommandRequest>, PublicPluginError> {
    let registry = state.plugins.registry();
    if bcode_command::is_command_invocation(interface, operation) {
        let command = decode_command_payload(payload)?;
        let service_declared = declared_route(state, plugin, interface, operation);
        let legacy_declared = state
            .plugins
            .command_contributions()
            .iter()
            .any(|owned| owned.plugin_id == plugin && owned.command.id == command.command_id);
        let registered_declared = [
            bcode_command::CommandSurface::Palette,
            bcode_command::CommandSurface::Slash,
        ]
        .iter()
        .flat_map(|surface| state.plugins.registered_command_contributions(surface))
        .any(|contribution| {
            matches!(contribution.action,
                bcode_command::CommandAction::Plugin { plugin_id, command_id }
                if plugin_id == plugin && command_id == command.command_id)
        });
        if !service_declared {
            tracing::warn!(
                plugin_id = plugin,
                interface_id = interface,
                operation,
                stage = "command_route_declaration",
                "command invocation rejected"
            );
            return Err(PublicPluginError {
                code: "plugin_command_route_unavailable",
                message: "plugin command service must explicitly declare the invoke operation; check the plugin manifest",
            });
        }
        if !(legacy_declared || registered_declared) {
            return Err(rejected_stage("command_not_registered"));
        }
        Ok(Some(command))
    } else {
        if operation != bcode_plugin_sdk::composer::contract::OP_SEARCH.as_str() {
            return Err(rejected());
        }
        let request =
            bcode_plugin_sdk::composer::decode_composer_search(payload).ok_or_else(rejected)?;
        let contributions: Vec<_> = registry
            .composer_contributions()
            .into_iter()
            .filter(|owned| {
                owned.plugin_id == plugin && owned.contribution.service_interface_id == interface
            })
            .map(|owned| owned.contribution)
            .collect();
        request
            .validate_for_contributions(&contributions)
            .map_err(|_| rejected())?;
        Ok(None)
    }
}

/// Invoke with one validated client context; nested providers inherit its bridge.
pub async fn invoke(
    state: &ServerState,
    client: ClientId,
    context: bcode_ipc::PluginServiceContext,
    plugin: String,
    interface: String,
    operation: String,
    payload: Vec<u8>,
) -> Result<PluginServiceOperationResult, PublicPluginError> {
    if !valid_lifetime(&context) || payload.len() > 256 * 1024 {
        return Err(rejected_stage("lifetime_or_payload_bound"));
    }
    let command = admitted_command(state, &plugin, &interface, &operation, &payload)?;
    let (cancellation, deadline) = {
        let mut registry = state
            .contextual_plugin_invocations
            .lock()
            .map_err(|_| rejected())?;
        let deadline = registry
            .reserved
            .get(&(client, context.invocation_id.clone()))
            .copied()
            .unwrap_or_else(|| {
                tokio::time::Instant::now() + Duration::from_millis(context.deadline_ms)
            });
        let cancellation = registry
            .claim(client, &context.invocation_id)
            .ok_or_else(|| rejected_stage("invocation_receipt_claim"))?;
        drop(registry);
        (cancellation, deadline)
    };
    let registration = Registration {
        state,
        client,
        id: context.invocation_id.clone(),
        cancellation,
    };
    let work = async {
        // Only a command that declared it needs no workspace may run without one.
        let requirement = command.as_ref().map_or_else(
            bcode_command::CommandWorkspaceRequirement::default,
            |command| {
                crate::command_application::workspace_requirement(
                    state,
                    &plugin,
                    &command.command_id,
                )
            },
        );
        let bound = bind(state, client, &context, requirement)
            .await
            .inspect_err(|_| {
                tracing::warn!(
                    plugin_id = plugin,
                    interface_id = interface,
                    operation,
                    stage = "caller_context",
                    "plugin invocation rejected"
                );
            })?;
        if !route_policy_allows(&bound, &plugin, &interface, &operation) {
            tracing::warn!(
                plugin_id = plugin,
                interface_id = interface,
                operation,
                stage = "route_policy",
                "plugin invocation rejected"
            );
            return Err(rejected());
        }
        let payload = if let Some(command) = command {
            // Only commands that declared they act with their caller's model selection pay
            // for capturing it, and only the authenticated caller's own selection is used.
            let caller_execution = if crate::command_application::wants_caller_execution(
                state,
                &plugin,
                &command.command_id,
            ) {
                Box::pin(crate::caller_execution(state, client, bound.session)).await
            } else {
                None
            };
            canonical_command_payload(command, &bound, caller_execution.as_ref())?
        } else {
            payload
        };
        let response = route(state, &bound, &plugin, interface, operation, payload, 0).await?;
        if response.payload.len() > 2 * 1024 * 1024 {
            return Err(rejected());
        }
        Ok(PluginServiceOperationResult {
            payload: response.payload,
            error: response.error.map(|error| {
                super::plugin_operations::PluginServiceOperationError {
                    code: error.code,
                    message: error.message,
                }
            }),
        })
    };
    let result = tokio::select! {
        biased;
        () = wait_cancel(&registration.cancellation) => Err(PublicPluginError { code: "plugin_cancelled", message: "plugin invocation cancelled" }),
        result = tokio::time::timeout_at(deadline, work) =>
            result.unwrap_or(Err(PublicPluginError { code: "plugin_deadline", message: "plugin invocation deadline exceeded" })),
    };
    // Settle and cancel only after authorization/execution or its terminal fence.
    drop(registration);
    result
}

async fn wait_cancel(cancellation: &ServiceCancellation) {
    while !cancellation.is_cancelled() {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

fn bound_identity(id: &str, bound: &str) -> bool {
    id.is_empty() || id == bound
}

fn command_application_request_allowed(
    command_id: Option<&str>,
    bound_id: &str,
    request: &bcode_tool::ToolInvocationServiceRequest,
) -> bool {
    command_id.is_some_and(|command_id| {
        request.invocation_id == command_id
            || request.invocation_id == bound_id
            || (request.interface_id != bcode_plugin_sdk::managed_session::INTERFACE_ID_STR
                && bound_identity(&request.invocation_id, bound_id))
    }) && request.route_id.is_none()
        && (request.interface_id == bcode_plugin_sdk::milestones::contract::INTERFACE_ID_STR
            || request.interface_id == bcode_plugin_sdk::managed_session::INTERFACE_ID_STR)
}

fn route<'a>(
    state: &'a ServerState,
    bound: &'a BoundContext,
    plugin: &'a str,
    interface: String,
    operation: String,
    payload: Vec<u8>,
    depth: usize,
) -> std::pin::Pin<
    Box<
        dyn std::future::Future<Output = Result<bcode_plugin::ServiceResponse, PublicPluginError>>
            + Send
            + 'a,
    >,
> {
    Box::pin(async move {
        if depth >= 8 {
            return Err(rejected());
        }
        let command_id = (depth == 0
            && bcode_command::is_command_invocation(&interface, &operation))
        .then(|| {
            bcode_plugin_sdk::decode_endpoint_request_payload::<
                bcode_command::contract::client::InvokeEndpoint,
            >(&payload)
            .ok()
        })
        .flatten()
        .map(|request| request.request.command_id);
        let _model_owner_guard = super::plugin_operations::ModelOwnerGuard {
            host: std::sync::Arc::clone(&state.model_host),
            owner: command_id
                .as_ref()
                .map(|_| (plugin.to_owned(), bound.id.clone())),
        };
        let (bridge, mut requests) = super::server_plugin_bridge();
        let (bridge, service_calls) = nested_services::serving(bridge);
        // Only the admitted top-level command has a session. Nested providers and composers
        // cannot inherit it.
        let is_command = command_id.is_some();
        let mut answering = nested_services::Answering::new(service_calls, |asked| {
            Box::pin(async move {
                if is_command {
                    nested_services::answer_command(state, bound.session, asked).await;
                } else {
                    asked.answer(async { ServiceOutcome::Unsupported }).await;
                }
            }) as futures::future::BoxFuture<'_, ()>
        });
        let invocation = state.plugins.invoke_service_with_bridge_scoped(
            plugin,
            interface,
            operation,
            payload,
            bound.scope.clone(),
            Some(bridge),
        );
        tokio::pin!(invocation);
        loop {
            tokio::select! {
                result = &mut invocation => {
                    answering.finish().await;
                    return result.map_err(|error| super::plugin_operations::normalize_error(&error));
                }
                () = answering.run() => {}
                Some(call) = requests.recv() => {
                    let result = match call.request {
                        ServiceBridgeRequest::InvokeService(mut request)
                            if depth == 0 && command_id.is_some()
                                && request.interface_id == bcode_model::host_operation::contract::INTERFACE_ID_STR
                                && request.route_id.is_none()
                                && (request.invocation_id == bound.id || command_id.as_deref() == Some(request.invocation_id.as_str())) => {
                            // Command clients retain their semantic correlation ID; execution,
                            // idempotency and cancellation are fenced by this unique receipt.
                            request.invocation_id.clone_from(&bound.id);
                            if call.cancellation.is_cancelled() { ToolInvocationServiceResolution::Cancelled }
                            else { state.model_host.clone().dispatch(plugin, request).await }
                        }
                        ServiceBridgeRequest::InvokeService(mut request)
                            if command_application_request_allowed(command_id.as_deref(), &bound.id, &request) => {
                            // Only the admitted top-level command receives the existing session
                            // application bridge. Nested providers and composers cannot inherit it.
                            request.invocation_id.clone_from(&bound.id);
                            match super::resolve_authenticated_command_plugin_bridge_request(
                                state,
                                bound.session,
                                plugin,
                                &bound.id,
                                ServiceBridgeRequest::InvokeService(request),
                                &call.cancellation,
                            ).await {
                                Ok(ServiceBridgeResponse::Service(result)) => result,
                                _ => denied(),
                            }
                        }
                        ServiceBridgeRequest::InvokeService(request)
                            if bound_identity(&request.invocation_id, &bound.id) && request.route_id.is_none() => {
                            if request.interface_id == workspace_access::INTERFACE_ID_STR {
                                if request.operation == workspace_access::OP_AUTHORIZE.as_str() {
                                    authorize_workspace(state, bound, request.payload).await
                                } else if request.operation == workspace_access::OP_AUTHORIZE_RESOURCE.as_str() {
                                    authorize_resource(state, bound, request.payload).await
                                } else if request.operation == workspace_access::OP_AUTHORIZE_EXTERNAL_RESOURCE.as_str() {
                                    authorize_external_resource(state, bound, request.payload).await
                                } else { ToolInvocationServiceResolution::Unsupported }
                            } else {
                                route_nested(state, bound, request, depth + 1).await
                            }
                        }
                        ServiceBridgeRequest::InvokeService(_) => denied(),
                    };
                    let _sent = call.response.send(Ok(ServiceBridgeResponse::Service(result)));
                }
            }
        }
    })
}

fn denied() -> ToolInvocationServiceResolution {
    ToolInvocationServiceResolution::Failed {
        code: "workspace_access_denied".into(),
        message: "invocation workspace discovery denied".into(),
    }
}

fn declared_route(state: &ServerState, plugin: &str, interface: &str, operation: &str) -> bool {
    state
        .plugins
        .registry()
        .manifests()
        .get(plugin)
        .is_some_and(|manifest| {
            let services: Vec<_> = manifest
                .services
                .iter()
                .filter(|service| service.interface_id == interface)
                .collect();
            services.len() == 1 && services[0].permits_invocation(operation)
        })
}

fn route_policy_key(plugin: &str, interface: &str, operation: &str) -> String {
    format!("plugin.service.{plugin}.{interface}.{operation}")
}

fn route_policy_allows(
    bound: &BoundContext,
    plugin: &str,
    interface: &str,
    operation: &str,
) -> bool {
    let key = route_policy_key(plugin, interface, operation);
    // Manifest opt-in grants routing only. Explicit generic agent disables/asks/denies
    // win; no tool execution, exchanges or artifact writes exist on this bridge.
    let agent = bound
        .config
        .agent
        .get(&bound.agent)
        .or_else(|| bound.config.agent.get("build"));
    agent.is_none_or(|agent| {
        agent.tools.get(&key) != Some(&false)
            && agent
                .permission
                .tools
                .get(&key)
                .or_else(|| agent.permission.tools.get("*"))
                .is_none_or(|action| {
                    serde_json::to_value(action).ok() == Some(serde_json::json!("allow"))
                })
    })
}

async fn route_nested(
    state: &ServerState,
    bound: &BoundContext,
    request: bcode_tool::ToolInvocationServiceRequest,
    depth: usize,
) -> ToolInvocationServiceResolution {
    // Only registered plugin service providers participate. Application-only host routes
    // (derivation, inference, etc.) are deliberately not granted here.
    let Ok(plugin) = state
        .plugins
        .registry()
        .service_registry()
        .unique_provider(&request.interface_id)
    else {
        return ToolInvocationServiceResolution::Unsupported;
    };
    if !declared_route(state, plugin, &request.interface_id, &request.operation)
        || !route_policy_allows(bound, plugin, &request.interface_id, &request.operation)
    {
        return denied();
    }
    let Ok(payload) = serde_json::to_vec(&request.payload) else {
        return denied();
    };
    if payload.len() > 256 * 1024 {
        return denied();
    }
    // A JSON request to a generated contract crosses as its checked frame, through the
    // schema the provider declares; its response is read back as JSON.
    let Ok(mut json_call) =
        state
            .plugins
            .prepare_json_call(plugin, &request.interface_id, &request.operation, payload)
    else {
        return denied();
    };
    let payload = json_call.take_payload();
    match route(
        state,
        bound,
        plugin,
        request.interface_id,
        request.operation,
        payload,
        depth,
    )
    .await
    .map(|response| json_call.finish(response))
    {
        Ok(response) if response.error.is_none() => serde_json::from_slice(&response.payload)
            .map_or_else(
                |_| denied(),
                |payload| ToolInvocationServiceResolution::Responded { payload },
            ),
        _ => denied(),
    }
}

/// Authorize one exact workspace resource read, never discovery or attachment.
/// The plugin must still confine its opened descriptor and bound any content read.
async fn authorize_resource(
    state: &ServerState,
    bound: &BoundContext,
    payload: serde_json::Value,
) -> ToolInvocationServiceResolution {
    let Some(request) = read_call::<AuthorizeResourceEndpoint>(payload) else {
        return denied();
    };
    if !request.is_normalized() {
        return denied();
    }
    let requested = bound.root.join(&request.path);
    authorize_resource_path(state, bound, requested, bound.root.clone(), request.path).await
}

async fn authorize_external_resource(
    state: &ServerState,
    bound: &BoundContext,
    payload: serde_json::Value,
) -> ToolInvocationServiceResolution {
    let Some(request) = read_call::<AuthorizeExternalResourceEndpoint>(payload) else {
        return denied();
    };
    if !request.is_normalized() {
        return denied();
    }
    let Some(parent) = request.path.parent() else {
        return denied();
    };
    let Some(name) = request.path.file_name().and_then(|name| name.to_str()) else {
        return denied();
    };
    let root = parent.to_path_buf();
    let name = name.to_owned();
    authorize_resource_path(state, bound, request.path, root, name).await
}

async fn authorize_resource_path(
    state: &ServerState,
    bound: &BoundContext,
    requested: std::path::PathBuf,
    authorized_root: std::path::PathBuf,
    relative_path: String,
) -> ToolInvocationServiceResolution {
    // A workspace-free command's substitute directory is not a workspace, and its policy
    // context is not one either, so nothing in or around it is granted.
    if !bound.workspace {
        return denied();
    }
    let Ok(path) = tokio::fs::canonicalize(&requested).await else {
        return denied();
    };
    // Do not broaden a request for one lexical resource into a symlink target.
    if path != requested || !path.starts_with(&authorized_root) {
        return denied();
    }
    if !tokio::fs::metadata(&path)
        .await
        .is_ok_and(|metadata| metadata.is_file())
    {
        return denied();
    }
    let evaluation = bcode_agent_profile::EvaluateToolCallRequest {
        client_profile: None,
        claimed: false,
        session_id: bound.session.unwrap_or_default(),
        agent_id: bound.agent.clone(),
        tool_name: "filesystem.read".into(),
        operation: bcode_agent_profile::ToolPolicyOperation::Read {
            paths: vec![path.to_string_lossy().into_owned()],
        },
        aliases: vec!["filesystem.read".into(), "read".into()],
        requires_permission: false,
        policy_profile: None,
        cwd: Some(bound.root.to_string_lossy().into_owned()),
        effective_config_toml: match bcode_config::encode_effective_config(&bound.config) {
            Ok(config) => Some(Box::new(config)),
            Err(_) => return denied(),
        },
    };
    let decision = evaluate_read_only(state, evaluation.clone()).await;
    if !decision.is_ok_and(|decision| decision.decision == super::AgentDecision::Allow) {
        return denied();
    }
    if let Some(session) = bound.session {
        let metadata = super::ToolPolicyAuthorizationMetadata {
            requires_permission: false,
            aliases: evaluation.aliases,
            compatibility_aliases: Vec::new(),
            capabilities: Vec::new(),
            permission_category: Some("read".into()),
            operation: evaluation.operation,
            summary: None,
        };
        if !matches!(
            super::evaluate_active_skill_tool_policy_with_metadata(
                state,
                session,
                "filesystem.read",
                &metadata
            )
            .await,
            super::SkillToolPolicyOutcome::NoOpinion
                | super::SkillToolPolicyOutcome::Allow { .. }
                | super::SkillToolPolicyOutcome::Warn { .. }
        ) {
            return denied();
        }
    }
    let grant = WorkspaceResourceGrant {
        workspace_root: authorized_root,
        path: relative_path,
    };
    // Both resource operations answer the same generated grant.
    grant_payload::<AuthorizeResourceEndpoint>(grant).map_or_else(denied, |payload| {
        ToolInvocationServiceResolution::Responded { payload }
    })
}

async fn recursive_skills_unrestricted(state: &ServerState, session: SessionId) -> bool {
    super::session_skills::active_skills(state, session)
        .await
        .is_ok_and(|skills| {
            skills.iter().all(|skill| {
                skill.definition.as_ref().is_ok_and(|definition| {
                    skill_has_no_resource_restrictions(&definition.manifest.permission_policy)
                })
            })
        })
}

fn skill_has_no_resource_restrictions(policy: &bcode_skill_models::SkillPermissionPolicy) -> bool {
    policy.mode == bcode_skill_models::SkillPermissionMode::Disabled
        || (policy.mode == bcode_skill_models::SkillPermissionMode::Inherit
            && policy.tools.is_empty()
            && policy.categories.is_empty())
}

async fn authorize_workspace(
    state: &ServerState,
    bound: &BoundContext,
    payload: serde_json::Value,
) -> ToolInvocationServiceResolution {
    // A workspace-free command's substitute directory is not a workspace.
    if !bound.workspace {
        return denied();
    }
    let Some(request) = read_call::<AuthorizeEndpoint>(payload) else {
        return denied();
    };
    if !request.is_normalized() {
        return denied();
    }
    let Ok(path) = canonical_directory(&bound.root.join(&request.directory)).await else {
        return denied();
    };
    if !path.starts_with(&bound.root) {
        return denied();
    }
    // A root-only policy decision cannot certify arbitrary descendant paths. Until
    // restrictions can be represented as literal exclusions, reject configured read
    // rules other than unconditional allows rather than overlooking denied children.
    let effective = bound
        .config
        .agent
        .get(&bound.agent)
        .or_else(|| bound.config.agent.get("build"));
    if effective.is_some_and(|agent| {
        agent
            .permission
            .read
            .values()
            .any(|action| serde_json::to_value(action).ok() != Some(serde_json::json!("allow")))
    }) {
        return denied();
    }
    let evaluation = bcode_agent_profile::EvaluateToolCallRequest {
        client_profile: None,
        claimed: false,
        session_id: bound.session.unwrap_or_default(),
        agent_id: bound.agent.clone(),
        tool_name: "filesystem.list".into(),
        operation: bcode_agent_profile::ToolPolicyOperation::Read {
            paths: vec![path.to_string_lossy().into_owned()],
        },
        aliases: vec!["filesystem.list".into(), "ls".into(), "read".into()],
        requires_permission: false,
        policy_profile: None,
        cwd: Some(bound.root.to_string_lossy().into_owned()),
        effective_config_toml: match bcode_config::encode_effective_config(&bound.config) {
            Ok(config) => Some(Box::new(config)),
            Err(_) => return denied(),
        },
    };
    let decision = evaluate_read_only(state, evaluation.clone()).await;
    if !decision.is_ok_and(|decision| decision.decision == super::AgentDecision::Allow) {
        return denied();
    }
    if let Some(session) = bound.session {
        // Skill path rules may constrain descendants independently of the requested
        // root. Do not certify recursive enumeration from a root-only evaluation.
        if request.recursive && !recursive_skills_unrestricted(state, session).await {
            return denied();
        }
        let metadata = super::ToolPolicyAuthorizationMetadata {
            requires_permission: false,
            aliases: evaluation.aliases,
            compatibility_aliases: Vec::new(),
            capabilities: Vec::new(),
            permission_category: Some("read".into()),
            operation: evaluation.operation,
            summary: None,
        };
        if !matches!(
            super::evaluate_active_skill_tool_policy_with_metadata(
                state,
                session,
                "filesystem.list",
                &metadata
            )
            .await,
            super::SkillToolPolicyOutcome::NoOpinion
                | super::SkillToolPolicyOutcome::Allow { .. }
                | super::SkillToolPolicyOutcome::Warn { .. }
        ) {
            return denied();
        }
    }
    let grant = WorkspaceAccessGrant {
        workspace_root: bound.root.clone(),
        excluded_prefixes: Vec::new(),
    };
    grant_payload::<AuthorizeEndpoint>(grant).map_or_else(denied, |payload| {
        ToolInvocationServiceResolution::Responded { payload }
    })
}

#[cfg(test)]
pub mod tests {
    use bcode_plugin_sdk::workspace_access::read_grant;

    /// A workspace-access request frame carrying `request`.
    fn frame(request: serde_json::Value) -> serde_json::Value {
        serde_json::Value::Object(serde_json::Map::from_iter([(
            "request".to_owned(),
            request,
        )]))
    }
    use std::future::Future;
    use std::sync::Arc;

    use super::*;
    use bcode_plugin_sdk::{activation, composer};
    use bmux_plugin_sdk::author::{self, Call, Declarations, Plugin};

    #[test]
    fn command_payload_is_typed_and_rejects_unknown_or_invalid_input() {
        for request in [
            serde_json::json!({"command_id":"ok","unexpected":true}),
            serde_json::json!({"command_id":""}),
            serde_json::json!({"command_id":"bad\nroute"}),
            serde_json::json!({"command_id":"ok","args":{"n":42}}),
            serde_json::json!({"command_id":"ok","context":{"working_directory":"/","authority":true}}),
            serde_json::json!({"operation":"arbitrary","payload":[]}),
        ] {
            assert!(decode_command_payload(&command_frame(&request)).is_err());
        }
        assert!(decode_command_payload(br#"{"command_id":"declared"}"#).is_err());
        let command = decode_command_payload(
            &bcode_plugin_sdk::command_service::invoke_payload(
                bcode_command::InvokeCommandRequest {
                    command_id: "declared".to_owned(),
                    args: BTreeMap::from([("literal".to_owned(), "λ".to_owned())]),
                    context: None,
                },
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(command.command_id, "declared");
        assert_eq!(command.args["literal"], "λ");
    }

    #[test]
    fn only_the_gate_attaches_the_callers_model_selection() {
        let temp = tempfile::tempdir().unwrap();
        let bound = bound_fixture(temp.path().canonicalize().unwrap());
        let sent = bcode_command::InvokeCommandRequest {
            command_id: "goal".to_owned(),
            args: BTreeMap::new(),
            context: Some(bcode_command::CommandInvocationContext::new(
                bound.session,
                &bound.root,
            )),
        };
        // What the command application sends passes the gate.
        let decoded = decode_command_payload(
            &bcode_plugin_sdk::command_service::invoke_payload(sent.clone()).unwrap(),
        )
        .unwrap();
        let caller = bcode_command::CallerExecution::Unavailable {
            reason: "recorded by the gate".to_owned(),
        };
        let canonical =
            bcode_plugin_sdk::decode_endpoint_request_payload::<
                bcode_command::contract::client::InvokeEndpoint,
            >(&canonical_command_payload(decoded, &bound, Some(&caller)).unwrap())
            .unwrap()
            .request;
        assert_eq!(
            canonical.context.unwrap().caller_execution(),
            Some(caller.clone())
        );
        // A caller cannot supply a selection of its own.
        let mut forged = sent;
        forged.context = forged
            .context
            .map(|context| context.with_caller_execution(Some(&caller)));
        assert!(
            decode_command_payload(
                &bcode_plugin_sdk::command_service::invoke_payload(forged).unwrap()
            )
            .is_err()
        );
    }

    #[test]
    fn command_context_uses_verified_workspace_and_rejects_session_substitution() {
        let temp = tempfile::tempdir().unwrap();
        let bound = bound_fixture(temp.path().canonicalize().unwrap());
        let request = bcode_command::InvokeCommandRequest {
            command_id: "declared".to_owned(),
            args: BTreeMap::new(),
            context: Some(bcode_command::CommandInvocationContext::new(
                bound.session,
                Path::new("/untrusted/private"),
            )),
        };
        let canonical = decode_command_payload(
            &canonical_command_payload(request.clone(), &bound, None).unwrap(),
        )
        .unwrap();
        assert_eq!(canonical.context.unwrap().working_directory(), bound.root);
        let mut foreign = request;
        foreign.context = Some(bcode_command::CommandInvocationContext::new(
            Some(SessionId::new()),
            &bound.root,
        ));
        assert!(canonical_command_payload(foreign, &bound, None).is_err());
        let mut denied_bound = bound;
        denied_bound
            .config
            .agent
            .entry(denied_bound.agent.clone())
            .or_default()
            .tools
            .insert(
                route_policy_key(
                    "owner",
                    bcode_command::contract::INTERFACE_ID_STR,
                    bcode_command::contract::OP_INVOKE.as_str(),
                ),
                false,
            );
        assert!(!route_policy_allows(
            &denied_bound,
            "owner",
            bcode_command::contract::INTERFACE_ID_STR,
            bcode_command::contract::OP_INVOKE.as_str()
        ));
    }

    #[test]
    fn reserved_cancel_precedes_claim_without_changing_ownership() {
        let client = ClientId::new();
        let foreign = ClientId::new();
        let mut registry = InvocationRegistry::default();
        assert!(registry.reserve(client, "queued", Duration::from_secs(1)));
        assert!(!registry.cancel(foreign, "queued"));
        assert!(registry.cancel(client, "queued"));
        assert!(registry.claim(client, "queued").unwrap().is_cancelled());
        registry.settle(client, "queued");
        assert!(registry.claim(client, "queued").is_none());
    }

    #[test]
    fn unrelated_inherited_skills_do_not_disable_recursive_discovery() {
        let mut policy = bcode_skill_models::SkillPermissionPolicy::default();
        assert!(skill_has_no_resource_restrictions(&policy));
        policy.categories.push("read".into());
        assert!(!skill_has_no_resource_restrictions(&policy));
        policy.mode = bcode_skill_models::SkillPermissionMode::Disabled;
        assert!(skill_has_no_resource_restrictions(&policy));
        policy.mode = bcode_skill_models::SkillPermissionMode::Strict;
        assert!(!skill_has_no_resource_restrictions(&policy));
    }

    #[test]
    fn invocation_ownership_cancellation_and_tombstones() {
        let client = ClientId::new();
        let other = ClientId::new();
        let mut registry = InvocationRegistry::default();
        let token = registry.admit(client, "search").unwrap();
        assert!(!registry.cancel(other, "search"));
        assert!(!registry.cancel(client, "missing"));
        assert!(!token.is_cancelled());
        assert!(registry.cancel(client, "search"));
        assert!(token.is_cancelled());
        registry.settle(client, "search");
        assert!(!registry.cancel(client, "search"));
        assert!(registry.admit(client, "search").is_none());
        let token = registry.admit(client, "next").unwrap();
        registry.disconnect(client);
        assert!(token.is_cancelled());
    }

    fn wait_search_payload() -> Vec<u8> {
        use bcode_plugin_sdk::composer::{
            ComposerActivation, ComposerDocument, ComposerSearchRequest, ComposerTextRange,
        };
        bcode_plugin_sdk::composer::composer_search_payload(&ComposerSearchRequest {
            contribution_id: "wait".into(),
            request_id: "wait-search".into(),
            document: ComposerDocument {
                document_id: "wait-input".into(),
                revision: 1,
                text: "x".into(),
                cursor: 1,
                selection: None,
            },
            activation: ComposerActivation {
                range: ComposerTextRange { start: 0, end: 1 },
                query: "x".into(),
            },
            max_results: 1,
            interaction_state: std::collections::BTreeMap::new(),
            action_id: None,
        })
        .unwrap()
    }

    /// The composer snapshot a search answered with.
    fn composer_snapshot(payload: &[u8]) -> bcode_plugin_sdk::composer::ComposerSnapshot {
        bcode_plugin_sdk::decode_endpoint_response_payload::<
            bcode_plugin_sdk::composer::contract::client::SearchEndpoint,
        >(payload)
        .unwrap()
        .into()
    }

    const WAIT_MANIFEST: &str = r#"
id = "test.composer-wait"
name = "Cancellation fixture"
version = "0.0.1"
[[services]]
interface_id = "composer/v1"
[[composer_contributions]]
id = "wait"
activation_kind = "wait"
service_interface_id = "composer/v1"
[runtime]
type = "native"
abi_version = 5
library = "libtest_composer_wait.dylib"
"#;

    const COMMAND_MANIFEST: &str = r#"
id = "test.command-context"
name = "Typed command fixture"
version = "0.0.1"
[[services]]
interface_id = "commands/v1"
invocation_operations = ["invoke"]
[[command_contributions]]
id = "literal"
title = "Literal fixture"
[runtime]
type = "native"
abi_version = 5
library = "libtest_command_context.dylib"
"#;

    #[derive(Default)]
    struct CommandPlugin;

    /// A registered fixture command, `workspace` as declared.
    fn fixture_command(
        id: &str,
        workspace: bcode_command::CommandWorkspaceRequirement,
    ) -> bcode_command::CommandContribution {
        bcode_command::CommandContribution {
            id: id.to_owned(),
            title: id.to_owned(),
            description: None,
            category: None,
            surfaces: std::collections::BTreeSet::from([bcode_command::CommandSurface::Palette]),
            slash: None,
            arguments: Vec::new(),
            session: bcode_command::CommandSessionRequirement::Optional,
            execution: bcode_command::CommandExecution::Normal,
            caller_execution: false,
            workspace,
            owner: bcode_command::CommandOwner::Plugin {
                plugin_id: "test.command-context".to_owned(),
            },
            action: bcode_command::CommandAction::Plugin {
                plugin_id: "test.command-context".to_owned(),
                command_id: id.to_owned(),
            },
        }
    }

    impl Plugin for CommandPlugin {
        fn declare(d: &mut Declarations<Self>) {
            d.provide::<dyn bcode_command::contract::v1::Commands>()
                .extend::<activation::point::Point>();
        }
    }

    impl activation::point::Behavior for CommandPlugin {
        fn contributions(
            &self,
            _cx: &Call,
        ) -> impl Future<Output = author::Result<activation::ActivationContributions>> + Send
        {
            std::future::ready(activation::contributions(
                &[
                    fixture_command(
                        "workspace-free",
                        bcode_command::CommandWorkspaceRequirement::None,
                    ),
                    fixture_command(
                        "workspace-bound",
                        bcode_command::CommandWorkspaceRequirement::Required,
                    ),
                ],
                &[],
            ))
        }
    }

    impl bcode_command::contract::v1::Commands for CommandPlugin {
        fn list(
            &self,
            _cx: &Call,
        ) -> impl Future<Output = author::Result<bcode_command::CommandList>> + Send {
            std::future::ready(Err(author::Error::service("unused", "nothing lists it")))
        }

        fn invoke(
            &self,
            _cx: &Call,
            request: bcode_command::InvokeCommandRequest,
        ) -> impl Future<Output = author::Result<bcode_command::InvokeCommandResponse>> + Send
        {
            std::future::ready(Ok(bcode_command::InvokeCommandResponse {
                effects: vec![bcode_command::CommandEffect::AppendText {
                    text: request.context.unwrap().working_directory,
                    format: bcode_command::CommandTextFormat::PlainText,
                }],
                ..bcode_command::InvokeCommandResponse::new(true, None)
            }))
        }
    }

    fn command_plugins() -> [bcode_plugin::StaticBundledPlugin; 2] {
        [
            bcode_plugin::StaticBundledPlugin::from_definition(COMMAND_MANIFEST, || {
                fixture_definition!(
                    CommandPlugin,
                    COMMAND_MANIFEST,
                    [(
                        bcode_command::contract::SERVICE_DESCRIPTOR,
                        bcode_command::bpdl::SERVICE_PACKAGES
                    )]
                )
            }),
            crate::tests::shared_test_plugin(
                include_str!("../../../plugins/default-agents-plugin/bcode-plugin.toml"),
                bcode_default_agents_plugin::plugin_definition,
            ),
        ]
    }

    fn command_state() -> ServerState {
        command_state_with(bcode_session::SessionManager::default())
    }

    fn command_state_with(sessions: bcode_session::SessionManager) -> ServerState {
        let plugins = command_plugins();
        super::super::tests::test_server_state_with_plugins(
            sessions,
            crate::tests::load_test_plugins(
                &bcode_plugin::PluginSelection {
                    mode: bcode_plugin::PluginSelectionMode::Explicit,
                    enabled: std::collections::BTreeSet::from([
                        "test.command-context".into(),
                        "bcode.default-agents".into(),
                    ]),
                    disabled: std::collections::BTreeSet::new(),
                },
                &plugins,
            )
            .unwrap(),
        )
    }

    fn command_payload(id: &str) -> Vec<u8> {
        bcode_plugin_sdk::command_service::invoke_payload(bcode_command::InvokeCommandRequest {
            command_id: id.to_owned(),
            args: BTreeMap::new(),
            context: Some(bcode_command::CommandInvocationContext::new(
                None,
                Path::new("/untrusted"),
            )),
        })
        .unwrap()
    }

    /// A command invocation frame carrying `request`, which may be any value.
    fn command_frame(request: &impl serde::Serialize) -> Vec<u8> {
        bmux_plugin_sdk::service_contract::encode(
            bcode_command::contract::INTERFACE_ID_STR,
            bcode_command::contract::SERVICE_CONTRACT,
            &bmux_plugin_sdk::encode_service_message(&serde_json::json!({ "request": request }))
                .unwrap(),
        )
        .unwrap()
    }

    fn command_context(root: &Path, id: &str) -> bcode_ipc::PluginServiceContext {
        bcode_ipc::PluginServiceContext {
            agent_id: Some("build".into()),
            invocation_id: id.to_owned(),
            workspace: bcode_plugin_sdk::WorkspaceContext {
                session_id: None,
                launch_root: Some(root.to_path_buf()),
            },
            deadline_ms: 1000,
        }
    }

    async fn assert_command_context(state: &ServerState, client: ClientId, root: &Path) {
        let result = invoke(
            state,
            client,
            command_context(root, "command-1"),
            "test.command-context".into(),
            bcode_command::contract::INTERFACE_ID_STR.into(),
            bcode_command::contract::OP_INVOKE.as_str().into(),
            command_payload("literal"),
        )
        .await
        .unwrap();
        let response = bcode_plugin_sdk::decode_endpoint_response_payload::<
            bcode_command::contract::client::InvokeEndpoint,
        >(&result.payload)
        .unwrap();
        assert!(response.success);
        assert_eq!(
            response.effects,
            vec![bcode_command::CommandEffect::AppendText {
                text: root.display().to_string(),
                format: bcode_command::CommandTextFormat::PlainText,
            }]
        );
        assert!(
            !cancel(state, client, "command-1"),
            "settled invocation is not active cancellation"
        );
    }

    #[test]
    fn missing_command_route_has_actionable_secret_safe_error() {
        let state = command_state();
        let error = admitted_command(
            &state,
            "not.loaded",
            bcode_command::contract::INTERFACE_ID_STR,
            bcode_command::contract::OP_INVOKE.as_str(),
            &command_payload("literal"),
        )
        .unwrap_err();
        drop(state);
        assert_eq!(error.code, "plugin_command_route_unavailable");
        assert_eq!(
            error.message,
            "plugin command service must explicitly declare the invoke operation; check the plugin manifest"
        );
    }

    #[test]
    fn command_application_bridge_does_not_inherit_or_accept_forged_identity() {
        let allowed = |depth, invocation_id: &str, route_id: Option<String>, interface: &str| {
            let command_id = (depth == 0).then_some("registered.command");
            command_application_request_allowed(
                command_id,
                "bound-invocation",
                &bcode_tool::ToolInvocationServiceRequest {
                    invocation_id: invocation_id.into(),
                    request_id: "request".into(),
                    route_id,
                    interface_id: interface.into(),
                    operation: "request".into(),
                    payload: serde_json::json!({}),
                },
            )
        };
        let interface = bcode_plugin_sdk::milestones::contract::INTERFACE_ID_STR;
        assert!(allowed(0, "bound-invocation", None, interface));
        assert!(allowed(0, "registered.command", None, interface));
        assert!(allowed(0, "", None, interface));
        assert!(!allowed(1, "bound-invocation", None, interface));
        assert!(!allowed(0, "forged", None, interface));
        assert!(!allowed(
            0,
            "bound-invocation",
            Some("route".into()),
            interface
        ));
        assert!(!allowed(0, "bound-invocation", None, "unrelated/v1"));
        let managed = bcode_plugin_sdk::managed_session::INTERFACE_ID_STR;
        assert!(allowed(0, "bound-invocation", None, managed));
        assert!(allowed(0, "registered.command", None, managed));
        assert!(!allowed(0, "", None, managed));
        assert!(!allowed(0, "forged", None, managed));
        assert!(!allowed(1, "bound-invocation", None, managed));
        assert!(!allowed(
            0,
            "bound-invocation",
            Some(managed.into()),
            managed
        ));
    }

    #[tokio::test]
    async fn typed_command_admission_preserves_declared_route_and_caller_lifetime() {
        let temp = tempfile::tempdir().unwrap();
        let state = Arc::new(command_state());
        assert!(declared_route(
            &state,
            "test.command-context",
            bcode_command::contract::INTERFACE_ID_STR,
            "invoke"
        ));
        assert!(!declared_route(
            &state,
            "test.command-context",
            bcode_command::contract::INTERFACE_ID_STR,
            "list"
        ));
        let root = temp.path().canonicalize().unwrap();
        let client = ClientId::new();
        state
            .set_client_runtime_context(
                client,
                Some(bcode_ipc::ClientRuntimeContext {
                    working_directory: Some(root.clone()),
                    ..Default::default()
                }),
            )
            .await;
        assert_command_context(&state, client, &root).await;
        assert!(
            invoke(
                &state,
                client,
                command_context(&root, "command-1"),
                "test.command-context".into(),
                bcode_command::contract::INTERFACE_ID_STR.into(),
                bcode_command::contract::OP_INVOKE.as_str().into(),
                command_payload("literal")
            )
            .await
            .is_err(),
            "settled identity must not dispatch again"
        );
        for (id, interface, operation, command) in [
            (
                "undeclared",
                bcode_command::contract::INTERFACE_ID_STR,
                "invoke",
                "not-declared",
            ),
            (
                "wrong-operation",
                bcode_command::contract::INTERFACE_ID_STR,
                "arbitrary",
                "literal",
            ),
            ("wrong-interface", "test.arbitrary/v1", "invoke", "literal"),
        ] {
            assert!(
                invoke(
                    &state,
                    client,
                    command_context(&root, id),
                    "test.command-context".into(),
                    interface.into(),
                    operation.into(),
                    command_payload(command)
                )
                .await
                .is_err()
            );
        }
        {
            let mut registry = state.contextual_plugin_invocations.lock().unwrap();
            assert!(registry.reserve(client, "cancelled-command", Duration::from_secs(1)));
            assert!(!registry.cancel(ClientId::new(), "cancelled-command"));
            assert!(registry.cancel(client, "cancelled-command"));
            drop(registry);
        }

        assert!(matches!(
            invoke(
                &state,
                client,
                command_context(&root, "cancelled-command"),
                "test.command-context".into(),
                bcode_command::contract::INTERFACE_ID_STR.into(),
                bcode_command::contract::OP_INVOKE.as_str().into(),
                command_payload("literal")
            )
            .await,
            Err(PublicPluginError {
                code: "plugin_cancelled",
                ..
            })
        ));
        assert!(!cancel(&state, client, "cancelled-command"));
        drop(state);
    }

    #[tokio::test]
    async fn command_application_executes_same_owner_directly_and_over_real_ipc() {
        use bcode_command::application::{
            CommandApplication as _, CommandInvocationOutcome, CommandInvocationRequest,
        };
        let temp = crate::tests::test_socket_dir().unwrap();
        let plugins = command_plugins();
        let state = std::sync::Arc::new(super::super::tests::test_server_state_with_plugins(
            bcode_session::SessionManager::default(),
            crate::tests::load_test_plugins(
                &bcode_plugin::PluginSelection {
                    mode: bcode_plugin::PluginSelectionMode::Explicit,
                    enabled: std::collections::BTreeSet::from([
                        "test.command-context".into(),
                        "bcode.default-agents".into(),
                    ]),
                    disabled: std::collections::BTreeSet::new(),
                },
                &plugins,
            )
            .unwrap(),
        ));
        let root = temp.path().canonicalize().unwrap();
        let direct_client = ClientId::new();
        let runtime = bcode_ipc::ClientRuntimeContext {
            working_directory: Some(root.clone()),
            ..Default::default()
        };
        state
            .set_client_runtime_context(direct_client, Some(runtime.clone()))
            .await;
        let request = CommandInvocationRequest {
            plugin_id: "test.command-context".to_owned(),
            invocation_id: "execute-parity".to_owned(),
            agent_id: None,
            launch_root: None,
            deadline_ms: 1000,
            command: bcode_command::InvokeCommandRequest {
                command_id: "literal".to_owned(),
                args: BTreeMap::new(),
                context: None,
            },
        };
        let direct = crate::CommandApplicationHandle::new(&state, direct_client)
            .invoke_command(request.clone())
            .await;
        assert!(
            matches!(&direct.outcome, CommandInvocationOutcome::Completed(response) if response.success && response.effects.len() == 1)
        );
        let endpoint = bcode_ipc::IpcEndpoint::unix_socket(temp.path().join("command-parity.sock"));
        let listener = bcode_ipc::LocalIpcListener::bind(&endpoint).unwrap();
        let (stop, stopped) = tokio::sync::oneshot::channel();
        let server_state = state.clone();
        let server = tokio::spawn(async move {
            let mut tasks = tokio::task::JoinSet::new();
            tokio::pin!(stopped);
            loop {
                tokio::select! {
                    _ = &mut stopped => break,
                    stream = listener.accept() => {
                        let state = server_state.clone();
                        let stream = stream.unwrap();
                        tasks.spawn(async move { super::super::handle_client(stream, state).await.unwrap(); });
                    }
                }
            }
            tasks.abort_all();
            while tasks.join_next().await.is_some() {}
        });
        let client = bcode_client::BcodeClient::new(endpoint).with_runtime_context(Some(runtime));
        let ipc = tokio::time::timeout(Duration::from_secs(5), client.invoke_command(request))
            .await
            .unwrap();
        assert_eq!(
            direct, ipc,
            "same declared command owner must execute with identical typed effects and identity"
        );
        let ack = client
            .cancel_command("execute-parity".to_owned())
            .await
            .unwrap();
        assert_eq!(ack.invocation_id, "execute-parity");
        assert!(
            !ack.accepted,
            "terminal execution is not an active cancellation"
        );
        stop.send(()).unwrap();
        server.await.unwrap();
        drop(state);
    }

    /// A client launched from `launch`, attached to an owned session working in `lane` when
    /// given, with session storage under `store`.
    async fn workspace_fixture(
        store: &Path,
        launch: Option<PathBuf>,
        lane: Option<&Path>,
    ) -> (std::sync::Arc<ServerState>, ClientId, Option<SessionId>) {
        let state = std::sync::Arc::new(command_state_with(
            bcode_session::SessionManager::persistent(store.join("sessions")).unwrap(),
        ));
        let client = ClientId::new();
        state
            .set_client_runtime_context(
                client,
                Some(bcode_ipc::ClientRuntimeContext {
                    working_directory: launch,
                    ..Default::default()
                }),
            )
            .await;
        let session = if let Some(lane) = lane {
            let id = state
                .sessions
                .create_session(None, lane.to_path_buf())
                .await
                .unwrap()
                .id;
            state
                .sessions
                .attach_session_recent(id, client, 8)
                .await
                .unwrap();
            state.attach_client_session(client, id).await;
            Some(id)
        } else {
            None
        };
        (state, client, session)
    }

    /// Run fixture `command_id` from `session` through the command application.
    async fn run_fixture(
        state: &std::sync::Arc<ServerState>,
        client: ClientId,
        session: Option<SessionId>,
        command_id: &str,
    ) -> Result<String, bcode_command::application::CommandApplicationFailure> {
        use bcode_command::application::{
            CommandApplication as _, CommandInvocationOutcome, CommandInvocationRequest,
        };
        let outcome = crate::CommandApplicationHandle::new(state, client)
            .invoke_command(CommandInvocationRequest {
                plugin_id: "test.command-context".to_owned(),
                invocation_id: uuid::Uuid::new_v4().to_string(),
                agent_id: None,
                launch_root: None,
                deadline_ms: 5000,
                command: bcode_command::InvokeCommandRequest {
                    command_id: command_id.to_owned(),
                    args: BTreeMap::new(),
                    // With a session the payload's directory is never believed.
                    context: session.map(|session| {
                        bcode_command::CommandInvocationContext::new(
                            Some(session),
                            Path::new("/untrusted"),
                        )
                    }),
                },
            })
            .await
            .outcome;
        match outcome {
            CommandInvocationOutcome::Completed(response) => {
                assert!(response.success, "{response:?}");
                match response.effects.as_slice() {
                    [bcode_command::CommandEffect::AppendText { text, .. }] => Ok(text.clone()),
                    effects => panic!("unexpected effects {effects:?}"),
                }
            }
            CommandInvocationOutcome::Failed(failure) => Err(failure),
            CommandInvocationOutcome::Unknown(failure) => panic!("unknown outcome {failure:?}"),
        }
    }

    #[tokio::test]
    async fn workspace_free_command_runs_when_the_session_directory_was_deleted() {
        let temp = crate::tests::test_socket_dir().unwrap();
        let launch = temp.path().canonicalize().unwrap();
        let lane = launch.join("finished-lane");
        std::fs::create_dir(&lane).unwrap();
        let (state, client, session) =
            workspace_fixture(temp.path(), Some(launch.clone()), Some(&lane)).await;
        std::fs::remove_dir(&lane).unwrap();

        // It runs for the invoking session, in the client's launch directory.
        assert_eq!(
            run_fixture(&state, client, session, "workspace-free").await,
            Ok(launch.display().to_string())
        );

        // A command that needs the workspace, declared or by default, names the directory.
        for command in ["workspace-bound", "literal"] {
            let failure = run_fixture(&state, client, session, command)
                .await
                .unwrap_err();
            assert_eq!(failure.code, "command_working_directory_missing");
            assert_eq!(
                failure.message,
                format!(
                    "this session's working directory {} no longer exists; switch to a session whose directory exists, or restore the directory",
                    lane.display()
                )
            );
        }
        drop(state);
    }

    #[tokio::test]
    async fn workspace_free_command_gets_the_recorded_directory_when_nothing_resolves() {
        let temp = crate::tests::test_socket_dir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let lane = root.join("finished-lane");
        std::fs::create_dir(&lane).unwrap();
        let (state, client, session) =
            workspace_fixture(temp.path(), Some(root.join("deleted-launch")), Some(&lane)).await;
        std::fs::remove_dir(&lane).unwrap();

        // Not a substitute directory that exists: any filesystem use fails instead of acting
        // somewhere unrelated.
        assert_eq!(
            run_fixture(&state, client, session, "workspace-free").await,
            Ok(lane.display().to_string())
        );
        drop(state);
    }

    #[tokio::test]
    async fn commands_run_in_the_session_directory_while_it_exists() {
        let temp = crate::tests::test_socket_dir().unwrap();
        let launch = temp.path().canonicalize().unwrap();
        let lane = launch.join("lane");
        std::fs::create_dir(&lane).unwrap();
        let (state, client, session) =
            workspace_fixture(temp.path(), Some(launch), Some(&lane)).await;

        for command in ["workspace-free", "workspace-bound", "literal"] {
            assert_eq!(
                run_fixture(&state, client, session, command).await,
                Ok(lane.display().to_string()),
                "{command}"
            );
        }
        drop(state);
    }

    #[tokio::test]
    async fn sessionless_commands_follow_the_launch_directory_requirement() {
        let temp = crate::tests::test_socket_dir().unwrap();
        let launch = temp.path().canonicalize().unwrap().join("deleted-launch");
        let (state, client, _) = workspace_fixture(temp.path(), Some(launch.clone()), None).await;

        assert_eq!(
            run_fixture(&state, client, None, "workspace-free").await,
            Ok(launch.display().to_string())
        );
        let failure = run_fixture(&state, client, None, "workspace-bound")
            .await
            .unwrap_err();
        assert_eq!(failure.code, "command_launch_directory_missing");
        assert!(
            failure.message.contains(&launch.display().to_string()),
            "{failure:?}"
        );

        drop(state);
        let (state, client, _) = workspace_fixture(temp.path(), None, None).await;
        for command in ["workspace-free", "workspace-bound"] {
            let failure = run_fixture(&state, client, None, command)
                .await
                .unwrap_err();
            assert_eq!(failure.code, "command_client_directory_unavailable");
        }
        drop(state);
    }

    #[tokio::test]
    async fn commands_from_a_missing_session_name_the_session() {
        let temp = crate::tests::test_socket_dir().unwrap();
        let (state, client, _) =
            workspace_fixture(temp.path(), Some(temp.path().canonicalize().unwrap()), None).await;
        let missing = SessionId::new();

        for command in ["workspace-free", "workspace-bound"] {
            let failure = run_fixture(&state, client, Some(missing), command)
                .await
                .unwrap_err();
            assert_eq!(failure.code, "command_session_not_found");
            assert!(
                failure.message.contains(&missing.to_string()),
                "{failure:?}"
            );
        }
        drop(state);
    }

    #[tokio::test]
    async fn bundled_copy_session_id_executes_over_real_ipc() {
        use bcode_command::application::{
            CommandApplication as _, CommandInvocationOutcome, CommandInvocationRequest,
        };
        let temp = crate::tests::test_socket_dir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let bundles = [
            crate::tests::shared_test_plugin(
                include_str!("../../../plugins/session-derivation-plugin/bcode-plugin.toml"),
                bcode_session_derivation_plugin::plugin_definition,
            ),
            crate::tests::shared_test_plugin(
                include_str!("../../../plugins/default-agents-plugin/bcode-plugin.toml"),
                bcode_default_agents_plugin::plugin_definition,
            ),
        ];
        let state = std::sync::Arc::new(super::super::tests::test_server_state_with_plugins(
            bcode_session::SessionManager::persistent(root.join("sessions")).unwrap(),
            crate::tests::load_test_plugins(
                &bcode_plugin::PluginSelection::all_enabled(),
                &bundles,
            )
            .unwrap(),
        ));
        let session = state
            .sessions
            .create_session(None, root.clone())
            .await
            .unwrap();
        let (endpoint, stop, server) = serve_fixture(std::sync::Arc::clone(&state), temp.path());
        let client = bcode_client::BcodeClient::new(endpoint).with_runtime_context(Some(
            bcode_ipc::ClientRuntimeContext {
                working_directory: Some(root.clone()),
                ..Default::default()
            },
        ));
        let result = client
            .invoke_command(CommandInvocationRequest {
                plugin_id: "bcode.session-derivation".into(),
                invocation_id: "copy-session-id".into(),
                agent_id: None,
                launch_root: Some(root),
                deadline_ms: 5000,
                command: bcode_command::InvokeCommandRequest {
                    command_id: "session-derivation.copy-session-id".into(),
                    args: BTreeMap::new(),
                    context: Some(bcode_command::CommandInvocationContext::new(
                        Some(session.id),
                        temp.path(),
                    )),
                },
            })
            .await;
        let CommandInvocationOutcome::Completed(response) = result.outcome else {
            panic!("copy command failed: {result:?}");
        };
        assert!(response.success);
        assert_eq!(
            response.effects,
            vec![
                bcode_command::CommandEffect::CopyText {
                    text: session.id.to_string()
                },
                bcode_command::CommandEffect::AppendText {
                    text: format!("Session ID: {}", session.id),
                    format: bcode_command::CommandTextFormat::PlainText,
                },
            ]
        );
        assert_bundled_derivation_commands(&client, &state, session.id, temp.path()).await;
        stop.send(()).unwrap();
        server.await.unwrap();
        drop(state);
    }

    async fn assert_bundled_derivation_commands(
        client: &bcode_client::BcodeClient,
        state: &ServerState,
        session_id: SessionId,
        root: &Path,
    ) {
        use bcode_command::application::{
            CommandApplication as _, CommandInvocationOutcome, CommandInvocationRequest,
        };
        let prompt = state
            .sessions
            .append_user_message(session_id, ClientId::new(), "authoritative prompt".into())
            .await
            .unwrap();
        let prompt_sequence = prompt
            .iter()
            .find_map(|event| {
                matches!(
                    event.kind,
                    bcode_session_models::SessionEventKind::UserMessage { .. }
                )
                .then_some(event.sequence)
            })
            .expect("canonical user message");
        for (suffix, arguments) in [
            ("fork", None),
            ("clone", Some("name=clone-fixture".to_owned())),
            (
                "fork",
                Some(format!("sequence={prompt_sequence} name=fork-fixture")),
            ),
        ] {
            let result = client
                .invoke_command(CommandInvocationRequest {
                    plugin_id: "bcode.session-derivation".into(),
                    invocation_id: uuid::Uuid::new_v4().to_string(),
                    agent_id: None,
                    launch_root: Some(root.to_path_buf()),
                    deadline_ms: 30_000,
                    command: bcode_command::InvokeCommandRequest {
                        command_id: format!("session-derivation.{suffix}"),
                        args: arguments
                            .clone()
                            .map_or_default(|args| BTreeMap::from([("arguments".into(), args)])),
                        context: Some(bcode_command::CommandInvocationContext::new(
                            Some(session_id),
                            root,
                        )),
                    },
                })
                .await;
            let CommandInvocationOutcome::Completed(response) = result.outcome else {
                panic!("{suffix} failed: {result:?}");
            };
            assert!(response.success, "{response:?}");
            if arguments.is_none() {
                assert!(
                    !response.effects.is_empty(),
                    "prompt selection must be presented"
                );
                continue;
            }
            let destination = response
                .effects
                .iter()
                .find_map(|effect| match effect {
                    bcode_command::CommandEffect::OpenSession { session_id, .. } => {
                        Some(bcode_command::session_id(*session_id))
                    }
                    _ => None,
                })
                .expect("derived session navigation");
            assert_ne!(destination, session_id);
            assert_derived_prompt(state, destination, suffix == "fork").await;
        }
    }

    async fn assert_derived_prompt(state: &ServerState, destination: SessionId, fork: bool) {
        let snapshot = state
            .sessions
            .session_derivation_snapshot(destination)
            .await
            .unwrap();
        let prompts = state
            .sessions
            .session_derivation_prompt_candidates(
                destination,
                bcode_session_models::SessionDerivationPromptQuery {
                    generation: snapshot.generation,
                    before_sequence: None,
                    limit: 10,
                },
            )
            .await
            .unwrap();
        if fork {
            assert_eq!(
                state
                    .sessions
                    .session_composer_draft(destination)
                    .await
                    .unwrap()
                    .as_deref(),
                Some("authoritative prompt")
            );
            assert_eq!(
                prompts.candidates,
                [] as [bcode_session_models::SessionDerivationPromptCandidate; 0]
            );
        } else {
            assert!(
                prompts
                    .candidates
                    .iter()
                    .any(|candidate| candidate.preview == "authoritative prompt")
            );
        }
    }

    const DISPATCH_MANIFEST: &str = r#"
id = "test.composer-dispatch"
name = "Generic composer dispatch fixture"
version = "0.0.1"
[[services]]
interface_id = "composer/v1"
[[composer_contributions]]
id = "first"
activation_kind = "fixture"
service_interface_id = "composer/v1"
[[composer_contributions]]
id = "second"
activation_kind = "fixture"
service_interface_id = "composer/v1"
[runtime]
type = "native"
abi_version = 5
library = "libtest_composer_dispatch.dylib"
"#;

    /// Answers each request with its own payload.
    fn echo(
        _call: bmux_plugin_sdk::definition::PluginCallContext,
        context: &bmux_plugin_sdk::NativeServiceContext,
    ) -> bmux_plugin_sdk::definition::PluginFuture<
        'static,
        author::Result<bmux_plugin_sdk::ServiceResponse>,
    > {
        Box::pin(std::future::ready(Ok(
            bmux_plugin_sdk::ServiceResponse::ok(context.request.payload.clone()),
        )))
    }

    #[tokio::test]
    async fn outer_dispatch_selects_exact_contribution_and_rejects_ambiguous_legacy() {
        let temp = tempfile::tempdir().unwrap();
        let plugins = [
            bcode_plugin::StaticBundledPlugin::from_definition(DISPATCH_MANIFEST, || {
                crate::fixture_plugin::raw_definition(DISPATCH_MANIFEST, echo)
            }),
            crate::tests::shared_test_plugin(
                include_str!("../../../plugins/default-agents-plugin/bcode-plugin.toml"),
                bcode_default_agents_plugin::plugin_definition,
            ),
        ];
        let state = Arc::new(super::super::tests::test_server_state_with_plugins(
            bcode_session::SessionManager::default(),
            crate::tests::load_test_plugins(
                &bcode_plugin::PluginSelection {
                    mode: bcode_plugin::PluginSelectionMode::Explicit,
                    enabled: std::collections::BTreeSet::from([
                        "test.composer-dispatch".into(),
                        "bcode.default-agents".into(),
                    ]),
                    disabled: std::collections::BTreeSet::new(),
                },
                &plugins,
            )
            .unwrap(),
        ));
        let root = temp.path().canonicalize().unwrap();
        let client = ClientId::new();
        state
            .set_client_runtime_context(
                client,
                Some(bcode_ipc::ClientRuntimeContext {
                    working_directory: Some(root.clone()),
                    ..Default::default()
                }),
            )
            .await;
        for (index, selected) in ["first", "second", "unknown", "", "first\n"]
            .iter()
            .enumerate()
        {
            let mut request =
                bcode_plugin_sdk::composer::decode_composer_search(&wait_search_payload()).unwrap();
            (*selected).clone_into(&mut request.contribution_id);
            let result = invoke(
                &state,
                client,
                bcode_ipc::PluginServiceContext {
                    agent_id: Some("build".into()),
                    invocation_id: format!("dispatch-{index}"),
                    workspace: bcode_plugin_sdk::WorkspaceContext {
                        session_id: None,
                        launch_root: Some(root.clone()),
                    },
                    deadline_ms: 1000,
                },
                "test.composer-dispatch".into(),
                bcode_plugin_sdk::composer::contract::INTERFACE_ID_STR.into(),
                "search".into(),
                bcode_plugin_sdk::composer::composer_search_payload(&request).unwrap(),
            )
            .await;
            if ["first", "second"].contains(selected) {
                let response = result.unwrap();
                assert_eq!(
                    bcode_plugin_sdk::composer::decode_composer_search(&response.payload)
                        .unwrap()
                        .contribution_id,
                    *selected
                );
            } else {
                assert!(matches!(
                    result,
                    Err(PublicPluginError {
                        code: "plugin_context_denied",
                        ..
                    })
                ));
            }
        }
        drop(state);
    }

    const WAIT_LEAF_MANIFEST: &str = r#"
id = "test.wait-leaf"
name = "Nested wait fixture"
version = "0.0.1"
[[services]]
interface_id = "test.wait/v1"
invocation_operations = ["wait"]
[runtime]
type = "native"
abi_version = 5
library = "libtest_wait_leaf.dylib"
"#;

    const SECOND_WAIT_MANIFEST: &str = r#"
id = "test.wait-second"
name = "Ambiguous nested fixture"
version = "0.0.1"
[[services]]
interface_id = "test.wait/v1"
invocation_operations = ["wait"]
[runtime]
type = "native"
abi_version = 5
library = "libtest_wait_second.dylib"
"#;

    /// A composer whose search calls `test.wait/v1` and waits for it.
    #[derive(Default)]
    struct WaitComposer(bcode_model_provider_runtime::RetainedRuntime);

    impl Plugin for WaitComposer {
        fn declare(d: &mut Declarations<Self>) {
            d.provide::<dyn composer::contract::v1::Composer>();
        }

        async fn deactivate(&self, _cx: &mut author::Deactivation) -> author::Result<()> {
            self.0
                .release(Duration::from_secs(5))
                .await
                .map_err(|error| author::Error::failed(error.to_string()))
        }
    }

    impl composer::contract::v1::Composer for WaitComposer {
        async fn search(
            &self,
            cx: &Call,
            _request: composer::contract::ComposerSearchRequest,
        ) -> author::Result<composer::contract::ComposerSnapshot> {
            let context = bcode_plugin_sdk::definition::product_service_context(
                cx,
                "test.composer-wait",
                composer::contract::INTERFACE_ID_STR,
                composer::contract::OP_SEARCH.as_str(),
                bcode_plugin_sdk::ServiceEventEmitter::default(),
            )?;
            self.0
                .run_blocking(move || Err(nested_wait(&context.bridge)))
                .await
                .map_err(|error| author::Error::service("unavailable", error.to_string()))?
        }
    }

    /// Call `test.wait/v1`, which ends only when it is cancelled.
    fn nested_wait(bridge: &bcode_plugin_sdk::ServiceBridge) -> author::Error {
        let request = bcode_plugin_sdk::ServiceBridgeRequest::InvokeService(
            bcode_tool::ToolInvocationServiceRequest {
                invocation_id: String::new(),
                request_id: "nested-wait".into(),
                route_id: None,
                interface_id: "test.wait/v1".into(),
                operation: "wait".into(),
                payload: serde_json::json!({}),
            },
        );
        match bridge.request(&request) {
            Ok(response) => author::Error::service("nested_wait_returned", format!("{response:?}")),
            Err(bcode_plugin_sdk::ServiceBridgeError::Cancelled) => {
                author::Error::service("cancelled", "cancelled")
            }
            Err(error) => author::Error::service("bridge", error.to_string()),
        }
    }

    /// Serves `test.wait/v1`: runs until the call is cancelled.
    fn wait_leaf(
        call: bmux_plugin_sdk::definition::PluginCallContext,
        _context: &bmux_plugin_sdk::NativeServiceContext,
    ) -> bmux_plugin_sdk::definition::PluginFuture<
        'static,
        author::Result<bmux_plugin_sdk::ServiceResponse>,
    > {
        Box::pin(async move {
            crate::fixture_plugin::cancelled(Some(&call.cancellation)).await;
            Ok(bmux_plugin_sdk::ServiceResponse::error(
                "cancelled",
                "cancelled",
            ))
        })
    }

    #[tokio::test]
    async fn cancelled_nested_bridge_does_not_poison_static_wait_fixture() {
        let cancellation = bcode_plugin_sdk::ServiceCancellation::default();
        cancellation.cancel();
        let bridge = bcode_plugin_sdk::ServiceBridge::new(None, std::ptr::null_mut(), cancellation);
        assert_eq!(nested_wait(&bridge).service_code(), Some("cancelled"));
        let temp = crate::tests::test_socket_dir().unwrap();
        let (state, _, stop, server) = start_wait_service(temp.path());
        stop.send(()).unwrap();
        server.await.unwrap();
        drop(state);
    }

    fn start_wait_service(
        root: &Path,
    ) -> (
        std::sync::Arc<ServerState>,
        bcode_ipc::IpcEndpoint,
        tokio::sync::oneshot::Sender<()>,
        tokio::task::JoinHandle<()>,
    ) {
        let plugin = bcode_plugin::StaticBundledPlugin::from_definition(WAIT_MANIFEST, || {
            fixture_definition!(
                WaitComposer,
                WAIT_MANIFEST,
                [(
                    composer::contract::SERVICE_DESCRIPTOR,
                    composer::bpdl::SERVICE_PACKAGES
                )]
            )
        });
        let runtime = crate::tests::load_test_plugins(
            &bcode_plugin::PluginSelection {
                mode: bcode_plugin::PluginSelectionMode::Explicit,
                enabled: std::collections::BTreeSet::from([
                    "test.composer-wait".into(),
                    "test.wait-leaf".into(),
                    "bcode.default-agents".into(),
                ]),
                disabled: std::collections::BTreeSet::new(),
            },
            &[
                plugin,
                bcode_plugin::StaticBundledPlugin::from_definition(WAIT_LEAF_MANIFEST, || {
                    crate::fixture_plugin::raw_definition(WAIT_LEAF_MANIFEST, wait_leaf)
                }),
                crate::tests::shared_test_plugin(
                    include_str!("../../../plugins/default-agents-plugin/bcode-plugin.toml"),
                    bcode_default_agents_plugin::plugin_definition,
                ),
            ],
        )
        .unwrap();
        let state = std::sync::Arc::new(super::super::tests::test_server_state_with_plugins(
            bcode_session::SessionManager::default(),
            runtime,
        ));
        let endpoint = bcode_ipc::IpcEndpoint::unix_socket(root.join("context.sock"));
        let listener = bcode_ipc::LocalIpcListener::bind(&endpoint).unwrap();
        let (stop, stopped) = tokio::sync::oneshot::channel();
        let server_state = std::sync::Arc::clone(&state);
        let server = tokio::spawn(async move {
            let mut tasks = tokio::task::JoinSet::new();
            tokio::pin!(stopped);
            loop {
                tokio::select! {
                    _ = &mut stopped => break,
                    stream = listener.accept() => {
                        let state = std::sync::Arc::clone(&server_state);
                        let stream = stream.unwrap();
                        tasks.spawn(async move { super::super::handle_client(stream, state).await.unwrap(); });
                    }
                }
            }
            tasks.abort_all();
            while tasks.join_next().await.is_some() {}
        });
        (state, endpoint, stop, server)
    }

    #[tokio::test]
    async fn contextual_client_cancellation_reaches_real_ipc_invocation() {
        let temp = crate::tests::test_socket_dir().unwrap();
        let (state, endpoint, stop, server) = start_wait_service(temp.path());
        let root = temp.path().canonicalize().unwrap();
        let client = bcode_client::BcodeClient::new(endpoint).with_runtime_context(Some(
            bcode_ipc::ClientRuntimeContext {
                working_directory: Some(root.clone()),
                ..Default::default()
            },
        ));
        let active_client = client.clone();
        let invocation = tokio::spawn(async move {
            active_client
                .invoke_plugin_service_contextual(
                    bcode_ipc::PluginServiceContext {
                        agent_id: None,
                        invocation_id: "wait".into(),
                        workspace: bcode_plugin_sdk::WorkspaceContext {
                            session_id: None,
                            launch_root: Some(root),
                        },
                        deadline_ms: 5000,
                    },
                    "test.composer-wait".into(),
                    bcode_plugin_sdk::composer::contract::INTERFACE_ID_STR.into(),
                    "search".into(),
                    wait_search_payload(),
                )
                .await
        });
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let active = state
                    .contextual_plugin_invocations
                    .lock()
                    .unwrap()
                    .clients
                    .values()
                    .any(|ids| ids.get("wait").is_some_and(Option::is_some));
                if active {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        assert!(
            !client
                .cancel_plugin_service_invocation("forged".into())
                .await
                .unwrap()
        );
        assert!(
            client
                .cancel_plugin_service_invocation("wait".into())
                .await
                .unwrap()
        );
        let result = tokio::time::timeout(Duration::from_secs(2), invocation)
            .await
            .unwrap()
            .unwrap();
        assert!(
            matches!(result, Err(bcode_client::ClientError::Server { code, .. }) if code == "plugin_cancelled")
        );
        assert!(
            !client
                .cancel_plugin_service_invocation("wait".into())
                .await
                .unwrap()
        );
        stop.send(()).unwrap();
        server.await.unwrap();
    }

    #[tokio::test]
    async fn early_client_cancellation_survives_connect_and_admission() {
        let temp = crate::tests::test_socket_dir().unwrap();
        let (state, endpoint, stop, server) = start_wait_service(temp.path());
        let root = temp.path().canonicalize().unwrap();
        let client = bcode_client::BcodeClient::new(endpoint).with_runtime_context(Some(
            bcode_ipc::ClientRuntimeContext {
                working_directory: Some(root.clone()),
                ..bcode_ipc::ClientRuntimeContext::default()
            },
        ));
        let owner = client.clone();
        let invocation = tokio::spawn(async move {
            owner
                .invoke_plugin_service_contextual(
                    bcode_ipc::PluginServiceContext {
                        agent_id: Some("build".into()),
                        invocation_id: "early".into(),
                        workspace: bcode_plugin_sdk::WorkspaceContext {
                            session_id: None,
                            launch_root: Some(root),
                        },
                        deadline_ms: 5000,
                    },
                    "test.composer-wait".into(),
                    bcode_plugin_sdk::composer::contract::INTERFACE_ID_STR.into(),
                    "search".into(),
                    wait_search_payload(),
                )
                .await
        });
        // Cancellation is queued at the client during connection/handshake, before
        // the server necessarily admits the contextual request.
        let accepted = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if client
                    .cancel_plugin_service_invocation("early".into())
                    .await
                    .unwrap()
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await;
        let terminal = tokio::time::timeout(Duration::from_secs(2), invocation).await;
        stop.send(()).unwrap();
        server.await.unwrap();
        drop(state);
        accepted.unwrap();
        let terminal_result = terminal
            .expect("early cancellation invocation must settle")
            .unwrap();
        assert!(
            matches!(&terminal_result, Err(bcode_client::ClientError::Server { code, .. }) if code == "plugin_cancelled"),
            "early cancellation returned {terminal_result:?}"
        );
    }

    #[tokio::test]
    async fn nested_invocation_inherits_outer_deadline() {
        let temp = crate::tests::test_socket_dir().unwrap();
        let (state, endpoint, stop, server) = start_wait_service(temp.path());
        let root = temp.path().canonicalize().unwrap();
        let client = bcode_client::BcodeClient::new(endpoint).with_runtime_context(Some(
            bcode_ipc::ClientRuntimeContext {
                working_directory: Some(root.clone()),
                ..bcode_ipc::ClientRuntimeContext::default()
            },
        ));
        let result = client
            .invoke_plugin_service_contextual(
                bcode_ipc::PluginServiceContext {
                    agent_id: Some("build".into()),
                    invocation_id: "deadline".into(),
                    workspace: bcode_plugin_sdk::WorkspaceContext {
                        session_id: None,
                        launch_root: Some(root),
                    },
                    deadline_ms: 200,
                },
                "test.composer-wait".into(),
                bcode_plugin_sdk::composer::contract::INTERFACE_ID_STR.into(),
                "search".into(),
                wait_search_payload(),
            )
            .await;
        stop.send(()).unwrap();
        server.await.unwrap();
        drop(state);
        assert!(
            matches!(&result, Err(bcode_client::ClientError::Server { code, .. }) if code == "plugin_deadline"),
            "nested deadline returned {result:?}"
        );
    }

    #[tokio::test]
    async fn ambiguous_nested_provider_fails_closed() {
        let temp = tempfile::tempdir().unwrap();
        let plugins = [
            bcode_plugin::StaticBundledPlugin::from_definition(WAIT_LEAF_MANIFEST, || {
                crate::fixture_plugin::raw_definition(WAIT_LEAF_MANIFEST, wait_leaf)
            }),
            bcode_plugin::StaticBundledPlugin::from_definition(SECOND_WAIT_MANIFEST, || {
                crate::fixture_plugin::raw_definition(SECOND_WAIT_MANIFEST, wait_leaf)
            }),
        ];
        let state = super::super::tests::test_server_state_with_plugins(
            bcode_session::SessionManager::default(),
            crate::tests::load_test_plugins(
                &bcode_plugin::PluginSelection {
                    mode: bcode_plugin::PluginSelectionMode::Explicit,
                    enabled: std::collections::BTreeSet::from([
                        "test.wait-leaf".into(),
                        "test.wait-second".into(),
                    ]),
                    disabled: std::collections::BTreeSet::new(),
                },
                &plugins,
            )
            .unwrap(),
        );
        let bound = bound_fixture(temp.path().canonicalize().unwrap());
        let request = bcode_tool::ToolInvocationServiceRequest {
            invocation_id: String::new(),
            request_id: "ambiguous".into(),
            route_id: None,
            interface_id: "test.wait/v1".into(),
            operation: "wait".into(),
            payload: serde_json::json!({}),
        };
        let result = route_nested(&state, &bound, request, 1).await;
        drop(state);
        assert_eq!(result, ToolInvocationServiceResolution::Unsupported);
    }

    fn bound_fixture(root: PathBuf) -> BoundContext {
        BoundContext {
            id: "outer".into(),
            root,
            workspace: true,
            session: None,
            config: bcode_config::BcodeConfig::default(),
            agent: "build".into(),
            scope: bcode_plugin::PluginInvocationScope::Global,
        }
    }

    /// Routing and composer fixtures assert what discovery returns, not how fast: their searches'
    /// `timeout_ms` budget is measured on a clock that stands still, so slow host
    /// authorization round trips on a loaded machine cannot end them with `time_limit`.
    #[derive(Default)]
    struct StillSearchClock;

    impl bcode_filesystem_plugin::path_search::SearchClock for StillSearchClock {
        fn now(&self) -> std::time::Instant {
            static EPOCH: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
            *EPOCH.get_or_init(std::time::Instant::now)
        }
    }

    fn bridge_state(root: &Path) -> ServerState {
        let plugins = [
            crate::tests::shared_test_plugin(
                include_str!("../../../plugins/filesystem-plugin/bcode-plugin.toml"),
                bcode_filesystem_plugin::plugin_definition_with_search_clock::<StillSearchClock>,
            ),
            crate::tests::shared_test_plugin(
                include_str!("../../../plugins/default-agents-plugin/bcode-plugin.toml"),
                bcode_default_agents_plugin::plugin_definition,
            ),
        ];
        let runtime = crate::tests::load_test_plugins(
            &bcode_plugin::PluginSelection {
                mode: bcode_plugin::PluginSelectionMode::Explicit,
                enabled: std::collections::BTreeSet::from([
                    "bcode.filesystem".into(),
                    "bcode.default-agents".into(),
                ]),
                disabled: std::collections::BTreeSet::new(),
            },
            &plugins,
        )
        .unwrap();
        let sessions = bcode_session::SessionManager::persistent(root).unwrap();
        super::super::tests::test_server_state_with_plugins(sessions, runtime)
    }

    // The real filesystem plugin evaluates Git's ambient ignore sources. Run these
    // integration fixtures in a separate process with ordinary, isolated sources;
    // changing process-global environment inside parallel async tests is unsafe.
    fn isolated_git_fixture(test: &str) -> bool {
        const MARKER: &str = "BCODE_SERVER_ISOLATED_GIT_FIXTURE";
        if std::env::var(MARKER).as_deref() == Ok(test) {
            return false;
        }
        let home = tempfile::tempdir().unwrap();
        // macOS temporary roots can contain /var or /tmp symlink aliases. The
        // filesystem plugin intentionally requires no-follow metadata paths.
        let home_root = home.path().canonicalize().unwrap();
        std::fs::create_dir_all(home_root.join(".config/git")).unwrap();
        let config = home_root.join("gitconfig");
        std::fs::write(&config, "").unwrap();
        let mut child = std::process::Command::new(std::env::current_exe().unwrap());
        for (name, _) in std::env::vars_os() {
            if name.to_string_lossy().starts_with("GIT_CONFIG") {
                child.env_remove(name);
            }
        }
        let output = child
            .args(["--exact", test, "--nocapture"])
            .env(MARKER, test)
            .env("HOME", &home_root)
            .env("XDG_CONFIG_HOME", home_root.join(".config"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", config)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        true
    }

    fn stage_fixture_paths(root: &Path, paths: &[&str]) {
        for args in [
            vec!["init", "--quiet"],
            [vec!["add", "--"], paths.to_vec()].concat(),
        ] {
            let output = std::process::Command::new("git")
                .args(args)
                .current_dir(root)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }

    fn real_composer_state(root: &Path, enabled: bool) -> ServerState {
        let plugins = [
            crate::tests::shared_test_plugin(
                include_str!("../../../plugins/file-references-plugin/bcode-plugin.toml"),
                bcode_file_references_plugin::plugin_definition,
            ),
            crate::tests::shared_test_plugin(
                include_str!("../../../plugins/filesystem-plugin/bcode-plugin.toml"),
                bcode_filesystem_plugin::plugin_definition_with_search_clock::<StillSearchClock>,
            ),
            crate::tests::shared_test_plugin(
                include_str!("../../../plugins/default-agents-plugin/bcode-plugin.toml"),
                bcode_default_agents_plugin::plugin_definition,
            ),
        ];
        let mut selected = std::collections::BTreeSet::from([
            "bcode.filesystem".into(),
            "bcode.default-agents".into(),
        ]);
        if enabled {
            selected.insert("bcode.file-references".into());
        }
        let runtime = crate::tests::load_test_plugins_with_config(
            &bcode_plugin::PluginSelection {
                mode: bcode_plugin::PluginSelectionMode::Explicit,
                enabled: selected,
                disabled: std::collections::BTreeSet::new(),
            },
            &plugins,
            BTreeMap::from([(
                "bcode.file-references".into(),
                bcode_plugin::ResolvedPluginConfig::new(
                    serde_json::json!({"timeout_ms": 1000}),
                    serde_json::json!({"timeout_ms": 1000}),
                ),
            )]),
        )
        .unwrap();
        super::super::tests::test_server_state_with_plugins(
            bcode_session::SessionManager::persistent(root).unwrap(),
            runtime,
        )
    }

    async fn search_real_composer(
        state: &Arc<ServerState>,
        root: &Path,
    ) -> Result<PluginServiceOperationResult, PublicPluginError> {
        use bcode_plugin_sdk::composer::{
            ComposerActivation, ComposerDocument, ComposerSearchRequest, ComposerTextRange,
        };
        let client = ClientId::new();
        state
            .set_client_runtime_context(
                client,
                Some(bcode_ipc::ClientRuntimeContext {
                    working_directory: Some(root.to_path_buf()),
                    ..bcode_ipc::ClientRuntimeContext::default()
                }),
            )
            .await;
        let document = ComposerDocument {
            document_id: "composer".into(),
            revision: 4,
            text: "Inspect @".into(),
            cursor: 9,
            selection: None,
        };
        let active =
            bcode_file_references_plugin::grammar::activate(&document.text, document.cursor)
                .unwrap();
        let request = ComposerSearchRequest {
            contribution_id: "paths".into(),
            request_id: "real-search".into(),
            document,
            activation: ComposerActivation {
                range: ComposerTextRange {
                    start: active.range.start,
                    end: active.range.end,
                },
                query: active.query,
            },
            max_results: 64,
            interaction_state: std::collections::BTreeMap::new(),
            action_id: None,
        };
        invoke(
            state,
            client,
            bcode_ipc::PluginServiceContext {
                agent_id: None,
                invocation_id: request.request_id.clone(),
                workspace: bcode_plugin_sdk::WorkspaceContext {
                    session_id: None,
                    launch_root: Some(root.to_path_buf()),
                },
                deadline_ms: 5000,
            },
            "bcode.file-references".into(),
            bcode_plugin_sdk::composer::contract::INTERFACE_ID_STR.into(),
            "search".into(),
            bcode_plugin_sdk::composer::composer_search_payload(&request).unwrap(),
        )
        .await
    }

    /// Serve `state` on a socket below `root` until the returned sender is used.
    pub fn serve_fixture(
        state: std::sync::Arc<ServerState>,
        root: &Path,
    ) -> (
        bcode_ipc::IpcEndpoint,
        tokio::sync::oneshot::Sender<()>,
        tokio::task::JoinHandle<()>,
    ) {
        let endpoint = bcode_ipc::IpcEndpoint::unix_socket(root.join("fixture.sock"));
        let listener = bcode_ipc::LocalIpcListener::bind(&endpoint).unwrap();
        let (stop, stopped) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(async move {
            let mut clients = tokio::task::JoinSet::new();
            tokio::pin!(stopped);
            loop {
                tokio::select! {
                    _ = &mut stopped => break,
                    stream = listener.accept() => {
                        let state = std::sync::Arc::clone(&state);
                        let stream = stream.unwrap();
                        clients.spawn(async move { super::super::handle_client(stream, state).await.unwrap(); });
                    }
                }
            }
            clients.abort_all();
            while clients.join_next().await.is_some() {}
        });
        (endpoint, stop, task)
    }

    #[tokio::test]
    async fn real_session_owned_composer_search_over_ipc() {
        use bcode_plugin_sdk::composer::{
            ComposerActivation, ComposerDocument, ComposerSearchRequest, ComposerSnapshot,
            ComposerTextRange,
        };
        if isolated_git_fixture(
            "plugin_context::tests::real_session_owned_composer_search_over_ipc",
        ) {
            return;
        }
        let temp = crate::tests::test_socket_dir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        std::fs::write(root.join("visible.rs"), "NO_CONTENT_IN_RESPONSE").unwrap();
        stage_fixture_paths(&root, &["visible.rs"]);
        let state = std::sync::Arc::new(real_composer_state(&temp.path().join("sessions"), true));
        let session = state
            .sessions
            .create_session(None, root.clone())
            .await
            .unwrap();
        let (endpoint, stop, server) = serve_fixture(std::sync::Arc::clone(&state), temp.path());
        let client = bcode_client::BcodeClient::new(endpoint).with_runtime_context(Some(
            bcode_ipc::ClientRuntimeContext {
                working_directory: Some(root.clone()),
                ..bcode_ipc::ClientRuntimeContext::default()
            },
        ));
        let request = ComposerSearchRequest {
            contribution_id: "paths".into(),
            request_id: "session-search".into(),
            document: ComposerDocument {
                document_id: "input".into(),
                revision: 1,
                text: "@visible".into(),
                cursor: 8,
                selection: None,
            },
            activation: ComposerActivation {
                range: ComposerTextRange { start: 0, end: 8 },
                query: "visible".into(),
            },
            max_results: 8,
            interaction_state: std::collections::BTreeMap::new(),
            action_id: None,
        };
        let response = client
            .invoke_plugin_service_contextual(
                bcode_ipc::PluginServiceContext {
                    agent_id: Some("build".into()),
                    invocation_id: request.request_id.clone(),
                    workspace: bcode_plugin_sdk::WorkspaceContext {
                        session_id: Some(session.id.to_string()),
                        launch_root: Some(root),
                    },
                    deadline_ms: 5000,
                },
                "bcode.file-references".into(),
                bcode_plugin_sdk::composer::contract::INTERFACE_ID_STR.into(),
                "search".into(),
                bcode_plugin_sdk::composer::composer_search_payload(&request).unwrap(),
            )
            .await
            .unwrap();
        stop.send(()).unwrap();
        server.await.unwrap();
        drop(state);
        assert!(response.error.is_none());
        let snapshot: ComposerSnapshot = composer_snapshot(&response.payload);
        snapshot.validate_for(&request).unwrap();
        let candidate = snapshot
            .candidates
            .iter()
            .find(|candidate| candidate.label == "visible.rs")
            .unwrap();
        assert_eq!(
            candidate.edit.apply(&request.document).unwrap().text,
            "@visible.rs"
        );
        assert!(
            !response
                .payload
                .windows(b"NO_CONTENT_IN_RESPONSE".len())
                .any(|window| window == b"NO_CONTENT_IN_RESPONSE")
        );
    }

    #[tokio::test]
    async fn launch_selected_agent_is_verified_and_policy_is_not_defaulted() {
        let temp = tempfile::tempdir().unwrap();
        let state = bridge_state(&temp.path().join("sessions"));
        let config = bcode_config::BcodeConfig::default();
        assert_eq!(
            validated_agent(&state, &config, Some("plan"))
                .await
                .unwrap(),
            "plan"
        );
        assert!(
            validated_agent(&state, &config, Some("unknown-agent"))
                .await
                .is_err()
        );
        drop(state);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn real_composer_invalid_byte_names_are_partial_without_lossy_edits() {
        use bcode_plugin_sdk::composer::{ComposerSnapshot, ComposerSnapshotState};
        use std::os::unix::ffi::OsStringExt;
        if isolated_git_fixture(
            "plugin_context::tests::real_composer_invalid_byte_names_are_partial_without_lossy_edits",
        ) {
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        std::fs::write(root.join("visible.rs"), "content").unwrap();
        let invalid_path = root.join(std::ffi::OsString::from_vec(vec![b'x', 255]));
        if let Err(error) = std::fs::write(&invalid_path, "content") {
            // APFS can reject this fixture before traversal. Do not mistake
            // unrelated I/O failures for unsupported filename encoding.
            #[cfg(target_os = "macos")]
            {
                assert_eq!(error.raw_os_error(), Some(libc::EILSEQ));
                assert!(!invalid_path.exists());
                eprintln!(
                    "non-UTF-8 traversal not exercised: filesystem rejected fixture with EILSEQ"
                );
                return;
            }
            #[cfg(not(target_os = "macos"))]
            panic!("non-UTF-8 fixture creation failed: {error}");
        }
        let state = Arc::new(real_composer_state(&temp.path().join("sessions"), true));
        for _ in 0..2 {
            let response = Box::pin(search_real_composer(&state, &root)).await.unwrap();
            let snapshot: ComposerSnapshot = composer_snapshot(&response.payload);
            assert_eq!(snapshot.state, ComposerSnapshotState::Truncated);
            assert!(
                snapshot
                    .candidates
                    .iter()
                    .any(|candidate| candidate.label == "visible.rs")
            );
            assert!(
                snapshot
                    .candidates
                    .iter()
                    .all(|candidate| !candidate.edit.replacement.contains('\u{fffd}'))
            );
        }
        drop(state);
    }

    async fn real_search_diagnostics(
        state: &ServerState,
        root: &Path,
    ) -> Vec<(u64, ToolInvocationServiceResolution)> {
        let bound = bound_fixture(root.to_path_buf());
        let mut results = Vec::new();
        for timeout_ms in [100, 1000] {
            let request = bcode_tool::ToolInvocationServiceRequest {
                invocation_id: String::new(),
                request_id: format!("diagnostic-{timeout_ms}"),
                route_id: None,
                interface_id: "filesystem-paths/v1".into(),
                operation: "search-paths".into(),
                payload: serde_json::json!({"request": {"search_query":"", "directory":"", "recursive":true, "timeout_ms":timeout_ms}}),
            };
            results.push((timeout_ms, route_nested(state, &bound, request, 1).await));
        }
        results
    }

    #[tokio::test]
    async fn real_composer_filesystem_resource_ignore_chain_and_disabled_route() {
        use bcode_plugin_sdk::composer::{
            ComposerContinuation, ComposerDocument, ComposerSnapshot, ComposerSnapshotState,
        };
        if isolated_git_fixture(
            "plugin_context::tests::real_composer_filesystem_resource_ignore_chain_and_disabled_route",
        ) {
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("workspace");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join(".gitignore"), "excluded.rs\n").unwrap();
        std::fs::write(root.join("excluded.rs"), "EXCLUDED_CONTENT_MARKER").unwrap();
        std::fs::write(root.join("文件 space.rs"), "VISIBLE_CONTENT_MARKER").unwrap();
        stage_fixture_paths(&root, &[".gitignore", "文件 space.rs"]);
        let root = root.canonicalize().unwrap();
        let state = Arc::new(real_composer_state(&temp.path().join("sessions"), true));
        let response = Box::pin(search_real_composer(&state, &root)).await.unwrap();
        assert!(response.error.is_none(), "{:?}", response.error);
        let snapshot: ComposerSnapshot = composer_snapshot(&response.payload);
        if snapshot.state != ComposerSnapshotState::Ready {
            let diagnostics = real_search_diagnostics(&state, &root).await;
            panic!(
                "real composer incomplete: {:?}; actual filesystem diagnostics: {diagnostics:?}",
                snapshot.state
            );
        }
        drop(state);
        assert_eq!(snapshot.state, ComposerSnapshotState::Ready);
        assert!(
            !snapshot
                .candidates
                .iter()
                .any(|candidate| candidate.label.contains("excluded.rs"))
        );
        let candidate = snapshot
            .candidates
            .iter()
            .find(|candidate| candidate.label.contains("文件 space.rs"))
            .unwrap();
        assert_eq!(candidate.continuation, ComposerContinuation::Finish);
        let document = ComposerDocument {
            document_id: "composer".into(),
            revision: 4,
            text: "Inspect @".into(),
            cursor: 9,
            selection: None,
        };
        let applied = candidate.edit.apply(&document).unwrap();
        assert_eq!(applied.text, "Inspect @\"文件 space.rs\"");
        let wire = String::from_utf8(response.payload).unwrap();
        assert!(!wire.contains("VISIBLE_CONTENT_MARKER"));
        assert!(!wire.contains("EXCLUDED_CONTENT_MARKER"));
        let disabled = Arc::new(real_composer_state(
            &temp.path().join("disabled-sessions"),
            false,
        ));
        let result = Box::pin(search_real_composer(&disabled, &root)).await;
        drop(disabled);
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn nested_declared_discovery_routes_through_bound_workspace_grant() {
        if isolated_git_fixture(
            "plugin_context::tests::nested_declared_discovery_routes_through_bound_workspace_grant",
        ) {
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let workspace = temp.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        std::fs::write(workspace.join("visible.rs"), "not read by discovery").unwrap();
        std::fs::write(workspace.join("visible-tracked.rs"), "also not read").unwrap();
        std::fs::write(workspace.join("visible-excluded.rs"), "also not read").unwrap();
        stage_fixture_paths(&workspace, &["visible.rs", "visible-tracked.rs"]);
        let xdg = PathBuf::from(std::env::var_os("XDG_CONFIG_HOME").unwrap());
        // Ignore rules suppress untracked paths, not paths already in the index.
        std::fs::write(xdg.join("git/ignore"), "visible-*.rs\n").unwrap();
        let state = bridge_state(&temp.path().join("sessions"));
        let bound = bound_fixture(workspace.canonicalize().unwrap());
        let request = bcode_tool::ToolInvocationServiceRequest {
            invocation_id: String::new(),
            request_id: "nested".into(),
            route_id: None,
            interface_id: "filesystem-paths/v1".into(),
            operation: "search-paths".into(),
            payload: serde_json::json!({"request": {"search_query":"visible", "directory":"", "recursive":true, "scope":"workspace", "timeout_ms":1000}}),
        };
        let result = route_nested(&state, &bound, request.clone(), 1).await;
        let ToolInvocationServiceResolution::Responded { payload } = result else {
            panic!("nested discovery did not respond: {result:?}");
        };
        assert_eq!(payload["state"], "complete", "{payload}");
        assert!(payload.to_string().contains("visible.rs"), "{payload}");
        assert!(
            payload.to_string().contains("visible-tracked.rs"),
            "{payload}"
        );
        assert!(
            !payload.to_string().contains("visible-excluded.rs"),
            "{payload}"
        );
        let mut undeclared = request;
        undeclared.operation = "write".into();
        assert!(matches!(
            route_nested(&state, &bound, undeclared, 1).await,
            ToolInvocationServiceResolution::Failed { .. }
        ));
        assert!(matches!(
            authorize_workspace(
                &state,
                &bound,
                frame(
                    serde_json::json!({"directory":"../", "recursive":true, "include_hidden":false})
                )
            )
            .await,
            ToolInvocationServiceResolution::Failed { .. }
        ));
        drop(state);
    }

    #[tokio::test]
    async fn resource_read_is_exact_confined_and_independently_authorized() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("workspace");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("resource.txt"), "must not be returned by host").unwrap();
        let state = bridge_state(&temp.path().join("sessions"));
        let mut bound = bound_fixture(root.canonicalize().unwrap());
        let payload = serde_json::json!({"path":"resource.txt"});
        let result = authorize_resource(&state, &bound, frame(payload.clone())).await;
        let ToolInvocationServiceResolution::Responded { payload: grant } = result else {
            panic!("resource authorization failed: {result:?}");
        };
        let grant = read_grant::<AuthorizeResourceEndpoint>(grant).unwrap();
        assert_eq!(grant.workspace_root, bound.root);
        assert_eq!(grant.path, "resource.txt");
        for path in ["", "../resource.txt", "/resource.txt", "missing", "."] {
            assert!(matches!(
                authorize_resource(&state, &bound, frame(serde_json::json!({"path":path}))).await,
                ToolInvocationServiceResolution::Failed { .. }
            ));
        }
        // A per-resource denial is evaluated, not discarded because discovery is allowed.
        bound
            .config
            .agent
            .entry("build".into())
            .or_default()
            .permission
            .read
            .insert(
                "*".into(),
                serde_json::from_value(serde_json::json!("deny")).unwrap(),
            );
        assert!(matches!(
            authorize_resource(&state, &bound, frame(payload)).await,
            ToolInvocationServiceResolution::Failed { .. }
        ));
        drop(state);
    }

    #[tokio::test]
    async fn plugin_calls_follow_the_tool_list_of_a_repository_skill() {
        let temp = tempfile::tempdir().unwrap();
        let state = bridge_state(&temp.path().join("sessions"));
        for (name, tool, allowed) in [("reading", "read", true), ("writing", "write", false)] {
            let root = temp.path().join(name);
            let skill = root.join(".bcode/skills").join(name);
            std::fs::create_dir_all(&skill).unwrap();
            std::fs::write(root.join("resource.txt"), "contents").unwrap();
            std::fs::write(
                skill.join("SKILL.md"),
                format!("---\nallowed-tools:\n  - category:{tool}\n---\nInstructions"),
            )
            .unwrap();
            let root = root.canonicalize().unwrap();
            let session = state
                .sessions
                .create_session(None, root.clone())
                .await
                .unwrap()
                .id;
            crate::session_operations::activate_skill(
                &state,
                session,
                bcode_skill_models::SkillId::new(name),
            )
            .await
            .unwrap();
            let mut bound = bound_fixture(root);
            bound.session = Some(session);
            let read = authorize_resource(
                &state,
                &bound,
                frame(serde_json::json!({"path":"resource.txt"})),
            )
            .await;
            let list = authorize_workspace(
                &state,
                &bound,
                frame(
                    serde_json::json!({"directory":"", "recursive":false, "include_hidden":false}),
                ),
            )
            .await;
            for result in [read, list] {
                assert_eq!(
                    matches!(result, ToolInvocationServiceResolution::Responded { .. }),
                    allowed,
                    "{name}: {result:?}"
                );
            }
        }
        drop(state);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn resource_symlink_aliases_are_denied_even_inside_workspace() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("workspace");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("target"), "contents").unwrap();
        std::os::unix::fs::symlink(root.join("target"), root.join("alias")).unwrap();
        let state = bridge_state(&temp.path().join("sessions"));
        let bound = bound_fixture(root.canonicalize().unwrap());
        assert!(matches!(
            authorize_resource(&state, &bound, frame(serde_json::json!({"path":"alias"}))).await,
            ToolInvocationServiceResolution::Failed { .. }
        ));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn symlinked_discovery_directory_cannot_escape_bound_root() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("workspace");
        let outside = temp.path().join("outside");
        std::fs::create_dir(&root).unwrap();
        std::fs::create_dir(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, root.join("escape")).unwrap();
        let state = bridge_state(&temp.path().join("sessions"));
        let bound = bound_fixture(root.canonicalize().unwrap());
        assert!(matches!(
            authorize_workspace(
                &state,
                &bound,
                frame(serde_json::json!({"directory":"escape", "recursive":true, "include_hidden":false}))
            )
            .await,
            ToolInvocationServiceResolution::Failed { .. }
        ));
    }

    #[tokio::test]
    async fn substitute_directories_grant_no_workspace_access() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("workspace");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("file"), "contents").unwrap();
        let root = root.canonicalize().unwrap();
        let state = bridge_state(&temp.path().join("sessions"));
        let mut bound = bound_fixture(root.clone());
        let listing =
            serde_json::json!({"directory":"", "recursive":false, "include_hidden":false});
        assert!(matches!(
            authorize_workspace(&state, &bound, frame(listing.clone())).await,
            ToolInvocationServiceResolution::Responded { .. }
        ));
        bound.workspace = false;
        assert!(matches!(
            authorize_workspace(&state, &bound, frame(listing)).await,
            ToolInvocationServiceResolution::Failed { .. }
        ));
        assert!(matches!(
            authorize_resource(&state, &bound, frame(serde_json::json!({"path":"file"}))).await,
            ToolInvocationServiceResolution::Failed { .. }
        ));
        let external = serde_json::json!({"path": root.join("file")});
        assert!(matches!(
            authorize_external_resource(&state, &bound, frame(external)).await,
            ToolInvocationServiceResolution::Failed { .. }
        ));
    }

    #[tokio::test]
    async fn external_resource_grants_are_exact_and_do_not_change_workspace_authority() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("workspace");
        std::fs::create_dir(&root).unwrap();
        let external = temp.path().join("index");
        std::fs::write(&external, "metadata").unwrap();
        let external = external.canonicalize().unwrap();
        let state = bridge_state(&temp.path().join("sessions"));
        let bound = bound_fixture(root.canonicalize().unwrap());
        let result = authorize_external_resource(
            &state,
            &bound,
            frame(serde_json::json!({"path": external.clone()})),
        )
        .await;
        let ToolInvocationServiceResolution::Responded { payload } = result else {
            panic!("authorized exact read")
        };
        let grant = read_grant::<AuthorizeResourceEndpoint>(payload).unwrap();
        assert_eq!(grant.workspace_root.join(&grant.path), external);
        assert_eq!(bound.root, root.canonicalize().unwrap());
        assert!(matches!(
            authorize_resource(
                &state,
                &bound,
                frame(serde_json::json!({"path":"../index"}))
            )
            .await,
            ToolInvocationServiceResolution::Failed { .. }
        ));
        for path in ["relative/index", "/tmp/../index"] {
            assert!(matches!(
                authorize_external_resource(
                    &state,
                    &bound,
                    frame(serde_json::json!({"path":path}))
                )
                .await,
                ToolInvocationServiceResolution::Failed { .. }
            ));
        }
        #[cfg(unix)]
        {
            let alias = temp.path().join("alias");
            std::os::unix::fs::symlink(&external, &alias).unwrap();
            assert!(matches!(
                authorize_external_resource(
                    &state,
                    &bound,
                    frame(serde_json::json!({"path":alias}))
                )
                .await,
                ToolInvocationServiceResolution::Failed { .. }
            ));
        }
        drop(state);
    }

    #[tokio::test]
    async fn dropping_context_registration_cancels_and_rejects_stale_reuse() {
        let temp = tempfile::tempdir().unwrap();
        let state = bridge_state(&temp.path().join("sessions"));
        let client = ClientId::new();
        let token = state
            .contextual_plugin_invocations
            .lock()
            .unwrap()
            .admit(client, "outer")
            .unwrap();
        let registration = Registration {
            state: &state,
            client,
            id: "outer".into(),
            cancellation: token.clone(),
        };
        drop(registration);
        assert!(token.is_cancelled());
        assert!(!cancel(&state, client, "outer"));
        assert!(
            state
                .contextual_plugin_invocations
                .lock()
                .unwrap()
                .admit(client, "outer")
                .is_none()
        );
        tokio::time::timeout(Duration::from_millis(100), wait_cancel(&token))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn forged_session_and_launch_roots_are_denied() {
        let temp = tempfile::tempdir().unwrap();
        let state = Arc::new(bridge_state(&temp.path().join("sessions")));
        let client = ClientId::new();
        state
            .set_client_runtime_context(
                client,
                Some(bcode_ipc::ClientRuntimeContext {
                    working_directory: Some(temp.path().canonicalize().unwrap()),
                    ..Default::default()
                }),
            )
            .await;
        let mut context = bcode_ipc::PluginServiceContext {
            agent_id: None,
            invocation_id: "outer".into(),
            workspace: bcode_plugin_sdk::WorkspaceContext {
                session_id: Some(SessionId::new().to_string()),
                launch_root: None,
            },
            deadline_ms: 1000,
        };
        assert!(
            bind(
                &state,
                client,
                &context,
                bcode_command::CommandWorkspaceRequirement::Required,
            )
            .await
            .is_err()
        );
        context.workspace.session_id = None;
        context.workspace.launch_root = Some(PathBuf::from("/"));
        assert!(
            bind(
                &state,
                client,
                &context,
                bcode_command::CommandWorkspaceRequirement::Required,
            )
            .await
            .is_err()
        );
        context.workspace.launch_root = Some(temp.path().canonicalize().unwrap());
        assert!(
            bind(
                &state,
                client,
                &context,
                bcode_command::CommandWorkspaceRequirement::Required,
            )
            .await
            .is_ok()
        );
        drop(state);
    }

    #[test]
    fn declared_nested_operations_fail_closed() {
        let valid_operations = |operations: &[String], operation: &str| {
            let mut service: bcode_plugin::PluginService =
                serde_json::from_value(serde_json::json!({"interface_id": "test/v1"})).unwrap();
            service.invocation_operations = operations.to_vec();
            service.permits_invocation(operation)
        };
        assert!(valid_operations(&["discover".into()], "discover"));
        assert!(!valid_operations(&[], "discover"));
        assert!(!valid_operations(&["discover".into()], "write"));
        assert!(!valid_operations(
            &["discover".into(), "discover".into()],
            "discover"
        ));
        assert!(!valid_operations(
            &[String::new(), "discover".into()],
            "discover"
        ));
        assert!(!valid_operations(&["discover\n".into()], "discover\n"));
    }

    #[test]
    fn explicit_route_denial_overrides_manifest_opt_in() {
        let key = route_policy_key("producer", "service/v1", "discover");
        let mut bound = BoundContext {
            id: "outer".into(),
            root: PathBuf::from("/workspace"),
            workspace: true,
            session: None,
            config: bcode_config::BcodeConfig::default(),
            agent: "build".into(),
            scope: bcode_plugin::PluginInvocationScope::Global,
        };
        assert!(route_policy_allows(
            &bound,
            "producer",
            "service/v1",
            "discover"
        ));
        bound
            .config
            .agent
            .entry("build".into())
            .or_default()
            .tools
            .insert(key, false);
        assert!(!route_policy_allows(
            &bound,
            "producer",
            "service/v1",
            "discover"
        ));
    }

    #[tokio::test]
    async fn roots_must_be_absolute_existing_directories() {
        assert!(canonical_directory(Path::new("relative")).await.is_err());
        assert!(
            canonical_directory(Path::new("/definitely-not-a-real-bcode-workspace"))
                .await
                .is_err()
        );
        let root = canonical_directory(&std::env::temp_dir()).await.unwrap();
        assert!(root.is_absolute());
        assert!(root.is_dir());
    }

    #[test]
    fn forged_nested_identity_denied_and_empty_identity_bound() {
        assert!(bound_identity("", "outer"));
        assert!(bound_identity("outer", "outer"));
        assert!(!bound_identity("another", "outer"));
    }

    #[test]
    fn contextual_deadlines_and_ids_are_bounded() {
        let mut context = bcode_ipc::PluginServiceContext {
            agent_id: None,
            invocation_id: "search".into(),
            workspace: bcode_plugin_sdk::WorkspaceContext::default(),
            deadline_ms: 1000,
        };
        assert!(valid_lifetime(&context));
        context.deadline_ms = 0;
        assert!(!valid_lifetime(&context));
        context.deadline_ms = 30_001;
        assert!(valid_lifetime(&context));
        context.deadline_ms = 900_000;
        assert!(valid_lifetime(&context));
        context.deadline_ms = 900_001;
        assert!(!valid_lifetime(&context));
        context.deadline_ms = 1;
        context.invocation_id = "forged\n".into();
        assert!(!valid_lifetime(&context));
    }
}

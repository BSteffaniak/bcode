#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Git worktree plugin for Bcode: model tools, palette commands and Atlas contributions, plus
//! terminal UI and a CLI with the `tui` feature.

mod atlas;
mod atlas_watch;
#[cfg(feature = "tui")]
mod cli;
#[cfg(feature = "tui")]
mod worktree_tui;
#[cfg(feature = "tui")]
pub use worktree_tui::worktree_tui_registry;

use bcode_command::{
    CommandAction, CommandContribution, CommandEffect, CommandOwner, CommandSurface,
    InvokeCommandRequest, InvokeCommandResponse,
};
use bcode_plugin_sdk::path::display;
use bcode_plugin_sdk::prelude::*;
use bcode_plugin_sdk::{
    InvocationHostPort, NestedServiceError, activation, notifications, tui_visual, worktree_host,
};
use bcode_tool::{
    ToolArtifact, ToolDefinition, ToolInvocationRequest, ToolInvocationResponse,
    ToolInvocationResult, ToolList,
};
use bcode_worktree_models::{WorktreeCreateRequest, WorktreeListRequest, WorktreeRemoveRequest};
use bmux_plugin_sdk::author::{self, Call, Declarations, Plugin};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::path::PathBuf;

const WORKTREE_PLUGIN_ID: &str = "bcode.worktree";
const WORKTREE_REQUEST_SCHEMA: &str = "bcode.worktree.request";
const WORKTREE_LIST_SCHEMA: &str = "bcode.worktree.list";
const WORKTREE_CREATE_SCHEMA: &str = "bcode.worktree.create_result";
const WORKTREE_REMOVE_SCHEMA: &str = "bcode.worktree.remove_result";
/// Atlas worktree node visual payloads.
const WORKTREE_NODE_SCHEMA: &str = "bcode.worktree.node";
/// The `[[visual_adapters]]` entry that renders worktree nodes on the Atlas plane.
const WORKTREE_NODE_ADAPTER: &str = "worktree-node-card";

/// The plugin's service provider: worktree tools, commands, Atlas contributions with their change
/// notifications, and Atlas node cards.
///
/// Runs concurrently: the Atlas notification watch stays open for as long as the host consumes
/// it, which an exclusively executed plugin could not serve beside its other calls.
#[derive(Default)]
pub struct WorktreePlugin {
    atlas: atlas_watch::AtlasWatch,
}

impl Plugin for WorktreePlugin {
    fn declare(d: &mut Declarations<Self>) {
        d.provide::<dyn bcode_tool::contract::v2::Tool>()
            .provide::<dyn bcode_command::contract::v1::Commands>()
            .provide::<dyn bcode_atlas_models::plugin::contract::v1::Atlas>()
            .provide::<dyn notifications::contract::v1::PluginNotificationProvider>()
            .provide::<dyn tui_visual::contract::v1::TuiVisualAdapter>()
            .extend::<activation::point::Point>();
    }

    fn deactivate(
        &self,
        _cx: &mut author::Deactivation,
    ) -> impl Future<Output = author::Result<()>> + Send {
        self.atlas.stop();
        std::future::ready(Ok(()))
    }
}

/// The worktree commands, contributed when the plugin activates.
impl activation::point::Behavior for WorktreePlugin {
    fn contributions(
        &self,
        _cx: &Call,
    ) -> impl Future<Output = author::Result<activation::ActivationContributions>> + Send {
        std::future::ready(activation::contributions(
            &worktree_command_contributions(),
            &[],
        ))
    }
}

/// The worktree tools.
impl bcode_tool::contract::v2::Tool for WorktreePlugin {
    fn list_tools(&self, _cx: &Call) -> impl Future<Output = author::Result<ToolList>> + Send {
        std::future::ready(Ok(list_tools()))
    }

    fn prepare_tool(
        &self,
        _cx: &Call,
        request: bcode_tool::ToolPreparationRequest,
    ) -> impl Future<Output = author::Result<bcode_tool::ToolPreparationResponse>> + Send {
        std::future::ready(
            prepare_tool(
                &request,
                [list_definition(), create_definition(), remove_definition()],
                worktree_policy_operation,
            )
            .map_err(author::Error::from),
        )
    }

    async fn invoke_tool(
        &self,
        cx: &Call,
        request: ToolInvocationRequest,
        events: bmux_plugin_sdk::typed_dispatch::TypedServiceEventSink<bcode_tool::ToolEvent>,
        _cancellation: bmux_plugin_sdk::ServiceCancellation,
    ) -> author::Result<ToolInvocationResponse> {
        let context = tool_service::invocation_context(
            cx,
            WORKTREE_PLUGIN_ID,
            ServiceEventEmitter::from_tool_events(events),
        )?;
        Ok(invoke_tool(&context, &request).await)
    }
}

/// The worktree commands. They are contributed at activation, so nothing lists them.
impl bcode_command::contract::v1::Commands for WorktreePlugin {
    fn list(
        &self,
        _cx: &Call,
    ) -> impl Future<Output = author::Result<bcode_command::CommandList>> + Send {
        std::future::ready(Err(author::Error::service(
            "unsupported_operation",
            "unsupported worktree command operation",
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

fn worktree_command_contributions() -> Vec<CommandContribution> {
    vec![
        worktree_command(
            "command.work-tree.list",
            "List Worktrees",
            "List Git worktrees for the current repository",
        ),
        worktree_command(
            "command.work-tree.createSession",
            "Create Session Worktree",
            "Create a worktree and move the current session into it, or open a new session there",
        ),
        worktree_command(
            "command.work-tree.attach",
            "Attach Worktree",
            "Attach current session to an existing worktree",
        ),
        worktree_command(
            "command.work-tree.remove",
            "Remove Worktree",
            "Remove a Git worktree",
        ),
    ]
}

fn worktree_command(id: &str, title: &str, description: &str) -> CommandContribution {
    CommandContribution {
        id: id.to_string(),
        title: title.to_string(),
        description: Some(description.to_string()),
        category: Some("worktree".to_string()),
        surfaces: std::collections::BTreeSet::from([CommandSurface::Palette]),
        slash: None,
        arguments: Vec::new(),
        session: bcode_command::CommandSessionRequirement::Optional,
        execution: bcode_command::CommandExecution::Normal,
        owner: CommandOwner::Plugin {
            plugin_id: "bcode.worktree".to_string(),
        },
        action: CommandAction::Plugin {
            plugin_id: "bcode.worktree".to_string(),
            command_id: id.to_string(),
        },
        caller_execution: false,
        workspace: bcode_command::CommandWorkspaceRequirement::Required,
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct WorktreePreparationDescriptor {
    #[serde(default)]
    cwd: Option<PathBuf>,
    /// The `path` argument, resolved against `cwd`: the worktree to create or remove.
    #[serde(default, alias = "remove_path")]
    path: Option<PathBuf>,
}

fn worktree_workspace_root(
    request: &bcode_tool::ToolPreparationRequest,
) -> Result<Option<PathBuf>, String> {
    let mut matching = request
        .host_context
        .iter()
        .filter(|entry| entry.schema == bcode_tool::TOOL_WORKSPACE_CONTEXT_SCHEMA);
    let Some(entry) = matching.next() else {
        return Ok(None);
    };
    if matching.next().is_some() {
        return Err("duplicate Worktree workspace host context".to_owned());
    }
    if entry.schema_version != bcode_tool::TOOL_WORKSPACE_CONTEXT_SCHEMA_VERSION {
        return Err(format!(
            "unsupported Worktree workspace host context version {}; expected {}",
            entry.schema_version,
            bcode_tool::TOOL_WORKSPACE_CONTEXT_SCHEMA_VERSION
        ));
    }
    let root = entry
        .payload
        .get("working_directory")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| "Worktree workspace host context working_directory is missing".to_owned())?;
    let root = PathBuf::from(root);
    if !root.is_absolute() {
        return Err("Worktree workspace working directory must be absolute".to_owned());
    }
    Ok(Some(root))
}

/// Tool arguments with blank optional values taken as not given. None of the worktree tool
/// fields has a meaningful empty value; required fields dropped this way are refused as missing.
fn without_blank_arguments(arguments: serde_json::Value) -> serde_json::Value {
    bcode_tool::arguments::without_blank_values(arguments, &[])
}

/// Parse a tool request from invocation arguments with blank optional values taken as not given.
fn invocation_arguments<T: serde::de::DeserializeOwned>(
    invocation: &ToolInvocationRequest,
) -> Result<T, serde_json::Error> {
    serde_json::from_value(without_blank_arguments(invocation.arguments.clone()))
}

fn worktree_preparation_descriptor(
    request: &bcode_tool::ToolPreparationRequest,
) -> Result<WorktreePreparationDescriptor, String> {
    let workspace_root = worktree_workspace_root(request)?;
    let arguments = without_blank_arguments(request.invocation.arguments.clone());
    let explicit_cwd = arguments
        .get("cwd")
        .and_then(serde_json::Value::as_str)
        .map(PathBuf::from);
    let cwd = match explicit_cwd {
        Some(path) if path.is_absolute() => Some(path),
        Some(path) => Some(
            workspace_root
                .as_ref()
                .ok_or_else(|| "Worktree relative cwd requires workspace host context".to_owned())?
                .join(path),
        ),
        None => workspace_root,
    };
    let path = arguments
        .get("path")
        .and_then(serde_json::Value::as_str)
        .map(PathBuf::from)
        .map(|path| {
            if path.is_absolute() {
                Ok(path)
            } else {
                cwd.as_ref()
                    .ok_or_else(|| "Worktree relative path requires a prepared cwd".to_owned())
                    .map(|cwd| cwd.join(path))
            }
        })
        .transpose()?;
    Ok(WorktreePreparationDescriptor { cwd, path })
}

fn worktree_policy_operation(
    request: &bcode_tool::ToolPreparationRequest,
    definition: &ToolDefinition,
) -> Result<bcode_plugin_sdk::ToolPolicyPreparation, String> {
    let descriptor = worktree_preparation_descriptor(request)?;
    let operation = match definition.name.as_str() {
        "worktree.list" => bcode_plugin_sdk::ToolPolicyOperation::ReadOnly,
        "worktree.create" => bcode_plugin_sdk::ToolPolicyOperation::Mutating,
        "worktree.remove" => bcode_plugin_sdk::ToolPolicyOperation::Write {
            paths: descriptor
                .path
                .as_ref()
                .map(|path| path.display().to_string())
                .into_iter()
                .collect(),
            category: "worktree.remove".to_owned(),
        },
        name => return Err(format!("unsupported worktree policy operation: {name}")),
    };
    let category = match definition.name.as_str() {
        "worktree.list" => "worktree.read",
        "worktree.create" => "worktree.create",
        "worktree.remove" => "worktree.remove",
        name => return Err(format!("unsupported worktree policy operation: {name}")),
    };
    Ok(
        bcode_plugin_sdk::ToolPolicyPreparation::new(definition.name != "worktree.list", operation)
            .with_identity(bcode_plugin_sdk::ToolPolicyIdentity {
                aliases: Vec::new(),
                compatibility_aliases: Vec::new(),
                capabilities: vec![category.to_owned()],
                permission_category: Some(category.to_owned()),
            })
            .with_descriptor(serde_json::to_value(descriptor).map_err(|error| error.to_string())?),
    )
}

fn invoke_command(request: &InvokeCommandRequest) -> author::Result<InvokeCommandResponse> {
    match request.command_id.as_str() {
        "command.work-tree.list" => list_worktrees_command(request),
        "command.work-tree.createSession"
        | "command.work-tree.attach"
        | "command.work-tree.remove" => Ok(command_route_response(request)),
        _ => Err(author::Error::service(
            "unknown_command",
            "unknown worktree command",
        )),
    }
}

fn list_worktrees_command(request: &InvokeCommandRequest) -> author::Result<InvokeCommandResponse> {
    let Some(cwd) = request
        .context
        .as_ref()
        .map(bcode_command::CommandInvocationContext::working_directory)
    else {
        return Err(author::Error::service(
            "worktree_cwd_required",
            "worktree commands require canonical working-directory context",
        ));
    };
    match bcode_worktree::list_worktrees(&cwd) {
        Ok(response) => {
            let mut lines = vec![format!(
                "Worktrees for {}",
                display(&response.repo_root, &cwd)
            )];
            lines.extend(response.worktrees.into_iter().map(|worktree| {
                let marker = if worktree.is_main { "main" } else { "linked" };
                let branch = worktree.branch.unwrap_or_else(|| "<detached>".to_owned());
                format!("* {marker} {branch} — {}", display(&worktree.path, &cwd))
            }));
            Ok(InvokeCommandResponse {
                success: true,
                message: Some("shown worktrees".to_string()),
                updated_model: None,
                updated_provider: None,
                updated_thinking: None,
                effects: vec![CommandEffect::AppendText {
                    text: lines.join("\n"),
                    format: bcode_command::CommandTextFormat::Markdown,
                }],
            })
        }
        Err(error) => Err(author::Error::service(
            "worktree_list_failed",
            error.to_string(),
        )),
    }
}

fn command_route_response(request: &InvokeCommandRequest) -> InvokeCommandResponse {
    InvokeCommandResponse {
        success: true,
        message: None,
        updated_model: None,
        updated_provider: None,
        updated_thinking: None,
        effects: vec![CommandEffect::OpenPluginSurface {
            surface_kind: request.command_id.clone(),
            instance_id: request.command_id.clone(),
            options: serde_json::to_value(&request.args).unwrap_or(serde_json::Value::Null),
        }],
    }
}

fn list_tools() -> ToolList {
    ToolList::with_runtime_stable_discovery(
        vec![list_definition(), create_definition(), remove_definition()],
        |tool| bcode_tool::ToolDiscoveryPolicy::new(tool.name == "worktree.list"),
    )
}

async fn invoke_tool(
    context: &NativeServiceContext,
    invocation: &ToolInvocationRequest,
) -> ToolInvocationResponse {
    let descriptor = match serde_json::from_value::<WorktreePreparationDescriptor>(
        invocation.preparation_descriptor.clone(),
    ) {
        Ok(descriptor) => descriptor,
        Err(error) => {
            return tool_error(format!("invalid Worktree preparation descriptor: {error}"));
        }
    };
    if context.cancellation.is_cancelled() {
        return tool_error("worktree tool cancelled".to_string());
    }
    let mut presentation = PrimaryPresentationPublisher::with_limits_and_cancellation(
        context.events.clone(),
        &invocation.tool_call_id,
        WORKTREE_PLUGIN_ID,
        WORKTREE_REQUEST_SCHEMA,
        1,
        bcode_tool::ToolPresentationRetention::RetainLatest,
        context.transient_progress_limits,
        context.cancellation.clone(),
    );
    let _ = presentation.replace(&worktree_request_payload(
        &invocation.name,
        &without_blank_arguments(invocation.arguments.clone()),
    ));
    match invocation.name.as_str() {
        "worktree.list" => invoke_list(invocation, &descriptor),
        "worktree.create" => invoke_create(invocation, &descriptor),
        "worktree.remove" => invoke_remove(&context.host, invocation, &descriptor).await,
        _ => ToolInvocationResponse {
            output: format!("unsupported worktree tool: {}", invocation.name),
            is_error: true,
            content: Vec::new(),
            full_output: None,
            result: None,
        },
    }
}

fn invoke_list(
    invocation: &ToolInvocationRequest,
    descriptor: &WorktreePreparationDescriptor,
) -> ToolInvocationResponse {
    let _request = match invocation_arguments::<WorktreeListRequest>(invocation) {
        Ok(request) => request,
        Err(error) => return tool_error(error.to_string()),
    };
    let Some(cwd) = descriptor.cwd.as_ref() else {
        return tool_error("worktree.list preparation descriptor is missing cwd".to_string());
    };
    match bcode_worktree::list_worktrees(cwd) {
        Ok(response) => json_tool_response_with_artifact(
            &response,
            &invocation.tool_call_id,
            "list",
            WORKTREE_LIST_SCHEMA,
            "Worktrees",
        ),
        Err(error) => tool_error(error.to_string()),
    }
}

fn invoke_create(
    invocation: &ToolInvocationRequest,
    descriptor: &WorktreePreparationDescriptor,
) -> ToolInvocationResponse {
    let mut request = match invocation_arguments::<WorktreeCreateRequest>(invocation) {
        Ok(request) => request,
        Err(error) => return tool_error(error.to_string()),
    };
    let Some(cwd) = descriptor.cwd.clone() else {
        return tool_error("worktree.create preparation descriptor is missing cwd".to_string());
    };
    request.cwd = Some(cwd.clone());
    if descriptor.path.is_some() {
        request.path.clone_from(&descriptor.path);
    }
    let config_paths = bcode_config::default_config_paths_from(&cwd);
    let config = match bcode_config::load_config_from_paths(&config_paths) {
        Ok(config) => config,
        Err(error) => return tool_error(error.to_string()),
    };
    match bcode_worktree::create_worktree(&config, &request, &cwd) {
        Ok(response) => json_tool_response_with_artifact(
            &response,
            &invocation.tool_call_id,
            "create",
            WORKTREE_CREATE_SCHEMA,
            "Worktree created",
        ),
        Err(error) => tool_error(error.to_string()),
    }
}

async fn invoke_remove(
    host: &InvocationHostPort,
    invocation: &ToolInvocationRequest,
    descriptor: &WorktreePreparationDescriptor,
) -> ToolInvocationResponse {
    let request = match invocation_arguments::<WorktreeRemoveRequest>(invocation) {
        Ok(request) => request,
        Err(error) => return tool_error(error.to_string()),
    };
    let Some(cwd) = descriptor.cwd.as_ref() else {
        return tool_error("worktree.remove preparation descriptor is missing cwd".to_string());
    };
    let Some(path) = descriptor.path.as_ref() else {
        return tool_error("worktree.remove preparation descriptor is missing path".to_string());
    };
    match remove_through_host(host, cwd, path, request.force).await {
        Ok(response) => json_tool_response_with_artifact(
            &response,
            &invocation.tool_call_id,
            "remove",
            WORKTREE_REMOVE_SCHEMA,
            "Worktree removed",
        ),
        Err(error) => tool_error(error),
    }
}

/// Ask the host to remove the worktree. Only the host knows whether a session uses it, so there
/// is no way around it when it cannot be asked.
async fn remove_through_host(
    host: &InvocationHostPort,
    cwd: &std::path::Path,
    path: &std::path::Path,
    force: bool,
) -> Result<worktree_host::RemoveResponse, String> {
    let text = |path: &std::path::Path| {
        path.to_str()
            .map(ToOwned::to_owned)
            .ok_or_else(|| format!("{} is not valid Unicode", path.display()))
    };
    let request = worktree_host::contract::client::RemoveRequest {
        request: worktree_host::RemoveRequest {
            cwd: text(cwd)?,
            path: text(path)?,
            force,
        },
    };
    host.invoke::<worktree_host::contract::client::RemoveEndpoint>(&request)
        .await
        .map_err(|error| match error {
            NestedServiceError::Failed { message, .. } => message,
            NestedServiceError::Unsupported => {
                "this host cannot tell which sessions use the worktree, so it was not removed"
                    .to_owned()
            }
            NestedServiceError::Cancelled => {
                "the call was cancelled; check whether the worktree still exists".to_owned()
            }
            NestedServiceError::Host(error) => {
                format!("the host did not answer; check whether the worktree still exists: {error}")
            }
        })
}

fn worktree_request_payload(operation: &str, arguments: &serde_json::Value) -> serde_json::Value {
    arguments.as_object().map_or_else(
        || json!({"operation": operation, "arguments": arguments}),
        |arguments| {
            let mut payload = arguments.clone();
            payload.insert(
                "operation".to_owned(),
                serde_json::Value::String(operation.to_owned()),
            );
            serde_json::Value::Object(payload)
        },
    )
}

fn list_definition() -> ToolDefinition {
    ToolDefinition {
        name: "worktree.list".to_string(),
        description: "List Git worktrees for the current repository.".to_string(),
        input_schema: json!({
            "type": "object",
            "properties": {
                "cwd": { "type": "string", "description": "Optional repository discovery directory" }
            }
        }),
    }
}

fn create_definition() -> ToolDefinition {
    ToolDefinition {
        name: "worktree.create".to_string(),
        description: "Create a Git worktree using Bcode worktree configuration. When its setup fails, the result still names the created worktree, with setup_failed and what to do in warnings.".to_string(),
        input_schema: json!({
            "type": "object",
            "required": ["name"],
            "properties": {
                "name": { "type": "string" },
                "cwd": { "type": "string" },
                "path": { "type": "string", "description": "Where to create the worktree, instead of the configured root. A relative path starts at cwd." },
                "branch": { "type": "string" },
                "new_branch": { "type": "string" },
                "base_ref": { "type": "string", "enum": ["auto", "default_branch", "head"] },
                "revision": { "type": "string", "description": "Exact commit to start from: a hash, tag, or stash entry such as stash@{0}. Use instead of branch and base_ref. Add detach for a worktree without a new branch." },
                "detach": { "type": "boolean" },
                "force": { "type": "boolean" },
                "no_setup": { "type": "boolean" }
            }
        }),
    }
}

fn remove_definition() -> ToolDefinition {
    ToolDefinition {
        name: "worktree.remove".to_string(),
        description: "Remove a registered Git worktree without deleting its branch. Refused while a session in it works, waits for an answer or is open in a client. Finished and idle sessions, such as settled delegated children, do not block; the result names those that lost their directory.".to_string(),
        input_schema: json!({
            "type": "object",
            "required": ["path"],
            "properties": {
                "cwd": { "type": "string" },
                "path": { "type": "string", "description": "The worktree to remove. A relative path starts at cwd." },
                "force": { "type": "boolean", "description": "Also discard uncommitted, ignored or unretained work. It does not override sessions that use the worktree." }
            }
        }),
    }
}

fn json_tool_response_with_artifact<T: Serialize>(
    value: &T,
    tool_call_id: &str,
    artifact_suffix: &str,
    schema: &str,
    title: &str,
) -> ToolInvocationResponse {
    match serde_json::to_string_pretty(value).and_then(|output| {
        let payload = serde_json::to_value(value)?;
        Ok((output, payload))
    }) {
        Ok((output, payload)) => ToolInvocationResponse {
            output,
            is_error: false,
            content: Vec::new(),
            full_output: None,
            result: Some(ToolInvocationResult::Artifact {
                artifact: ToolArtifact {
                    artifact_id: format!("{tool_call_id}-worktree-{artifact_suffix}"),
                    producer_plugin_id: WORKTREE_PLUGIN_ID.to_string(),
                    schema: schema.to_string(),
                    schema_version: 1,
                    tool_call_id: Some(tool_call_id.to_string()),
                    title: Some(title.to_string()),
                    metadata: payload,
                    refs: Vec::new(),
                },
            }),
        },
        Err(error) => tool_error(error.to_string()),
    }
}

const fn tool_error(output: String) -> ToolInvocationResponse {
    ToolInvocationResponse {
        output,
        is_error: true,
        content: Vec::new(),
        full_output: None,
        result: None,
    }
}

/// Return the plugin-owned local CLI contribution for bundled hosts.
#[cfg(feature = "tui")]
#[must_use]
pub fn cli_registration() -> bcode_plugin_sdk::StaticCliRegistration {
    cli::registration()
}

fn product_registrations() -> bcode_plugin_sdk::definition::ProductRegistrations {
    let registrations = bcode_plugin_sdk::definition::ProductRegistrations::default();
    #[cfg(feature = "tui")]
    let registrations = bcode_plugin_sdk::definition::ProductRegistrations {
        frontend: Some(worktree_tui_registry),
        cli: Some(cli::registration()),
        ..registrations
    };
    registrations
}

bcode_plugin_sdk::declared_plugin!(
    WorktreePlugin,
    manifest = include_str!("../bcode-plugin.toml"),
    provides = [
        (
            bcode_tool::contract::SERVICE_DESCRIPTOR,
            bcode_tool::bpdl::SERVICE_PACKAGES
        ),
        (
            bcode_command::contract::SERVICE_DESCRIPTOR,
            bcode_command::bpdl::SERVICE_PACKAGES
        ),
        (
            bcode_atlas_models::plugin::contract::SERVICE_DESCRIPTOR,
            bcode_atlas_models::plugin::bpdl::SERVICE_PACKAGES
        ),
        (
            notifications::contract::SERVICE_DESCRIPTOR,
            bcode_plugin_models::notification::bpdl::SERVICE_PACKAGES
        ),
        (
            tui_visual::contract::SERVICE_DESCRIPTOR,
            tui_visual::bpdl::SERVICE_PACKAGES
        ),
    ],
    frontend = product_registrations(),
);

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use bcode_plugin_sdk::definition::invocation_services::HostAnswer;
    use bcode_plugin_sdk::{InvocationHost, NestedCall, ServiceOutcome};
    use futures::executor::block_on;
    use std::path::Path;
    use worktree_host::contract::client::{RemoveEndpoint, RemoveRequest};

    fn workspace_context(path: &Path) -> Vec<bcode_tool::ToolHostContextEntry> {
        vec![bcode_tool::ToolHostContextEntry {
            schema: bcode_tool::TOOL_WORKSPACE_CONTEXT_SCHEMA.to_owned(),
            schema_version: bcode_tool::TOOL_WORKSPACE_CONTEXT_SCHEMA_VERSION,
            payload: serde_json::json!({"working_directory": path}),
        }]
    }

    #[test]
    fn worktree_owner_prepares_mixed_permission_policy() {
        for (definition, arguments, expected_permission) in [
            (list_definition(), serde_json::Value::Null, false),
            (
                create_definition(),
                serde_json::json!({"name": "feature"}),
                true,
            ),
            (
                remove_definition(),
                serde_json::json!({"path": "/tmp/worktree"}),
                true,
            ),
        ] {
            let request = bcode_tool::ToolPreparationRequest {
                invocation: bcode_tool::ToolInvocationDescriptor {
                    invocation_id: "call".to_owned(),
                    tool_name: definition.name.clone(),
                    arguments,
                },
                host_context: workspace_context(Path::new("/tmp/workspace")),
            };
            let policy = worktree_policy_operation(&request, &definition).expect("worktree policy");
            assert_eq!(policy.requires_permission, expected_permission);
            let descriptor =
                serde_json::from_value::<WorktreePreparationDescriptor>(policy.descriptor)
                    .expect("Worktree descriptor");
            assert_eq!(descriptor.cwd, Some(PathBuf::from("/tmp/workspace")));
            if definition.name == "worktree.remove" {
                assert_eq!(descriptor.path, Some(PathBuf::from("/tmp/worktree")));
                assert_eq!(
                    policy.operation,
                    bcode_plugin_sdk::ToolPolicyOperation::Write {
                        paths: vec!["/tmp/worktree".to_owned()],
                        category: "worktree.remove".to_owned(),
                    }
                );
            }
        }
    }

    #[test]
    fn worktree_preparation_preserves_explicit_cwd_precedence_and_resolves_remove_path() {
        let definition = remove_definition();
        let request = bcode_tool::ToolPreparationRequest {
            invocation: bcode_tool::ToolInvocationDescriptor {
                invocation_id: "call".to_owned(),
                tool_name: definition.name.clone(),
                arguments: serde_json::json!({
                    "cwd": "nested/repository",
                    "path": "../worktree"
                }),
            },
            host_context: workspace_context(Path::new("/tmp/workspace")),
        };

        let prepared =
            worktree_policy_operation(&request, &definition).expect("Worktree preparation");
        let descriptor =
            serde_json::from_value::<WorktreePreparationDescriptor>(prepared.descriptor)
                .expect("Worktree descriptor");

        assert_eq!(
            descriptor.cwd,
            Some(PathBuf::from("/tmp/workspace/nested/repository"))
        );
        assert_eq!(
            descriptor.path,
            Some(PathBuf::from(
                "/tmp/workspace/nested/repository/../worktree"
            ))
        );
        assert_eq!(
            prepared.operation,
            bcode_plugin_sdk::ToolPolicyOperation::Write {
                paths: vec!["/tmp/workspace/nested/repository/../worktree".to_owned()],
                category: "worktree.remove".to_owned(),
            }
        );
    }

    fn git(cwd: &Path, args: &[&str]) -> String {
        let output = std::process::Command::new("git")
            .args(args)
            .current_dir(cwd)
            .output()
            .expect("git should run");
        assert!(
            output.status.success(),
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_owned()
    }

    pub fn committed_repository() -> tempfile::TempDir {
        let repo = tempfile::tempdir().expect("repository directory");
        git(repo.path(), &["init", "--initial-branch", "main"]);
        git(repo.path(), &["config", "user.email", "bcode@example.test"]);
        git(repo.path(), &["config", "user.name", "Bcode Test"]);
        std::fs::write(repo.path().join("README.md"), "test\n").expect("readme");
        git(repo.path(), &["add", "README.md"]);
        git(repo.path(), &["commit", "-m", "initial"]);
        repo
    }

    fn create_invocation(arguments: serde_json::Value) -> ToolInvocationRequest {
        ToolInvocationRequest {
            tool_call_id: "call".to_owned(),
            name: "worktree.create".to_owned(),
            arguments,
            preparation_descriptor: serde_json::Value::Null,
        }
    }

    #[test]
    fn worktree_create_takes_blank_optional_arguments_as_not_given() {
        let repo = committed_repository();
        let workspaces = tempfile::tempdir().expect("worktree directory");
        let descriptor = WorktreePreparationDescriptor {
            cwd: Some(repo.path().to_path_buf()),
            path: None,
        };
        for (index, arguments) in [
            serde_json::json!({
                "name": "new-branch",
                "new_branch": "feature-new",
                "branch": "",
                "base_ref": "head",
                "detach": false,
                "no_setup": true,
            }),
            serde_json::json!({
                "name": "detached",
                "branch": " ",
                "new_branch": null,
                "base_ref": "head",
                "detach": true,
                "no_setup": true,
            }),
        ]
        .into_iter()
        .enumerate()
        {
            let path = workspaces.path().join(format!("worktree-{index}"));
            let mut arguments = arguments;
            arguments["path"] = serde_json::json!(path);
            arguments["cwd"] = serde_json::json!("");
            let response = invoke_create(&create_invocation(arguments), &descriptor);
            assert!(!response.is_error, "{}", response.output);
            assert!(path.join("README.md").is_file());
        }
        assert_eq!(
            git(
                &workspaces.path().join("worktree-0"),
                &["branch", "--show-current"]
            ),
            "feature-new"
        );
        assert_eq!(
            git(
                &workspaces.path().join("worktree-1"),
                &["branch", "--show-current"]
            ),
            ""
        );
    }

    #[cfg(unix)]
    #[test]
    fn worktree_create_names_the_worktree_when_its_setup_fails() {
        let repo = committed_repository();
        std::fs::write(
            repo.path().join("worktree.config.toml"),
            "postSetup = [\"exit 3\"]\n",
        )
        .expect("setup config");
        let descriptor = WorktreePreparationDescriptor {
            cwd: Some(repo.path().to_path_buf()),
            path: None,
        };
        let response = invoke_create(
            &create_invocation(serde_json::json!({"name": "half"})),
            &descriptor,
        );
        assert!(!response.is_error, "{}", response.output);
        let result: serde_json::Value = serde_json::from_str(&response.output).expect("JSON");
        assert!(Path::new(result["path"].as_str().expect("path")).is_dir());
        assert_eq!(result["branch"], "bcode/half");
        assert_eq!(result["setup_failed"], true);
        let warning = result["warnings"][0].as_str().expect("warning");
        assert!(warning.contains("`postSetup` command 1"), "{warning}");
    }

    #[test]
    fn worktree_create_and_remove_resolve_a_relative_path_alike() {
        let repo = committed_repository();
        let nested = repo.path().join("nested");
        std::fs::create_dir(&nested).expect("nested directory");
        let arguments = serde_json::json!({
            "name": "relative", "path": "../made", "base_ref": "head", "no_setup": true,
        });
        let descriptor = |definition: ToolDefinition| {
            worktree_preparation_descriptor(&bcode_tool::ToolPreparationRequest {
                invocation: bcode_tool::ToolInvocationDescriptor {
                    invocation_id: "call".to_owned(),
                    tool_name: definition.name,
                    arguments: arguments.clone(),
                },
                host_context: workspace_context(&nested),
            })
            .expect("preparation")
        };

        let created = invoke_create(
            &create_invocation(arguments.clone()),
            &descriptor(create_definition()),
        );
        assert!(!created.is_error, "{}", created.output);
        assert!(repo.path().join("made/README.md").is_file());

        // The host gets the path that was created and that the permission named.
        let made = nested.join("../made");
        let removed = remove_with_host(
            &serde_json::json!({"path": "../made", "force": true}),
            &descriptor(remove_definition()),
            move |request| {
                assert_eq!(std::path::Path::new(&request.path), made);
                assert!(request.force);
                Some(Ok(worktree_host::RemoveResponse {
                    path: request.path,
                    idle_sessions: vec![worktree_host::NamedSession {
                        id: "child".to_owned(),
                        title: Some("finished child".to_owned()),
                    }],
                    unreadable_sessions: Vec::new(),
                }))
            },
        );
        assert!(!removed.is_error, "{}", removed.output);
        assert!(removed.output.contains("finished child"));
        assert!(
            repo.path().join("made/README.md").is_file(),
            "the tool itself removes nothing"
        );
    }

    type Removal = Option<Result<worktree_host::RemoveResponse, String>>;

    /// A host that answers removals. Without an answer it does not know the service.
    struct RemovalHost<F>(F);

    impl<F> InvocationHost for RemovalHost<F>
    where
        F: Fn(worktree_host::RemoveRequest) -> Removal + Send + Sync + 'static,
    {
        fn call_service(&self, call: NestedCall) -> HostAnswer<ServiceOutcome> {
            let RemoveRequest { request } = call.read::<RemoveEndpoint>().expect("a removal");
            let answer = match (self.0)(request) {
                None => ServiceOutcome::Unsupported,
                Some(Ok(response)) => ServiceOutcome::answer::<RemoveEndpoint>(&response),
                Some(Err(message)) => ServiceOutcome::failed("worktree_has_session", message),
            };
            Box::pin(std::future::ready(answer))
        }
    }

    fn remove_with_host(
        arguments: &serde_json::Value,
        descriptor: &WorktreePreparationDescriptor,
        answer: impl Fn(worktree_host::RemoveRequest) -> Removal + Send + Sync + 'static,
    ) -> ToolInvocationResponse {
        let host = InvocationHostPort::serving(
            std::sync::Arc::new(RemovalHost(answer)),
            bcode_plugin_sdk::ServiceCancellation::default(),
        );
        block_on(invoke_remove(
            &host,
            &create_invocation(arguments.clone()),
            descriptor,
        ))
    }

    #[test]
    fn a_worktree_that_the_host_does_not_remove_stays() {
        let repo = committed_repository();
        let worktree = repo.path().join("feature");
        git(
            repo.path(),
            &["worktree", "add", "-q", "-b", "feature", "feature"],
        );
        let descriptor = WorktreePreparationDescriptor {
            cwd: Some(repo.path().to_path_buf()),
            path: Some(worktree.clone()),
        };
        let arguments = serde_json::json!({"path": "feature", "force": true});

        let refused = remove_with_host(&arguments, &descriptor, |_| {
            Some(Err("session \"fix\" is working".to_owned()))
        });
        assert!(refused.is_error);
        assert!(refused.output.contains("session \"fix\" is working"));

        let unknown = remove_with_host(&arguments, &descriptor, |_| None);
        assert!(unknown.is_error, "{}", unknown.output);
        let unavailable = block_on(invoke_remove(
            &InvocationHostPort::default(),
            &create_invocation(arguments),
            &descriptor,
        ));
        assert!(unavailable.is_error, "{}", unavailable.output);
        assert!(worktree.join("README.md").is_file());
    }

    #[test]
    fn worktree_create_still_refuses_conflicting_or_missing_arguments() {
        let repo = committed_repository();
        let descriptor = WorktreePreparationDescriptor {
            cwd: Some(repo.path().to_path_buf()),
            path: None,
        };
        let conflicting = invoke_create(
            &create_invocation(serde_json::json!({
                "name": "both",
                "branch": "main",
                "new_branch": "feature",
            })),
            &descriptor,
        );
        assert!(conflicting.is_error);
        assert!(conflicting.output.contains("either branch or new_branch"));

        let missing_name = invoke_create(
            &create_invocation(serde_json::json!({"name": "  ", "new_branch": "feature"})),
            &descriptor,
        );
        assert!(missing_name.is_error);
        assert!(missing_name.output.contains("name"));
    }

    #[test]
    fn worktree_preparation_takes_blank_cwd_and_path_as_not_given() {
        let definition = remove_definition();
        let request = bcode_tool::ToolPreparationRequest {
            invocation: bcode_tool::ToolInvocationDescriptor {
                invocation_id: "call".to_owned(),
                tool_name: definition.name,
                arguments: serde_json::json!({"cwd": "", "path": "  "}),
            },
            host_context: workspace_context(Path::new("/tmp/workspace")),
        };

        let descriptor = worktree_preparation_descriptor(&request).expect("preparation");

        assert_eq!(descriptor.cwd, Some(PathBuf::from("/tmp/workspace")));
        assert_eq!(descriptor.path, None);
    }

    #[test]
    fn worktree_relative_cwd_requires_workspace_context() {
        let definition = list_definition();
        let request = bcode_tool::ToolPreparationRequest {
            invocation: bcode_tool::ToolInvocationDescriptor {
                invocation_id: "call".to_owned(),
                tool_name: definition.name.clone(),
                arguments: serde_json::json!({"cwd": "repository"}),
            },
            host_context: Vec::new(),
        };

        let error = worktree_policy_operation(&request, &definition)
            .expect_err("relative cwd without workspace");

        assert!(error.contains("requires workspace host context"));
    }

    #[test]
    fn worktree_plugin_contributes_palette_commands_at_activation() {
        let contributed = futures::executor::block_on(activation::point::Behavior::contributions(
            &WorktreePlugin::default(),
            &Call::detached(),
        ))
        .expect("contributions");
        let mut registry = bcode_command::CommandRegistry::new();
        for command in contributed.commands {
            registry.register(serde_json::from_value(command).expect("command contribution"));
        }

        let commands = registry.commands_for_surface(&CommandSurface::Palette);

        assert!(commands.iter().any(|command| {
            command.id == "command.work-tree.list"
                && command.action
                    == CommandAction::Plugin {
                        plugin_id: "bcode.worktree".to_string(),
                        command_id: "command.work-tree.list".to_string(),
                    }
        }));
        assert!(
            commands
                .iter()
                .any(|command| command.id == "command.work-tree.createSession")
        );
        assert!(
            commands
                .iter()
                .any(|command| command.id == "command.work-tree.attach")
        );
        assert!(
            commands
                .iter()
                .any(|command| command.id == "command.work-tree.remove")
        );
    }
}

//! Agent tools: workflows exposed to models as `tool/v2` tools.
//!
//! | Tool | Purpose |
//! |---|---|
//! | `workflow.run` | Start a catalog workflow or an inline definition; optionally wait for it. |
//! | `workflow.spawn` | Inside an agent step: add child tasks under the step's task and join them. |
//! | `workflow.edit_plan` | Typed plan edits on steps that have not started. |
//! | `workflow.context` | The caller's run, step, inputs and upstream outputs; paginated run reads. |
//! | `workflow.signal` | Deliver a signal to a waiting step or task. |
//!
//! # Who is calling
//!
//! The host names the calling session in the tool's workspace context. A session an `agent`
//! step started is found through the step's task, which commits the session's id before
//! admitting a turn in it ([`caller`]); such a caller knows its run and step, `workflow.run`
//! starts child runs of its task (so the run's depth and descendant limits govern recursion),
//! and `workflow.spawn` adds tasks under it. Any other session starts top-level runs
//! associated with itself.
//!
//! # Addressing
//!
//! `workflow.signal` and `workflow.edit_plan` reach only runs the caller may address: runs in
//! the caller's own call tree, and runs associated with the calling session.
//!
//! # Policy
//!
//! `workflow.context` only reads and needs no permission. The others start or change work and
//! are mutating, under the permission category `workflow`.

mod caller;
mod exec;
mod schema;

use std::path::PathBuf;

use bcode_plugin_sdk::prelude::*;
use bcode_plugin_sdk::{ToolPolicyIdentity, ToolPolicyOperation, ToolPolicyPreparation};
use bcode_tool::{
    ToolDefinition, ToolDiscoveryPolicy, ToolInvocationRequest, ToolInvocationResponse, ToolList,
};
use bmux_plugin_sdk::author;
use serde::{Deserialize, Serialize};

use crate::host::WorkflowHost;

pub use caller::{Caller, find_caller};
pub use exec::ToolCall;

/// `workflow.run`.
pub const RUN: &str = "workflow.run";
/// `workflow.spawn`.
pub const SPAWN: &str = "workflow.spawn";
/// `workflow.edit_plan`.
pub const EDIT_PLAN: &str = "workflow.edit_plan";
/// `workflow.context`.
pub const CONTEXT: &str = "workflow.context";
/// `workflow.signal`.
pub const SIGNAL: &str = "workflow.signal";

/// The permission category of the tools that start or change work.
pub const CATEGORY: &str = "workflow";

/// Schema of the visual artifact a run result carries.
pub const RUN_ARTIFACT_SCHEMA: &str = "bcode.workflow.run";

/// Bytes of a successful result's JSON returned at most; a longer one is cut and followed by a
/// note saying so.
pub const MAX_OUTPUT_BYTES: usize = 64 * 1024;

/// Every tool's name.
pub const TOOLS: [&str; 5] = [RUN, SPAWN, EDIT_PLAN, CONTEXT, SIGNAL];

/// Definitions of every workflow tool.
#[must_use]
pub fn definitions() -> Vec<ToolDefinition> {
    TOOLS
        .iter()
        .map(|name| ToolDefinition {
            name: (*name).to_owned(),
            description: schema::description(name).to_owned(),
            input_schema: schema::input_schema(name),
        })
        .collect()
}

/// Whether `name` only reads.
#[must_use]
pub fn is_read_only(name: &str) -> bool {
    name == CONTEXT
}

/// Where an invocation comes from, carried from preparation to invocation.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Descriptor {
    /// The calling session, when the host named it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// The session's working directory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub working_directory: Option<PathBuf>,
}

#[derive(Debug, Deserialize)]
struct WorkspaceContext {
    working_directory: PathBuf,
    #[serde(default)]
    workspace_id: Option<String>,
}

/// The policy of one invocation and the descriptor that carries its caller.
fn prepare(
    request: &bcode_tool::ToolPreparationRequest,
    definition: &ToolDefinition,
) -> Result<ToolPolicyPreparation, String> {
    let workspace = request
        .host_context
        .iter()
        .find(|entry| {
            entry.schema == bcode_tool::TOOL_WORKSPACE_CONTEXT_SCHEMA
                && entry.schema_version == bcode_tool::TOOL_WORKSPACE_CONTEXT_SCHEMA_VERSION
        })
        .map(|entry| {
            serde_json::from_value::<WorkspaceContext>(entry.payload.clone())
                .map_err(|error| format!("invalid workspace context: {error}"))
        })
        .transpose()?;
    let descriptor = Descriptor {
        session_id: workspace
            .as_ref()
            .and_then(|workspace| workspace.workspace_id.clone()),
        working_directory: workspace
            .map(|workspace| workspace.working_directory)
            .filter(|directory| directory.is_absolute()),
    };
    let read_only = is_read_only(&definition.name);
    let operation = if read_only {
        ToolPolicyOperation::ReadOnly
    } else {
        ToolPolicyOperation::Mutating
    };
    Ok(ToolPolicyPreparation::new(!read_only, operation)
        .with_identity(ToolPolicyIdentity {
            aliases: Vec::new(),
            compatibility_aliases: Vec::new(),
            capabilities: Vec::new(),
            permission_category: Some(if read_only { "read" } else { CATEGORY }.to_owned()),
        })
        .with_descriptor(serde_json::to_value(descriptor).map_err(|error| error.to_string())?))
}

/// Run `call` on the hosted engine.
pub(crate) async fn run(hosted: &crate::host::Hosted, call: ToolCall) -> ToolInvocationResponse {
    exec::run(hosted, call).await
}

/// A failed invocation.
#[must_use]
pub fn failure(message: impl Into<String>) -> ToolInvocationResponse {
    ToolInvocationResponse {
        output: message.into(),
        is_error: true,
        content: Vec::new(),
        full_output: None,
        result: None,
    }
}

/// The tools offered to every session.
#[must_use]
pub fn list() -> ToolList {
    ToolList::with_runtime_stable_discovery(definitions(), |tool| {
        ToolDiscoveryPolicy::new(is_read_only(&tool.name))
    })
}

/// The policy of one call; its descriptor carries who calls.
///
/// # Errors
///
/// * `invalid_preparation` when no tool has the name or the workspace context is malformed.
pub fn prepare_call(
    request: &bcode_tool::ToolPreparationRequest,
) -> author::Result<bcode_tool::ToolPreparationResponse> {
    prepare_tool(request, definitions(), prepare).map_err(author::Error::from)
}

/// Run one call with `host`'s engine until `cancellation` is requested. A preparation
/// descriptor that cannot be read is treated as naming no session or working directory.
pub async fn invoke(
    host: Option<&WorkflowHost>,
    request: ToolInvocationRequest,
    cancellation: &bmux_plugin_sdk::ServiceCancellation,
) -> ToolInvocationResponse {
    let Some(host) = host else {
        return failure("workflows are not available: the workflow engine is not hosted here");
    };
    let call = ToolCall {
        descriptor: serde_json::from_value(request.preparation_descriptor).unwrap_or_default(),
        tool_call_id: request.tool_call_id,
        name: request.name,
        arguments: request.arguments,
    };
    host.call_tool(call, cancellation).await
}

#[cfg(test)]
mod tests;

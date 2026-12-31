//! Model-callable read-only BMUX context inspection tool (`bmux.context`).

use bcode_plugin_sdk::prelude::*;
use bcode_plugin_sdk::{ToolPolicyIdentity, ToolPolicyOperation, ToolPolicyPreparation};
use bcode_tool::{
    ToolArtifact, ToolDefinition, ToolInvocationRequest, ToolInvocationResponse,
    ToolInvocationResult, ToolList, ToolPreparationRequest, ToolPreparationResponse,
};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::PLUGIN_ID;
use crate::context::{BmuxRuntime, validate_selector};
use crate::contract::{
    BmuxPaneAgent, BmuxSession, BmuxTab, Capabilities, EnvironmentContext, ServerAvailability,
};

/// Tool name exposed by `bcode.bmux`.
pub const BMUX_CONTEXT_TOOL: &str = "bmux.context";
/// Artifact schema for structured `bmux.context` tool results.
pub const BMUX_CONTEXT_ARTIFACT_SCHEMA: &str = "bcode.bmux.context";

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct ContextToolArguments {
    include_live: Option<bool>,
    session: Option<String>,
    target: Option<String>,
}

/// Prepared arguments validated during `prepare_tool`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct PreparedContextArguments {
    include_live: bool,
    #[serde(default)]
    session: Option<String>,
    #[serde(default)]
    target: Option<String>,
}

/// Structured payload returned by `bmux.context`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BmuxContextSnapshot {
    /// Environment-derived BMUX context (redacted of secret tokens).
    pub environment: EnvironmentContext,
    /// Capabilities exposed by this BMUX plugin.
    pub capabilities: Capabilities,
    /// Live BMUX CLI/server availability, when `include_live` was requested.
    pub availability: Option<ServerAvailability>,
    /// Live BMUX sessions (empty when unavailable or `include_live` is false).
    pub sessions: Vec<BmuxSession>,
    /// Whether additional sessions were omitted by bounds.
    pub sessions_truncated: bool,
    /// Live BMUX tabs (empty when unavailable or `include_live` is false).
    pub tabs: Vec<BmuxTab>,
    /// Whether additional tabs were omitted by bounds.
    pub tabs_truncated: bool,
    /// Live BMUX pane agent states (empty when unavailable or `include_live` is false).
    pub pane_agents: Vec<BmuxPaneAgent>,
    /// Whether additional pane agent entries were omitted by bounds.
    pub pane_agents_truncated: bool,
}

/// Runtime-stable tool list exposed by `bcode.bmux`.
#[must_use]
pub fn list_tools() -> ToolList {
    ToolList::with_runtime_stable_discovery(vec![context_definition()], |_tool| {
        bcode_tool::ToolDiscoveryPolicy::new(true)
    })
}

/// Definition of the `bmux.context` read-only tool.
#[must_use]
pub fn context_definition() -> ToolDefinition {
    ToolDefinition {
        name: BMUX_CONTEXT_TOOL.to_owned(),
        description: "Inspect optional BMUX terminal/runtime context and, when BMUX is available \
                      and running, list BMUX sessions, tabs, and pane agent statuses. Degrades \
                      gracefully when BMUX is not installed or not running."
            .to_owned(),
        input_schema: json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "include_live": {
                    "type": "boolean",
                    "description": "When true (default), also probe the local bmux CLI for server availability, sessions, tabs, and pane agents."
                },
                "session": {
                    "type": "string",
                    "description": "Optional BMUX session name or UUID to filter listed tabs."
                },
                "target": {
                    "type": "string",
                    "description": "Optional BMUX target name to query instead of the current/default runtime."
                }
            }
        }),
    }
}

/// Validate and prepare a `bmux.context` tool call as a read-only operation.
///
/// # Errors
///
/// Returns a [`bcode_plugin_sdk::ServiceResponse`] error if the tool name or arguments are invalid.
pub fn prepare(
    request: &ToolPreparationRequest,
) -> Result<ToolPreparationResponse, bcode_plugin_sdk::ServiceResponse> {
    prepare_tool(request, [context_definition()], |request, definition| {
        if definition.name != BMUX_CONTEXT_TOOL {
            return Err(format!("unsupported bmux tool: {}", definition.name));
        }
        let prepared = parse_arguments(&request.invocation.arguments)?;
        Ok(
            ToolPolicyPreparation::new(false, ToolPolicyOperation::ReadOnly)
                .with_identity(ToolPolicyIdentity {
                    aliases: Vec::new(),
                    compatibility_aliases: Vec::new(),
                    capabilities: vec!["bmux.read".to_owned()],
                    permission_category: Some("bmux.read".to_owned()),
                })
                .with_descriptor(
                    serde_json::to_value(prepared).map_err(|error| error.to_string())?,
                ),
        )
    })
}

/// Execute a prepared `bmux.context` tool invocation.
#[must_use]
pub fn invoke(runtime: &BmuxRuntime, request: &ToolInvocationRequest) -> ToolInvocationResponse {
    if request.name != BMUX_CONTEXT_TOOL {
        return tool_error(format!("unsupported bmux tool: {}", request.name));
    }
    let prepared = if request.preparation_descriptor.is_null() {
        match parse_arguments(&request.arguments) {
            Ok(parsed) => parsed,
            Err(error) => return tool_error(error),
        }
    } else {
        match serde_json::from_value::<PreparedContextArguments>(
            request.preparation_descriptor.clone(),
        ) {
            Ok(parsed) => parsed,
            Err(error) => {
                return tool_error(format!("invalid bmux preparation descriptor: {error}"));
            }
        }
    };

    let environment = runtime.detect_environment();
    let capabilities = crate::context::plugin_capabilities();
    let snapshot = if prepared.include_live {
        let target = prepared.target.as_deref();
        let availability = runtime.probe_server_availability(target);
        if availability.server_running {
            let sessions_res =
                runtime.list_sessions_with_availability(target, availability.clone());
            let tabs_res = runtime.list_tabs_with_availability(
                prepared.session.as_deref(),
                target,
                availability.clone(),
            );
            let agents_res =
                runtime.list_pane_agents_with_availability(target, availability.clone());
            BmuxContextSnapshot {
                environment,
                capabilities,
                availability: Some(availability),
                sessions: sessions_res.sessions,
                sessions_truncated: sessions_res.truncated,
                tabs: tabs_res.tabs,
                tabs_truncated: tabs_res.truncated,
                pane_agents: agents_res.panes,
                pane_agents_truncated: agents_res.truncated,
            }
        } else {
            BmuxContextSnapshot {
                environment,
                capabilities,
                availability: Some(availability),
                sessions: Vec::new(),
                sessions_truncated: false,
                tabs: Vec::new(),
                tabs_truncated: false,
                pane_agents: Vec::new(),
                pane_agents_truncated: false,
            }
        }
    } else {
        BmuxContextSnapshot {
            environment,
            capabilities,
            availability: None,
            sessions: Vec::new(),
            sessions_truncated: false,
            tabs: Vec::new(),
            tabs_truncated: false,
            pane_agents: Vec::new(),
            pane_agents_truncated: false,
        }
    };

    match serde_json::to_string_pretty(&snapshot).and_then(|output| {
        let metadata = serde_json::to_value(&snapshot)?;
        Ok((output, metadata))
    }) {
        Ok((output, metadata)) => ToolInvocationResponse {
            output,
            is_error: false,
            content: Vec::new(),
            full_output: None,
            result: Some(ToolInvocationResult::Artifact {
                artifact: ToolArtifact {
                    artifact_id: format!("{}-bmux-context", request.tool_call_id),
                    producer_plugin_id: PLUGIN_ID.to_owned(),
                    schema: BMUX_CONTEXT_ARTIFACT_SCHEMA.to_owned(),
                    schema_version: 1,
                    tool_call_id: Some(request.tool_call_id.clone()),
                    title: Some("BMUX context".to_owned()),
                    metadata,
                    refs: Vec::new(),
                },
            }),
        },
        Err(error) => tool_error(format!("failed to encode bmux context: {error}")),
    }
}

fn parse_arguments(arguments: &serde_json::Value) -> Result<PreparedContextArguments, String> {
    let cleaned = if arguments.is_null() {
        json!({})
    } else {
        bcode_tool::arguments::without_blank_values(arguments.clone(), &[])
    };
    let parsed: ContextToolArguments = serde_json::from_value(cleaned)
        .map_err(|error| format!("invalid bmux.context arguments: {error}"))?;
    let session = parsed
        .session
        .as_deref()
        .map(|value| validate_selector("session", value))
        .transpose()?;
    let target = parsed
        .target
        .as_deref()
        .map(|value| validate_selector("target", value))
        .transpose()?;
    Ok(PreparedContextArguments {
        include_live: parsed.include_live.unwrap_or(true),
        session,
        target,
    })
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

//! Model-callable BMUX context inspection tool (`bmux.context`).
//!
//! Environment-only inspection (`include_live: false`, the default) is read-only and requires no
//! permission prompt. Live CLI inspection (`include_live: true`) spawns external `bmux`
//! subprocesses and therefore requires explicit authorization prior to execution.

use bcode_plugin_sdk::prelude::*;
use bcode_plugin_sdk::{ToolPolicyIdentity, ToolPolicyOperation, ToolPolicyPreparation};
use bcode_tool::{
    ToolArtifact, ToolDefinition, ToolInvocationRequest, ToolInvocationResponse,
    ToolInvocationResult, ToolList, ToolPreparationRequest, ToolPreparationResponse,
};
use bmux_plugin_sdk::ServiceCancellation;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::PLUGIN_ID;
use crate::context::{BmuxRuntime, RuntimeError, validate_selector};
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

/// Per-query live list result preserving truncation, byte-limit, and secret-safe failure state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BmuxListResult<T> {
    /// Retrieved entries (empty when unavailable, failed, or not queried).
    pub items: Vec<T>,
    /// Whether additional entries were omitted by entry-count or byte-limit bounds.
    pub truncated: bool,
    /// Whether CLI stdout exceeded the per-command byte limit.
    pub output_truncated: bool,
    /// Normalized, secret-safe diagnostic if this query failed.
    pub error: Option<String>,
}

impl<T> Default for BmuxListResult<T> {
    fn default() -> Self {
        Self {
            items: Vec::new(),
            truncated: false,
            output_truncated: false,
            error: None,
        }
    }
}

impl<T> BmuxListResult<T> {
    const fn has_failure(&self) -> bool {
        self.error.is_some() || self.output_truncated
    }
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
    /// True when one or more live queries failed or hit output byte limits.
    pub partial_failure: bool,
    /// Live BMUX sessions query result.
    pub sessions: BmuxListResult<BmuxSession>,
    /// Live BMUX tabs query result.
    pub tabs: BmuxListResult<BmuxTab>,
    /// Live BMUX pane agent states query result.
    pub pane_agents: BmuxListResult<BmuxPaneAgent>,
}

/// Runtime-stable tool list exposed by `bcode.bmux`.
#[must_use]
pub fn list_tools() -> ToolList {
    ToolList::with_runtime_stable_discovery(vec![context_definition()], |_tool| {
        bcode_tool::ToolDiscoveryPolicy::new(true)
    })
}

/// Definition of the `bmux.context` tool.
#[must_use]
pub fn context_definition() -> ToolDefinition {
    ToolDefinition {
        name: BMUX_CONTEXT_TOOL.to_owned(),
        description: "Inspect optional BMUX terminal/runtime environment context (read-only by \
                      default). Set `include_live: true` to invoke the local `bmux` CLI (requires \
                      authorization) to list BMUX sessions, tabs, and pane agent statuses; \
                      degrades cleanly when BMUX is not installed or not running."
            .to_owned(),
        input_schema: json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "include_live": {
                    "type": "boolean",
                    "description": "When false (default), inspects environment context only without spawning `bmux`. When true, invokes the `bmux` CLI to query live sessions, tabs, and pane agents (requires authorization)."
                },
                "session": {
                    "type": "string",
                    "description": "Optional BMUX session name or UUID to filter listed tabs when `include_live` is true."
                },
                "target": {
                    "type": "string",
                    "description": "Optional BMUX target name to query instead of the current/default runtime when `include_live` is true."
                }
            }
        }),
    }
}

/// Validate and prepare a `bmux.context` tool call.
///
/// Environment-only inspection (`include_live: false`, the default) prepares as `ReadOnly`
/// (`requires_permission = false`). Live CLI inspection (`include_live: true`) requires explicit
/// authorization (`requires_permission = true`, `Mutating`) before spawning external `bmux`
/// processes.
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
        let (requires_permission, operation, capability) = if prepared.include_live {
            (true, ToolPolicyOperation::Mutating, "bmux.inspect_live")
        } else {
            (false, ToolPolicyOperation::ReadOnly, "bmux.read")
        };
        Ok(ToolPolicyPreparation::new(requires_permission, operation)
            .with_identity(ToolPolicyIdentity {
                aliases: Vec::new(),
                compatibility_aliases: Vec::new(),
                capabilities: vec![capability.to_owned()],
                permission_category: Some(capability.to_owned()),
            })
            .with_descriptor(serde_json::to_value(prepared).map_err(|error| error.to_string())?))
    })
}

/// Execute a prepared `bmux.context` tool invocation with cancellation propagation.
#[must_use]
pub fn invoke(
    runtime: &BmuxRuntime,
    request: &ToolInvocationRequest,
    cancellation: &ServiceCancellation,
) -> ToolInvocationResponse {
    if request.name != BMUX_CONTEXT_TOOL {
        return tool_error(format!("unsupported bmux tool: {}", request.name));
    }
    if cancellation.is_cancelled() {
        return tool_error("bmux tool cancelled".to_owned());
    }
    let prepared = match decode_prepared(request) {
        Ok(parsed) => parsed,
        Err(error) => return tool_error(error),
    };

    let snapshot = match collect_snapshot(runtime, &prepared, cancellation) {
        Ok(snapshot) => snapshot,
        Err(RuntimeError::Cancelled) => return tool_error("bmux tool cancelled".to_owned()),
        Err(RuntimeError::InvalidRequest(msg)) => return tool_error(msg),
    };

    encode_snapshot(&snapshot, &request.tool_call_id)
}

fn decode_prepared(request: &ToolInvocationRequest) -> Result<PreparedContextArguments, String> {
    if request.preparation_descriptor.is_null() {
        parse_arguments(&request.arguments)
    } else {
        serde_json::from_value::<PreparedContextArguments>(request.preparation_descriptor.clone())
            .map_err(|error| format!("invalid bmux preparation descriptor: {error}"))
    }
}

fn collect_snapshot(
    runtime: &BmuxRuntime,
    prepared: &PreparedContextArguments,
    cancellation: &ServiceCancellation,
) -> Result<BmuxContextSnapshot, RuntimeError> {
    let environment = runtime.detect_environment();
    let capabilities = crate::context::plugin_capabilities();
    if !prepared.include_live {
        return Ok(BmuxContextSnapshot {
            environment,
            capabilities,
            availability: None,
            partial_failure: false,
            sessions: BmuxListResult::default(),
            tabs: BmuxListResult::default(),
            pane_agents: BmuxListResult::default(),
        });
    }

    let target = prepared.target.as_deref();
    let sessions_res = runtime.list_sessions_validated(target, cancellation)?;
    let availability = sessions_res.availability;
    let sessions = BmuxListResult {
        items: sessions_res.sessions,
        truncated: sessions_res.truncated,
        output_truncated: sessions_res.output_truncated,
        error: sessions_res.query_error,
    };
    if !availability.server_running {
        return Ok(BmuxContextSnapshot {
            environment,
            capabilities,
            availability: Some(availability),
            partial_failure: sessions.has_failure(),
            sessions,
            tabs: BmuxListResult::default(),
            pane_agents: BmuxListResult::default(),
        });
    }

    let tabs_res =
        runtime.list_tabs_validated(prepared.session.as_deref(), target, cancellation)?;
    let tabs = BmuxListResult {
        items: tabs_res.tabs,
        truncated: tabs_res.truncated,
        output_truncated: tabs_res.output_truncated,
        error: follow_up_error(
            tabs_res.query_error,
            &tabs_res.availability,
            "bmux list-tabs",
        ),
    };
    let agents_res = runtime.list_pane_agents_validated(target, cancellation)?;
    let pane_agents = BmuxListResult {
        items: agents_res.panes,
        truncated: agents_res.truncated,
        output_truncated: agents_res.output_truncated,
        error: follow_up_error(
            agents_res.query_error,
            &agents_res.availability,
            "bmux agents status",
        ),
    };
    let partial_failure = sessions.has_failure() || tabs.has_failure() || pane_agents.has_failure();

    Ok(BmuxContextSnapshot {
        environment,
        capabilities,
        availability: Some(availability),
        partial_failure,
        sessions,
        tabs,
        pane_agents,
    })
}

/// Ensure any unavailable follow-up query surfaces an allowlisted error even if `query_error` was
/// omitted, so follow-up CLI/server failures can never appear as valid empty lists.
fn follow_up_error(
    query_error: Option<String>,
    availability: &ServerAvailability,
    operation: &str,
) -> Option<String> {
    if query_error.is_some() {
        return query_error;
    }
    if !availability.cli_available || !availability.server_running {
        return Some(
            availability
                .unavailable_reason
                .clone()
                .unwrap_or_else(|| format!("{operation} unavailable")),
        );
    }
    None
}

fn encode_snapshot(snapshot: &BmuxContextSnapshot, tool_call_id: &str) -> ToolInvocationResponse {
    match serde_json::to_string_pretty(snapshot).and_then(|output| {
        let metadata = serde_json::to_value(snapshot)?;
        Ok((output, metadata))
    }) {
        Ok((output, metadata)) => ToolInvocationResponse {
            output,
            is_error: false,
            content: Vec::new(),
            full_output: None,
            result: Some(ToolInvocationResult::Artifact {
                artifact: ToolArtifact {
                    artifact_id: format!("{tool_call_id}-bmux-context"),
                    producer_plugin_id: PLUGIN_ID.to_owned(),
                    schema: BMUX_CONTEXT_ARTIFACT_SCHEMA.to_owned(),
                    schema_version: 1,
                    tool_call_id: Some(tool_call_id.to_owned()),
                    title: Some("BMUX context".to_owned()),
                    metadata,
                    refs: Vec::new(),
                },
            }),
        },
        Err(error) => tool_error(format!("failed to encode bmux context: {error}")),
    }
}

/// Parse and validate `bmux.context` arguments without stripping blank strings.
///
/// Blank selector values (`""` or whitespace-only) are preserved and rejected by
/// [`validate_selector`] rather than silently changing the target or dropping the session filter.
fn parse_arguments(arguments: &serde_json::Value) -> Result<PreparedContextArguments, String> {
    let raw = if arguments.is_null() {
        json!({})
    } else {
        arguments.clone()
    };
    let parsed: ContextToolArguments = serde_json::from_value(raw)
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
        include_live: parsed.include_live.unwrap_or(false),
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

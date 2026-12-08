//! Transport-neutral contracts used to prepare, execute, authorize, and present tool invocations.
//!
//! These types deliberately describe mechanism rather than tool domains. Authorization fact kinds,
//! preparation descriptors, and contribution payloads are opaque to the runtime and are
//! interpreted only by the tool owner and host adapters that understand them.

use serde::{Deserialize, Serialize};
use std::num::{NonZeroU64, NonZeroUsize};

/// Runtime options controlling neutral tool scheduling.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolExecutionOptions {
    /// Whether approved invocations from one provider batch may overlap.
    pub parallel: bool,
    /// Optional maximum number of invocations that may execute concurrently.
    ///
    /// `None` allows every approved call in the provider batch to overlap.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_concurrency: Option<NonZeroUsize>,
    /// Maximum duration of one side-effect-free preparation operation, in milliseconds.
    pub preparation_timeout_ms: NonZeroU64,
}

impl Default for ToolExecutionOptions {
    fn default() -> Self {
        Self {
            parallel: true,
            max_concurrency: None,
            preparation_timeout_ms: NonZeroU64::new(30_000).expect("thirty thousand is non-zero"),
        }
    }
}

/// Tool-owner-produced fact routed to an authorization coordinator.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolAuthorizationFact {
    /// Tool-owner-defined fact namespace.
    pub namespace: String,
    /// Version of the fact schema named by `namespace`.
    pub schema_version: u32,
    /// Tool-owner-defined action within `namespace`.
    pub action: String,
    /// Optional opaque resource identity relevant to the action.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resource: Option<String>,
    /// Opaque structured metadata for authorization adapters that understand this fact.
    #[serde(default, skip_serializing_if = "serde_json::Value::is_null")]
    pub metadata: serde_json::Value,
}

/// Transport-free identity and arguments for one requested tool invocation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolInvocationDescriptor {
    /// Provider-assigned call identifier.
    pub invocation_id: String,
    /// Registered tool name.
    pub tool_name: String,
    /// Opaque JSON arguments supplied by the provider.
    pub arguments: serde_json::Value,
}

/// Opaque host context made available during side-effect-free preparation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolHostContextEntry {
    /// Host-owned context schema.
    pub schema: String,
    /// Version of `schema` used by `payload`.
    pub schema_version: u32,
    /// Opaque context interpreted only by adapters that understand `schema`.
    pub payload: serde_json::Value,
}

/// Host-context schema containing invocation-scoped nested service routes.
pub const TOOL_INVOCATION_SERVICE_ROUTES_SCHEMA: &str = "bcode.tool.service-routes";
/// Host-context schema containing the invocation workspace selected by the host.
pub const TOOL_WORKSPACE_CONTEXT_SCHEMA: &str = "bcode.workspace-context";
/// Current workspace host-context schema version.
pub const TOOL_WORKSPACE_CONTEXT_SCHEMA_VERSION: u32 = 1;
/// Host-context schema containing an optional host-managed invocation artifact root.
pub const TOOL_ARTIFACT_CONTEXT_SCHEMA: &str = "bcode.artifact-context";
/// Current artifact host-context schema version.
pub const TOOL_ARTIFACT_CONTEXT_SCHEMA_VERSION: u32 = 1;
/// Host-context schema identifying the exact Bcode runtime serving the invocation.
pub const TOOL_BCODE_RUNTIME_CONTEXT_SCHEMA: &str = "bcode.runtime-context";
/// Current Bcode runtime host-context schema version.
pub const TOOL_BCODE_RUNTIME_CONTEXT_SCHEMA_VERSION: u32 = 1;

/// Exact Bcode runtime identity offered to commands a tool starts.
///
/// Commands that invoke Bcode use these facts to reach the daemon artifact and state
/// location serving the invocation instead of whichever `bcode` a search path resolves.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolBcodeRuntimeContext {
    /// Absolute path of the exact Bcode executable serving this daemon.
    pub executable: std::path::PathBuf,
    /// Absolute directory whose `bcode` entry resolves to `executable`, when available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cli_directory: Option<std::path::PathBuf>,
    /// Absolute state root served by the daemon.
    pub state_root: std::path::PathBuf,
    /// Single explicit configuration file that faithfully reproduces the session's
    /// configuration, when one exists.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_file: Option<std::path::PathBuf>,
    /// Session that owns the invocation.
    pub session_id: String,
}

/// Host-context schema identifying the session, agent profile, and model serving an invocation.
pub const TOOL_SESSION_RUNTIME_CONTEXT_SCHEMA: &str = "bcode.session-runtime";
/// Current session runtime host-context schema version.
pub const TOOL_SESSION_RUNTIME_CONTEXT_SCHEMA_VERSION: u32 = 1;

/// Session runtime selection in effect when the host prepares an invocation.
///
/// These are descriptive facts for tool owners; they never confer authority. Optional
/// fields are absent when the host has not resolved them for the invocation. Readers
/// ignore fields they do not recognize so later versions of this schema may add facts.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolSessionRuntimeContext {
    /// Session that owns the invocation.
    pub session_id: String,
    /// Agent profile identifier selected for the turn, such as `build` or `plan`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
    /// Model-provider plugin selected for the turn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_plugin_id: Option<String>,
    /// Provider-neutral model identifier selected for the turn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_id: Option<String>,
}

impl ToolSessionRuntimeContext {
    /// Encode this context as a host-context entry.
    #[must_use]
    pub fn host_context_entry(&self) -> ToolHostContextEntry {
        ToolHostContextEntry {
            schema: TOOL_SESSION_RUNTIME_CONTEXT_SCHEMA.to_owned(),
            schema_version: TOOL_SESSION_RUNTIME_CONTEXT_SCHEMA_VERSION,
            payload: serde_json::to_value(self).unwrap_or(serde_json::Value::Null),
        }
    }

    /// Find and decode the session runtime context among preparation host-context entries.
    ///
    /// Returns `None` when no entry with a supported schema version is present or the
    /// payload does not decode.
    #[must_use]
    pub fn from_host_context(entries: &[ToolHostContextEntry]) -> Option<Self> {
        entries
            .iter()
            .find(|entry| {
                entry.schema == TOOL_SESSION_RUNTIME_CONTEXT_SCHEMA
                    && entry.schema_version == TOOL_SESSION_RUNTIME_CONTEXT_SCHEMA_VERSION
            })
            .and_then(|entry| serde_json::from_value(entry.payload.clone()).ok())
    }
}

/// Opaque host-issued nested service route available to a prepared invocation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolInvocationServiceRoute {
    /// Opaque route identifier supplied back on service requests.
    pub route_id: String,
    /// Versioned service interface reachable through this route.
    pub interface_id: String,
    /// Operations permitted through this route.
    pub operations: Vec<String>,
}

/// Request to prepare one invocation without performing its side effects.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolPreparationRequest {
    /// Transport-free invocation identity and arguments.
    pub invocation: ToolInvocationDescriptor,
    /// Opaque host context available to the tool owner.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub host_context: Vec<ToolHostContextEntry>,
}

/// Neutral preparation data returned by the tool owner.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolPreparationResponse {
    /// Facts that a host authorization coordinator must evaluate before invocation.
    #[serde(default)]
    pub authorization: Vec<ToolAuthorizationFact>,
    /// Opaque tool-owner-defined descriptor passed back during invocation.
    #[serde(default, skip_serializing_if = "serde_json::Value::is_null")]
    pub descriptor: serde_json::Value,
}

/// Fully prepared invocation passed from neutral orchestration to an invoker adapter.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreparedToolInvocation {
    /// Transport-free invocation identity and arguments.
    pub invocation: ToolInvocationDescriptor,
    /// Tool-owner-produced preparation data.
    pub preparation: ToolPreparationResponse,
}

/// Caller-bound per-spawn authorization for normalized literal process facts.
/// This service grants admission only; it never executes a process or accepts shell text.
pub const PROCESS_ADMISSION_INTERFACE_ID: &str = "bcode.process-admission/v1";
/// Authorize one fully constructed process operation before spawn.
pub const OP_AUTHORIZE_PROCESS: &str = "authorize";
/// Normalized per-request web admission; unknown hosts reject without network effects.
pub const WEB_ADMISSION_INTERFACE_ID: &str = "bcode.web-admission/v1";
/// Admit one normalized URL before opening a connection.
pub const OP_AUTHORIZE_WEB: &str = "authorize";

/// Opaque nested service request issued by an active invocation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolInvocationServiceRequest {
    /// Invocation that owns the request.
    pub invocation_id: String,
    /// Producer-assigned request identifier.
    pub request_id: String,
    /// Opaque host-issued route identifier obtained during preparation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub route_id: Option<String>,
    /// Versioned service interface identifier.
    pub interface_id: String,
    /// Operation within `interface_id`.
    pub operation: String,
    /// Opaque service request payload.
    pub payload: serde_json::Value,
}

/// Terminal result of one nested invocation service request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ToolInvocationServiceResolution {
    /// The routed service returned an opaque response payload.
    Responded { payload: serde_json::Value },
    /// The owning invocation or turn was cancelled.
    Cancelled,
    /// No host service supports the interface and operation.
    Unsupported,
    /// The routed service failed.
    Failed { code: String, message: String },
}

/// Bounded artifact write requested by an active invocation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolArtifactWriteRequest {
    /// Invocation that owns the artifact.
    pub invocation_id: String,
    /// Producer-assigned artifact identifier unique within the invocation.
    pub artifact_id: String,
    /// Artifact content type.
    pub content_type: String,
    /// Complete artifact bytes. Host sinks enforce their configured bound.
    pub bytes: Vec<u8>,
    /// Opaque producer metadata.
    #[serde(default, skip_serializing_if = "serde_json::Value::is_null")]
    pub metadata: serde_json::Value,
}

/// Terminal result of a bounded host artifact write.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ToolArtifactWriteResolution {
    /// The host persisted the complete artifact and returned an opaque reference.
    Written {
        artifact_id: String,
        byte_len: u64,
        reference: serde_json::Value,
    },
    /// The owning invocation or turn was cancelled.
    Cancelled,
    /// The artifact exceeded the host sink's configured bound.
    TooLarge { max_bytes: u64 },
    /// The artifact sink failed.
    Failed { code: String, message: String },
}

#[cfg(test)]
mod tests {
    use super::*;
    use bcode_tool_models::{
        ToolContributionEvent, ToolContributionOperation, ToolContributionPersistence,
    };

    #[test]
    fn execution_options_omit_unlimited_concurrency_and_preserve_explicit_limit() {
        let unlimited = serde_json::to_value(ToolExecutionOptions::default())
            .expect("unlimited execution options should encode");
        assert!(
            !unlimited
                .as_object()
                .expect("options object")
                .contains_key("max_concurrency")
        );

        let limited = serde_json::to_value(ToolExecutionOptions {
            max_concurrency: NonZeroUsize::new(8),
            ..ToolExecutionOptions::default()
        })
        .expect("limited execution options should encode");
        assert_eq!(limited["max_concurrency"], 8);
        let decoded: ToolExecutionOptions = serde_json::from_value(unlimited)
            .expect("omitted concurrency should decode as unlimited");
        assert_eq!(decoded.max_concurrency, None);
    }

    #[test]
    fn contribution_payload_round_trips_without_renderer_knowledge() {
        let contribution = ToolContributionEvent {
            invocation_id: "invoke-1".to_string(),
            contribution_id: "view-1".to_string(),
            sequence: 3,
            producer_id: "synthetic-producer".to_string(),
            schema: "example.unknown/v7".to_string(),
            schema_version: 7,
            operation: ToolContributionOperation::Upsert,
            persistence: ToolContributionPersistence::Durable,
            artifact: None,
            payload: serde_json::json!({"opaque": [1, 2, 3]}),
        };

        let encoded = serde_json::to_value(&contribution).expect("contribution should serialize");
        let decoded: ToolContributionEvent =
            serde_json::from_value(encoded).expect("contribution should deserialize");

        assert_eq!(decoded, contribution);
    }
}

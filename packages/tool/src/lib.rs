#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Model-callable tool contract types for Bcode.

pub mod contracts;
pub mod interaction;

pub use bcode_tool_models::arguments;
pub use bcode_tool_models::client_tool;
pub use bcode_tool_models::{
    ToolContributionArtifact, ToolContributionEnvelope, ToolContributionEvent,
    ToolContributionOperation, ToolContributionPersistence, ToolContributionPlacement,
    ToolExchangeRequest, ToolExchangeResolution, ToolExchangeResolutionEvent,
    ToolExchangeResponsePolicy, ToolInvocationInput, ToolInvocationInputResolution,
    ToolInvocationLifecycleEvent, ToolInvocationLifecycleStage, ToolPresentationIdentity,
    ToolPresentationRetention, ToolPresentationScopeState, ToolPresentationUpdate,
    ToolPresentationUpdateError, ToolPresentationUpdateScope,
};
pub use contracts::{
    OP_AUTHORIZE_PROCESS, OP_AUTHORIZE_WEB, PROCESS_ADMISSION_INTERFACE_ID, PreparedToolInvocation,
    TOOL_ARTIFACT_CONTEXT_SCHEMA, TOOL_ARTIFACT_CONTEXT_SCHEMA_VERSION,
    TOOL_BCODE_RUNTIME_CONTEXT_SCHEMA, TOOL_BCODE_RUNTIME_CONTEXT_SCHEMA_VERSION,
    TOOL_INVOCATION_SERVICE_ROUTES_SCHEMA, TOOL_SESSION_RUNTIME_CONTEXT_SCHEMA,
    TOOL_SESSION_RUNTIME_CONTEXT_SCHEMA_VERSION, TOOL_WORKSPACE_CONTEXT_SCHEMA,
    TOOL_WORKSPACE_CONTEXT_SCHEMA_VERSION, ToolArtifactWriteRequest, ToolArtifactWriteResolution,
    ToolAuthorizationFact, ToolBcodeRuntimeContext, ToolExecutionOptions, ToolHostContextEntry,
    ToolInvocationDescriptor, ToolInvocationServiceRequest, ToolInvocationServiceResolution,
    ToolInvocationServiceRoute, ToolPreparationRequest, ToolPreparationResponse,
    ToolSessionRuntimeContext, WEB_ADMISSION_INTERFACE_ID,
};

pub use interaction::{
    InteractionControlId, InteractionController, InteractionInput, InteractionNavigation,
    InteractionOutput, InteractionValue,
};
use serde::{Deserialize, Serialize};

/// Plugin service interface for model-callable tools.
pub const TOOL_SERVICE_INTERFACE_ID: &str = "bcode.tool/v1";

/// Operation for listing tools provided by a plugin.
pub const OP_LIST_TOOLS: &str = "list_tools";

/// Operation for preparing a tool without performing side effects.
pub const OP_PREPARE_TOOL: &str = "prepare_tool";

/// Operation for invoking a tool.
pub const OP_INVOKE_TOOL: &str = "invoke_tool";

/// List tools request.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListToolsRequest {}

/// List tools response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolList {
    pub tools: Vec<ToolDefinition>,
    /// Argument-independent discovery policy. Missing entries are unknown, not permissive.
    #[serde(default)]
    pub discovery: std::collections::BTreeMap<String, ToolDiscoveryPolicy>,
    /// Optional cache contract. Missing or unknown policies require fresh discovery.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_policy: Option<ToolListCachePolicy>,
}

/// Plugin-owned catalog freshness contract, independent of invocation authorization.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolListCachePolicy {
    /// Only version 1 is understood by current hosts.
    pub version: u32,
    /// True promises definitions and discovery policy are immutable for this loaded
    /// runtime, including its resolved configuration and credential snapshot.
    /// Plugins with changing definitions must leave this false or omit the policy.
    pub runtime_stable: bool,
}

/// Plugin-owned discovery facts, never a substitute for invocation authorization.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolDiscoveryPolicy {
    /// Compatibility boundary for argument-independent discovery.
    pub version: u32,
    /// True only when every invocation is read-only.
    pub read_only: bool,
    /// Declared capabilities, including `ask_user` for user-question tools.
    pub capabilities: Vec<String>,
}

impl ToolList {
    /// Attach argument-independent policies supplied by the owning plugin.
    #[must_use]
    pub fn with_discovery(
        tools: Vec<ToolDefinition>,
        policy: impl Fn(&ToolDefinition) -> ToolDiscoveryPolicy,
    ) -> Self {
        let discovery = tools
            .iter()
            .map(|tool| (tool.name.clone(), policy(tool)))
            .collect();
        Self {
            tools,
            discovery,
            cache_policy: None,
        }
    }

    /// Declare immutable definitions and discovery facts for the loaded runtime.
    /// Do not use when configuration, credentials, or plugin state can change them.
    #[must_use]
    pub fn with_runtime_stable_discovery(
        tools: Vec<ToolDefinition>,
        policy: impl Fn(&ToolDefinition) -> ToolDiscoveryPolicy,
    ) -> Self {
        let mut list = Self::with_discovery(tools, policy);
        list.cache_policy = Some(ToolListCachePolicy {
            version: 1,
            runtime_stable: true,
        });
        list
    }

    /// Whether the host understands an explicit runtime-stability promise.
    #[must_use]
    pub fn is_runtime_stable(&self) -> bool {
        self.cache_policy
            .as_ref()
            .is_some_and(|policy| policy.version == 1 && policy.runtime_stable)
    }
}

impl ToolDiscoveryPolicy {
    /// Declare a tool's conservative read-only classification without preparing an invocation.
    #[must_use]
    pub const fn new(read_only: bool) -> Self {
        Self {
            version: 1,
            read_only,
            capabilities: Vec::new(),
        }
    }

    /// Whether these known discovery facts permit exposure under the supplied restrictions.
    #[must_use]
    pub fn allows(&self, read_only: bool, allow_user_questions: bool) -> bool {
        self.version == 1
            && (!read_only || self.read_only)
            && (allow_user_questions
                || !self
                    .capabilities
                    .iter()
                    .any(|capability| capability == "ask_user"))
    }
}

#[cfg(test)]
mod discovery_tests {
    use super::*;

    #[test]
    fn discovery_policy_is_versioned_and_restrictive() {
        let mut policy = ToolDiscoveryPolicy::new(false);
        assert!(policy.allows(false, false));
        assert!(!policy.allows(true, false));
        policy.capabilities.push("ask_user".into());
        assert!(!policy.allows(false, false));
        assert!(policy.allows(false, true));
        policy.version = 2;
        assert!(!policy.allows(false, true));
        let legacy: ToolList = serde_json::from_value(serde_json::json!({"tools":[]})).unwrap();
        assert!(legacy.discovery.is_empty());
    }
}

/// Model-callable tool definition.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolDefinition {
    pub name: String,
    pub description: String,
    pub input_schema: serde_json::Value,
}

/// Compatibility alias declared by the tool provider that owns the real tool.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ToolCompatibilityAlias {
    /// Source ecosystem that defined the alias, such as `claude` or `opencode`.
    pub ecosystem: String,
    /// Tool name used by that ecosystem.
    pub name: String,
}

impl ToolCompatibilityAlias {
    /// Create a compatibility alias.
    #[must_use]
    pub fn new(ecosystem: impl Into<String>, name: impl Into<String>) -> Self {
        Self {
            ecosystem: ecosystem.into(),
            name: name.into(),
        }
    }
}

/// Unresolved tool reference from a policy source such as skill frontmatter.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum UnresolvedToolReference {
    /// Raw tool reference without source-ecosystem context.
    Raw { value: String },
    /// Compatibility alias scoped to a source ecosystem.
    CompatibilityAlias { ecosystem: String, name: String },
}

impl UnresolvedToolReference {
    /// Create a raw unresolved reference.
    #[must_use]
    pub fn raw(value: impl Into<String>) -> Self {
        Self::Raw {
            value: value.into(),
        }
    }

    /// Create an ecosystem-scoped compatibility alias.
    #[must_use]
    pub fn compatibility_alias(ecosystem: impl Into<String>, name: impl Into<String>) -> Self {
        Self::CompatibilityAlias {
            ecosystem: ecosystem.into(),
            name: name.into(),
        }
    }
}

/// Strict selector produced by resolving an unresolved tool reference.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ResolvedToolSelector {
    /// Exact model-callable tool name.
    ToolName { name: String },
    /// Policy alias declared by exactly one tool provider.
    Alias { alias: String },
    /// Compatibility alias declared by exactly one tool provider.
    CompatibilityAlias { ecosystem: String, name: String },
    /// Permission category.
    PermissionCategory { category: String },
    /// Declarative tool capability.
    Capability { capability: String },
}

/// Candidate returned for ambiguous tool reference resolution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolResolutionCandidate {
    /// Candidate model-callable tool name.
    pub tool_name: String,
    /// Human-readable reason this candidate matched.
    pub matched_by: String,
}

/// Resolution result for a tool reference.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ToolReferenceResolution {
    /// The reference resolved to a strict selector.
    Resolved { selector: ResolvedToolSelector },
    /// The reference matched multiple possible tools.
    Ambiguous {
        reference: UnresolvedToolReference,
        candidates: Vec<ToolResolutionCandidate>,
    },
    /// The reference did not match any known tool metadata.
    Unknown { reference: UnresolvedToolReference },
}

/// Tool invocation request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolInvocationRequest {
    pub tool_call_id: String,
    pub name: String,
    pub arguments: serde_json::Value,
    /// Opaque tool-owner-produced descriptor returned by preparation.
    #[serde(default, skip_serializing_if = "serde_json::Value::is_null")]
    pub preparation_descriptor: serde_json::Value,
}

/// Tool invocation response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolInvocationResponse {
    pub output: String,
    pub is_error: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub content: Vec<ToolResultContent>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub full_output: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<ToolInvocationResult>,
}

/// Opaque artifact produced by a tool plugin and rendered by visual adapters.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolArtifact {
    pub artifact_id: String,
    pub producer_plugin_id: String,
    pub schema: String,
    pub schema_version: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "serde_json::Value::is_null")]
    pub metadata: serde_json::Value,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub refs: Vec<ToolArtifactRef>,
}

/// Reference to plugin-owned artifact bytes or structured sidecar data.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolArtifactRef {
    pub key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub storage_uri: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub byte_len: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<serde_json::Value>,
}

/// Semantic tool result values that UI layers can render without parsing text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ToolInvocationResult {
    Text { text: String },
    Json { value: String },
    Artifact { artifact: Box<ToolArtifact> },
}

/// Structured model-visible tool result content.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ToolResultContent {
    Text { text: String },
    Image { image: ImageContent },
    ImageRef { image: ImageRefContent },
}

/// Model-visible image reference returned by a tool.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageRefContent {
    pub path: String,
    pub mime_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifact_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reference_key: Option<String>,
    #[serde(default)]
    pub metadata: ImageMetadata,
}

/// Model-visible image content returned by a tool.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageContent {
    pub mime_type: String,
    pub data_base64: String,
    #[serde(default)]
    pub metadata: ImageMetadata,
}

/// Image metadata useful for diagnostics and transcript display.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageMetadata {
    #[serde(default)]
    pub width: Option<u32>,
    #[serde(default)]
    pub height: Option<u32>,
    #[serde(default)]
    pub byte_len: Option<u64>,
    #[serde(default)]
    pub source_path: Option<String>,
}

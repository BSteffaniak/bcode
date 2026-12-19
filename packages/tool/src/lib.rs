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
    OP_AUTHORIZE_WEB, PreparedToolInvocation, TOOL_ARTIFACT_CONTEXT_SCHEMA,
    TOOL_ARTIFACT_CONTEXT_SCHEMA_VERSION, TOOL_BCODE_RUNTIME_CONTEXT_SCHEMA,
    TOOL_BCODE_RUNTIME_CONTEXT_SCHEMA_VERSION, TOOL_INVOCATION_SERVICE_ROUTES_SCHEMA,
    TOOL_SESSION_RUNTIME_CONTEXT_SCHEMA, TOOL_SESSION_RUNTIME_CONTEXT_SCHEMA_VERSION,
    TOOL_WORKSPACE_CONTEXT_SCHEMA, TOOL_WORKSPACE_CONTEXT_SCHEMA_VERSION, ToolArtifactWriteRequest,
    ToolArtifactWriteResolution, ToolBcodeRuntimeContext, ToolExecutionOptions,
    ToolInvocationServiceRequest, ToolInvocationServiceResolution, ToolInvocationServiceRoute,
    ToolSessionRuntimeContext, WEB_ADMISSION_INTERFACE_ID,
};

pub use interaction::{
    InteractionControlId, InteractionController, InteractionInput, InteractionNavigation,
    InteractionOutput, InteractionValue,
};
use serde::{Deserialize, Serialize};

/// The tool contract generated from `bpdl/tool.bpdl`.
#[allow(
    clippy::all,
    clippy::pedantic,
    clippy::nursery,
    clippy::cargo,
    missing_docs,
    unreachable_pub
)]
pub mod bpdl {
    include!(concat!(env!("OUT_DIR"), "/tool.rs"));
}

/// Interface identity, operations and endpoints of the generated contract.
pub use bpdl::tool as contract;

/// The admission contracts generated from `bpdl/admission.bpdl`: what a running invocation
/// asks its host to authorize over its service bridge.
#[allow(
    clippy::all,
    clippy::pedantic,
    clippy::nursery,
    clippy::cargo,
    missing_docs,
    unreachable_pub
)]
pub mod admission {
    include!(concat!(env!("OUT_DIR"), "/admission.rs"));
}
pub use bpdl::tool::{
    ImageContent, ImageMetadata, ImageRefContent, ToolArtifact, ToolArtifactRef,
    ToolAuthorizationFact, ToolDefinition, ToolDiscoveryPolicy, ToolHostContextEntry,
    ToolInvocationDescriptor, ToolInvocationRequest, ToolInvocationResponse, ToolInvocationResult,
    ToolList, ToolListCachePolicy, ToolPreparationRequest, ToolPreparationResponse,
    ToolResultContent,
};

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

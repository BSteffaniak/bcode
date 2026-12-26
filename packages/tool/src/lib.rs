#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Model-callable tool contract types for Bcode.

pub mod contracts;
pub mod interaction;

pub use bcode_tool_models::arguments;
pub use bcode_tool_models::client_tool;
pub use bcode_tool_models::{
    TOOL_ARTIFACT_OUTPUT_LINES_KEY, ToolContributionArtifact, ToolContributionEnvelope,
    ToolContributionEvent, ToolContributionOperation, ToolContributionPersistence,
    ToolContributionPlacement, ToolExchangeRequest, ToolExchangeResolution,
    ToolExchangeResolutionEvent, ToolExchangeResponsePolicy, ToolInvocationInput,
    ToolInvocationInputResolution, ToolInvocationLifecycleEvent, ToolInvocationLifecycleStage,
    ToolPresentationIdentity, ToolPresentationRetention, ToolPresentationScopeState,
    ToolPresentationUpdate, ToolPresentationUpdateError, ToolPresentationUpdateScope,
};
pub use contracts::{
    PreparedToolInvocation, TOOL_ARTIFACT_CONTEXT_SCHEMA, TOOL_ARTIFACT_CONTEXT_SCHEMA_VERSION,
    TOOL_BCODE_RUNTIME_CONTEXT_SCHEMA, TOOL_BCODE_RUNTIME_CONTEXT_SCHEMA_VERSION,
    TOOL_INVOCATION_SERVICE_ROUTES_SCHEMA, TOOL_SESSION_RUNTIME_CONTEXT_SCHEMA,
    TOOL_SESSION_RUNTIME_CONTEXT_SCHEMA_VERSION, TOOL_WORKSPACE_CONTEXT_SCHEMA,
    TOOL_WORKSPACE_CONTEXT_SCHEMA_VERSION, ToolArtifactWriteRequest, ToolArtifactWriteResolution,
    ToolBcodeRuntimeContext, ToolExecutionOptions, ToolInvocationServiceRequest,
    ToolInvocationServiceResolution, ToolInvocationServiceRoute, ToolSessionRuntimeContext,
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

/// The most paths a host answers for in one `read-admission/v1` request.
pub const READ_ADMISSION_MAX_PATHS: usize = 4_096;

/// The paths a `read-admission/v1` request asks for, or `None` when it is not one that a host
/// answers: another operation, too many paths, or a path that is not absolute.
///
/// Browser builds, which host no tools, generate no request types and lack this function.
#[cfg(not(target_arch = "wasm32"))]
#[must_use]
pub fn read_admission_paths(request: &ToolInvocationServiceRequest) -> Option<Vec<String>> {
    use admission::read_admission;
    if request.interface_id != read_admission::INTERFACE_ID_STR
        || request.operation != read_admission::OP_SELECT.as_str()
    {
        return None;
    }
    let read_admission::client::SelectRequest { paths } =
        serde_json::from_value(request.payload.clone()).ok()?;
    (paths.len() <= READ_ADMISSION_MAX_PATHS
        && paths
            .iter()
            .all(|path| std::path::Path::new(path).is_absolute()))
    .then_some(paths)
}

/// The resolution that answers a `read-admission/v1` request for `asked` paths. An answer that
/// does not cover each of them is a failure.
#[must_use]
pub fn read_admission_resolution(
    asked: usize,
    readable: Option<Vec<bool>>,
) -> ToolInvocationServiceResolution {
    readable
        .filter(|readable| readable.len() == asked)
        .and_then(|readable| {
            serde_json::to_value(admission::read_admission::ReadSelection { readable }).ok()
        })
        .map_or_else(
            || ToolInvocationServiceResolution::Failed {
                code: "read_admission_unavailable".to_owned(),
                message: "the permission policy did not say which paths may be read".to_owned(),
            },
            |payload| ToolInvocationServiceResolution::Responded { payload },
        )
}
pub use bpdl::tool::{
    ImageContent, ImageMetadata, ImageRefContent, ToolArtifact, ToolArtifactRef,
    ToolAuthorizationFact, ToolDefinition, ToolDiscoveryPolicy, ToolHostContextEntry,
    ToolInvocationDescriptor, ToolInvocationRequest, ToolInvocationResponse, ToolInvocationResult,
    ToolList, ToolListCachePolicy, ToolPreparationRequest, ToolPreparationResponse,
    ToolResultContent,
};

pub use bpdl::tool::ToolEvent;

/// One event a tool invocation emits before its response, as its owning tool model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TypedToolEvent {
    /// Invocation progress or a stage change.
    Lifecycle(ToolInvocationLifecycleEvent),
    /// A presentation revision of the invocation's display.
    Presentation(ToolPresentationUpdate),
    /// A contribution the invocation makes.
    Contribution(ToolContributionEvent),
    /// A contribution envelope routed to the session.
    ContributionEnvelope(ToolContributionEnvelope),
}

impl TypedToolEvent {
    /// The contract's event value carrying this event.
    ///
    /// # Errors
    ///
    /// Returns an error when the event's model cannot be encoded.
    pub fn to_event(&self) -> Result<ToolEvent, serde_json::Error> {
        Ok(match self {
            Self::Lifecycle(event) => ToolEvent::Lifecycle {
                event: serde_json::to_value(event)?,
            },
            Self::Presentation(update) => ToolEvent::Presentation {
                update: serde_json::to_value(update)?,
            },
            Self::Contribution(event) => ToolEvent::Contribution {
                event: serde_json::to_value(event)?,
            },
            Self::ContributionEnvelope(envelope) => ToolEvent::ContributionEnvelope {
                envelope: serde_json::to_value(envelope)?,
            },
        })
    }

    /// The owning model of the contract's `event`.
    ///
    /// # Errors
    ///
    /// Returns an error when the event's value is not its case's model.
    pub fn from_event(event: ToolEvent) -> Result<Self, serde_json::Error> {
        Ok(match event {
            ToolEvent::Lifecycle { event } => Self::Lifecycle(serde_json::from_value(event)?),
            ToolEvent::Presentation { update } => {
                Self::Presentation(serde_json::from_value(update)?)
            }
            ToolEvent::Contribution { event } => Self::Contribution(serde_json::from_value(event)?),
            ToolEvent::ContributionEnvelope { envelope } => {
                Self::ContributionEnvelope(serde_json::from_value(envelope)?)
            }
        })
    }
}

/// Encode `event` as the `invoke_tool` operation's typed event frame.
///
/// # Errors
///
/// Returns an error when the event cannot be encoded.
#[cfg(not(target_arch = "wasm32"))]
pub fn encode_tool_event(event: &TypedToolEvent) -> Result<Vec<u8>, String> {
    let event = event.to_event().map_err(|error| error.to_string())?;
    bmux_plugin_sdk::encode_service_message::<contract::client::InvokeToolEvent>(&event)
        .map_err(|error| error.to_string())
}

/// Decode one `invoke_tool` event frame into its owning model.
///
/// # Errors
///
/// Returns an error when `payload` is not an event frame or its value is not its case's model.
#[cfg(not(target_arch = "wasm32"))]
pub fn decode_tool_event(payload: &[u8]) -> Result<TypedToolEvent, String> {
    let event =
        bmux_plugin_sdk::decode_service_message::<contract::client::InvokeToolEvent>(payload)
            .map_err(|error| error.to_string())?;
    TypedToolEvent::from_event(event).map_err(|error| error.to_string())
}

/// Decode one `invoke_tool` event frame expected to carry a presentation revision.
///
/// # Errors
///
/// Returns an error when `payload` is not an event frame, its value is not its case's model, or it
/// carries another event.
#[cfg(not(target_arch = "wasm32"))]
pub fn decode_presentation_update(payload: &[u8]) -> Result<ToolPresentationUpdate, String> {
    match decode_tool_event(payload)? {
        TypedToolEvent::Presentation(update) => Ok(update),
        other => Err(format!("not a presentation update: {other:?}")),
    }
}

/// Decode one `invoke_tool` event frame expected to carry a lifecycle event.
///
/// # Errors
///
/// Returns an error when `payload` is not an event frame, its value is not its case's model, or it
/// carries another event.
#[cfg(not(target_arch = "wasm32"))]
pub fn decode_lifecycle_event(payload: &[u8]) -> Result<ToolInvocationLifecycleEvent, String> {
    match decode_tool_event(payload)? {
        TypedToolEvent::Lifecycle(event) => Ok(event),
        other => Err(format!("not a lifecycle event: {other:?}")),
    }
}

/// Decode one `invoke_tool` event frame expected to carry a contribution envelope.
///
/// # Errors
///
/// Returns an error when `payload` is not an event frame, its value is not its case's model, or it
/// carries another event.
#[cfg(not(target_arch = "wasm32"))]
pub fn decode_contribution_envelope(payload: &[u8]) -> Result<ToolContributionEnvelope, String> {
    match decode_tool_event(payload)? {
        TypedToolEvent::ContributionEnvelope(envelope) => Ok(envelope),
        other => Err(format!("not a contribution envelope: {other:?}")),
    }
}

/// Decode one `invoke_tool` event frame and read the model its case carries as `T`.
///
/// # Errors
///
/// Returns an error when `payload` is not an event frame or its value is not a `T`.
#[cfg(not(target_arch = "wasm32"))]
pub fn decode_tool_event_value<T: serde::de::DeserializeOwned>(
    payload: &[u8],
) -> Result<T, String> {
    let event =
        bmux_plugin_sdk::decode_service_message::<contract::client::InvokeToolEvent>(payload)
            .map_err(|error| error.to_string())?;
    let value = match event {
        ToolEvent::Lifecycle { event } | ToolEvent::Contribution { event } => event,
        ToolEvent::Presentation { update } => update,
        ToolEvent::ContributionEnvelope { envelope } => envelope,
    };
    serde_json::from_value(value).map_err(|error| error.to_string())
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

    /// Whether the list makes a runtime-stability promise in a version the host understands.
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
    /// Policy alias declared by exactly one tool.
    Alias { alias: String },
    /// Compatibility alias declared by exactly one tool.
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

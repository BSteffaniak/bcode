#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Model-provider service contracts for Bcode.
//!
//! Context management has two distinct provider capabilities:
//!
//! * explicit native compaction replaces a host-selected, structurally complete prefix;
//! * provider-managed compaction emits replacement context while serving a normal request.
//!
//! Opaque replacement context is replayable only on a provider surface whose
//! [`ProviderContextFormat`] exactly matches the format that produced it. Providers must preserve
//! opaque items losslessly; hosts must retain a portable summary for incompatible surfaces.
//!
//! The normative required/optional operation and lifecycle semantics are documented in
//! [`docs/model-provider-contract.md`](https://github.com/BSteffaniak/bcode/blob/master/docs/model-provider-contract.md).

use bcode_session_models::SessionId;
use hyperchad_docs_config_derive::{ConfigDoc, ConfigDocEnum};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

pub mod diagnostics;
/// Portable execution-route catalog contracts; no harness implementation dependency.
pub mod execution;
pub mod history;
pub mod host_operation;
pub mod image_upload;
pub mod judgement;
/// Content-free lineage for normalized requests and provider conversion observations.
pub mod lineage;

mod usage;
pub use usage::{UsageCaptureSpec, UsageDecoder};

mod status;
pub use status::SessionModelStatus;

mod context_management;
pub use context_management::{
    CompactContextRequest, CompactContextResponse, ContextManagementCapabilities,
    ContextManagementCapabilitiesRequest, ContextManagementRequest, ProviderContextFormat,
};

/// Capability discovery request for the active provider surface.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderCapabilitiesRequest {
    #[serde(default)]
    pub provider_context: ProviderRequestContext,
    #[serde(default)]
    pub selected_model_id: Option<String>,
}

/// Provider context setting for explicit catalog provider mapping.
pub const CATALOG_PROVIDER_ID_SETTING: &str = "catalog_provider_id";

/// Plugin service interface used by legacy flat provider output events.
pub const MODEL_PROVIDER_INTERFACE_ID: &str = "bcode.model-provider/v1";
/// Plugin service interface for positioned provider output events.
pub const MODEL_PROVIDER_INTERFACE_ID_V2: &str = "bcode.model-provider/v2";
/// Plugin service interface for push-streamed provider turns.
///
/// A `v3` provider serves one turn inside a single long-lived [`OP_RUN_TURN`] streaming service
/// call, emitting each [`ProviderTurnEvent`] as it is produced. This replaces the
/// [`OP_START_TURN`] → [`OP_POLL_TURN_EVENTS`] → [`OP_FINISH_TURN`] triple, which cannot push
/// because a streaming invocation's event channel closes when its service call returns.
pub const MODEL_PROVIDER_INTERFACE_ID_V3: &str = "bcode.model-provider/v3";

/// Operation for provider capability discovery.
pub const OP_CAPABILITIES: &str = "capabilities";

/// Operation for context-management capability discovery for an active provider surface.
pub const OP_CONTEXT_MANAGEMENT_CAPABILITIES: &str = "context_management_capabilities";

/// Operation for provider-native context compaction.
pub const OP_COMPACT_CONTEXT: &str = "compact_context";

/// Operation for model listing.
/// Host opt-in for private original billing events on otherwise compatible provider interfaces.
pub const CAPTURE_ORIGINAL_USAGE_METADATA_KEY: &str = "bcode_capture_original_usage";

/// Offline provider-owned normalization of retained billing evidence. No credentials or network.
pub const OP_NORMALIZE_USAGE: &str = "normalize_usage";

pub const OP_MODELS: &str = "models";

/// Optional offline recommendation for a provider-owned authentication method.
/// Implementations must not read credentials or make network requests.
pub const OP_STARTUP_RECOMMENDATION: &str = "startup_recommendation";

/// Optional operation listing local coding model choices without credential access or network.
pub const OP_STARTUP_MODEL_CHOICES: &str = "startup_model_choices";

/// Optional offline validation of one selected model; never remote authentication.
pub const OP_STARTUP_READINESS: &str = "startup_readiness";

/// Exact normalized selection to check against a provider's local catalog.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StartupReadinessRequest {
    /// Exact model, not an alias or suggested replacement.
    pub model_id: String,
    /// Nonsecret routing settings of the selected provider surface.
    pub settings: BTreeMap<String, String>,
}

/// Local catalog knowledge, not proof of provider availability or account access.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StartupModelReadiness {
    /// The exact model supports coding tools on this surface.
    Available,
    /// This catalog authoritatively excludes the model or required coding capability.
    Unavailable,
    /// No authoritative local catalog exists; callers must not invent a replacement.
    Unknown,
}

/// Typed optional local readiness response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StartupReadinessResponse {
    /// Local knowledge for the exact selected model.
    pub model: StartupModelReadiness,
}

/// Request a coding model recommendation without authenticating or discovering remotely.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StartupRecommendationRequest {
    /// Provider-owned authentication contribution identifier.
    pub auth_provider_id: String,
    /// Authentication method identifier from that contribution.
    pub method_id: String,
}

/// Nonsecret normalized selection proposed by the provider and its local catalog.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StartupRecommendation {
    /// Owning model-provider plugin identifier.
    pub provider_plugin_id: String,
    /// Catalog-recognized provider-native coding model identifier.
    pub model_id: String,
    /// Nonsecret routing settings; never credentials or opaque authentication data.
    pub settings: BTreeMap<String, String>,
}

/// Optional extension response. Absence means the method has no offline recommendation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StartupRecommendationResponse {
    /// Available recommendation; unsupported providers or methods return `None`.
    pub recommendation: Option<StartupRecommendation>,
}

/// Optional local model-choice extension response.
///
/// Uses [`StartupRecommendationRequest`]. Choices carry provider-owned routing and
/// local coding support, not proof of authentication or account availability.
/// Unsupported methods return an empty list. Providers order their recommendation first.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StartupModelChoicesResponse {
    /// Offline catalog choices, with the recommended choice first when available.
    pub choices: Vec<StartupRecommendation>,
    /// Setting keys, including aliases, that decide where requests go or how they
    /// authenticate. A request using a choice must match it on these keys; other settings are
    /// free. Empty means every setting must match the choice exactly.
    #[serde(default)]
    pub routing_settings: Vec<String>,
}

/// Operation for validating provider configuration.
pub const OP_VALIDATE_CONFIG: &str = "validate_config";

/// Operation for starting a model turn.
pub const OP_START_TURN: &str = "start_turn";

/// Operation for serving one complete model turn over a push event stream.
///
/// Available on [`MODEL_PROVIDER_INTERFACE_ID_V3`]. The provider keeps this service call open for
/// the whole turn, emits each [`ProviderTurnEvent`] as an incremental service event, observes
/// cancellation through its invocation cancellation handle, and returns when the turn reaches a
/// terminal state. Turn cleanup happens as the call unwinds, so no separate cancel or finish
/// operation is required.
pub const OP_RUN_TURN: &str = "run_turn";

/// Operation for model verification.
pub const OP_VERIFY_MODEL: &str = "verify_model";

/// Operation for polling model turn stream events.
pub const OP_POLL_TURN_EVENTS: &str = "poll_turn_events";

/// Operation for cancelling a model turn.
pub const OP_CANCEL_TURN: &str = "cancel_turn";

/// Operation for provider-native web search.
pub const OP_NATIVE_WEB_SEARCH: &str = "native_web_search";

/// Operation for provider turn cleanup.
pub const OP_FINISH_TURN: &str = "finish_turn";

/// Operation for provider-confirmed auth usage window discovery.
pub const OP_AUTH_USAGE: &str = "auth_usage";

/// Operation for explicitly priming provider auth usage windows.
pub const OP_AUTH_PRIME: &str = "auth_prime";

/// Operation for listing provider auth rate-limit reset credits.
pub const OP_AUTH_RESET_CREDITS: &str = "auth_reset_credits";

/// Operation for consuming one provider auth rate-limit reset credit.
pub const OP_AUTH_RESET_CREDIT_CONSUME: &str = "auth_reset_credit_consume";

/// Whether an operation is part of the baseline provider contract.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderOperationRequirement {
    /// Every `bcode.model-provider/v1` implementation must implement the operation.
    Required,
    /// The operation is required only when the provider advertises the associated capability.
    CapabilityGated(ProviderCapability),
    /// The operation is an optional extension that callers must probe before use.
    Optional,
}

/// Static description of one typed `bcode.model-provider/v1` operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProviderOperationContract {
    /// Stable operation name sent through the plugin service boundary.
    pub operation: &'static str,
    /// Rust request payload type. `()` means an empty JSON request.
    pub request_type: &'static str,
    /// Rust success response payload type.
    pub response_type: &'static str,
    /// Baseline, capability-gated, or optional requirement.
    pub requirement: ProviderOperationRequirement,
    /// Concise behavioral requirement beyond successful typed decoding.
    pub behavior: &'static str,
}

/// Complete operation inventory for [`MODEL_PROVIDER_INTERFACE_ID`].
///
/// Baseline providers must implement every [`ProviderOperationRequirement::Required`] operation.
/// Capability-gated operations must be implemented when the corresponding capability is
/// advertised. Optional operations are extensions and callers must tolerate an
/// `unsupported_operation` service error.
pub const MODEL_PROVIDER_OPERATIONS: &[ProviderOperationContract] = &[
    ProviderOperationContract {
        operation: OP_STARTUP_READINESS,
        request_type: "StartupReadinessRequest",
        response_type: "StartupReadinessResponse",
        requirement: ProviderOperationRequirement::Optional,
        behavior: "check the exact model against authoritative local provider catalog without credentials or network; unknown surfaces remain unknown and never select a replacement",
    },
    ProviderOperationContract {
        operation: OP_STARTUP_RECOMMENDATION,
        request_type: "StartupRecommendationRequest",
        response_type: "StartupRecommendationResponse",
        requirement: ProviderOperationRequirement::Optional,
        behavior: "recommend a catalog-recognized coding model and nonsecret routing settings without credentials or network; unsupported methods return no recommendation",
    },
    ProviderOperationContract {
        operation: OP_STARTUP_MODEL_CHOICES,
        request_type: "StartupRecommendationRequest",
        response_type: "StartupModelChoicesResponse",
        requirement: ProviderOperationRequirement::Optional,
        behavior: "list local catalog coding choices with nonsecret routing and recommendation first, without credentials or network; unsupported methods return no choices",
    },
    ProviderOperationContract {
        operation: history::OP_HISTORY_CAPABILITIES,
        request_type: "HistoryCapabilitiesRequest",
        response_type: "HistoryCapabilities",
        requirement: ProviderOperationRequirement::Optional,
        behavior: "declare history auth schemes and scope coverage without credentials or network",
    },
    ProviderOperationContract {
        operation: OP_CAPABILITIES,
        request_type: "ProviderCapabilitiesRequest",
        response_type: "ProviderCapabilities",
        requirement: ProviderOperationRequirement::Required,
        behavior: "return stable provider identity and truthful capability declarations",
    },
    ProviderOperationContract {
        operation: OP_MODELS,
        request_type: "ModelListRequest",
        response_type: "ModelList",
        requirement: ProviderOperationRequirement::Required,
        behavior: "return unique model ids and truthful per-model capabilities",
    },
    ProviderOperationContract {
        operation: OP_VALIDATE_CONFIG,
        request_type: "ValidateConfigRequest",
        response_type: "ValidateConfigResponse",
        requirement: ProviderOperationRequirement::Required,
        behavior: "report invalid configuration as typed validation data without panicking",
    },
    ProviderOperationContract {
        operation: OP_START_TURN,
        request_type: "ModelTurnRequest",
        response_type: "StartTurnResponse",
        requirement: ProviderOperationRequirement::Required,
        behavior: "allocate a unique active turn and enqueue TurnStarted before content",
    },
    ProviderOperationContract {
        operation: OP_POLL_TURN_EVENTS,
        request_type: "PollTurnEventsRequest",
        response_type: "PollTurnEventsResponse",
        requirement: ProviderOperationRequirement::Required,
        behavior: "drain ordered normalized events without replaying previously drained events",
    },
    ProviderOperationContract {
        operation: OP_CANCEL_TURN,
        request_type: "CancelTurnRequest",
        response_type: "AckResponse",
        requirement: ProviderOperationRequirement::Required,
        behavior: "idempotently request cancellation; completed-turn races remain valid",
    },
    ProviderOperationContract {
        operation: OP_FINISH_TURN,
        request_type: "FinishTurnRequest",
        response_type: "AckResponse",
        requirement: ProviderOperationRequirement::Required,
        behavior: "idempotently release all host-visible state for the provider turn id",
    },
    ProviderOperationContract {
        operation: OP_CONTEXT_MANAGEMENT_CAPABILITIES,
        request_type: "ContextManagementCapabilitiesRequest",
        response_type: "ContextManagementCapabilities",
        requirement: ProviderOperationRequirement::Optional,
        behavior: "describe context behavior for the active provider surface",
    },
    ProviderOperationContract {
        operation: OP_COMPACT_CONTEXT,
        request_type: "CompactContextRequest",
        response_type: "CompactContextResponse",
        requirement: ProviderOperationRequirement::CapabilityGated(
            ProviderCapability::NativeContextCompaction,
        ),
        behavior: "return lossless replayable replacement context in its declared format",
    },
    ProviderOperationContract {
        operation: image_upload::OP_VERIFY_IMAGE_UPLOAD,
        request_type: "VerifyImageUploadRequest",
        response_type: "VerifyImageUploadResponse",
        requirement: ProviderOperationRequirement::Optional,
        behavior: "explicitly authorized bounded image upload verification and cleanup",
    },
    ProviderOperationContract {
        operation: OP_VERIFY_MODEL,
        request_type: "VerifyModelRequest",
        response_type: "VerifyModelResponse",
        requirement: ProviderOperationRequirement::Optional,
        behavior: "perform a bounded model probe and normalize the outcome",
    },
    ProviderOperationContract {
        operation: OP_NATIVE_WEB_SEARCH,
        request_type: "NativeWebSearchRequest",
        response_type: "NativeWebSearchResponse",
        requirement: ProviderOperationRequirement::CapabilityGated(
            ProviderCapability::NativeWebSearch,
        ),
        behavior: "return normalized search results or a typed partial result",
    },
    ProviderOperationContract {
        operation: OP_AUTH_USAGE,
        request_type: "AuthUsageRequest",
        response_type: "AuthUsageResponse",
        requirement: ProviderOperationRequirement::Optional,
        behavior: "return normalized auth-backed usage snapshots",
    },
    ProviderOperationContract {
        operation: OP_AUTH_PRIME,
        request_type: "AuthPrimeRequest",
        response_type: "AuthPrimeResponse",
        requirement: ProviderOperationRequirement::Optional,
        behavior: "prime provider auth state without starting a model turn",
    },
    ProviderOperationContract {
        operation: OP_AUTH_RESET_CREDITS,
        request_type: "AuthResetCreditsRequest",
        response_type: "AuthResetCreditsResponse",
        requirement: ProviderOperationRequirement::Optional,
        behavior: "list normalized auth reset-credit state",
    },
    ProviderOperationContract {
        operation: OP_NORMALIZE_USAGE,
        request_type: "OriginalUsage",
        response_type: "TokenUsage",
        requirement: ProviderOperationRequirement::Optional,
        behavior: "normalize retained provider billing evidence offline without credentials or network",
    },
    ProviderOperationContract {
        operation: OP_AUTH_RESET_CREDIT_CONSUME,
        request_type: "AuthResetCreditConsumeRequest",
        response_type: "AuthResetCreditConsumeResponse",
        requirement: ProviderOperationRequirement::Optional,
        behavior: "consume one reset credit with typed outcome data",
    },
];

/// Look up the contract for one model-provider operation.
#[must_use]
pub fn provider_operation_contract(operation: &str) -> Option<&'static ProviderOperationContract> {
    MODEL_PROVIDER_OPERATIONS
        .iter()
        .find(|contract| contract.operation == operation)
}

/// Provider-level capability report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderCapabilities {
    pub provider_id: String,
    pub display_name: String,
    #[serde(default)]
    pub capabilities: BTreeSet<ProviderCapability>,
    /// Granular provider-surface claims. Missing claims are unknown and never guaranteed.
    #[serde(default)]
    pub feature_support: ModelFeatureSupport,
    /// Provider-supported auth scheme identifiers, for example `api_key` or `chatgpt`.
    #[serde(default)]
    pub auth_schemes: BTreeSet<String>,
    /// Provider-supplied default retry rules for known ephemeral errors.
    #[serde(default)]
    pub retry_rules: Vec<ProviderRetryRule>,
    #[serde(default)]
    pub metadata: BTreeMap<String, String>,
}

/// Provider-supplied or user-configured provider error retry rule.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, ConfigDoc)]
#[config_doc(section = "retry_rule")]
pub struct ProviderRetryRule {
    /// Stable retry rule identifier.
    pub id: String,
    /// Enable this retry rule. `None` inherits from provider defaults or final defaults.
    #[serde(default)]
    pub enabled: Option<bool>,
    /// Exact provider plugin id scope.
    #[serde(default)]
    pub provider_plugin_id: Option<String>,
    /// Provider plugin id substring scope.
    #[serde(default)]
    pub provider_plugin_id_contains: Option<String>,
    /// Exact model id scope.
    #[serde(default)]
    pub model_id: Option<String>,
    /// Model id substring scope.
    #[serde(default)]
    pub model_id_contains: Option<String>,
    /// Retry indefinitely when this rule matches. Defaults to true when no finite limit is set.
    #[serde(default)]
    pub retry_forever: Option<bool>,
    /// Maximum retry attempts when this rule matches. Omit for the indefinite default.
    #[serde(default)]
    pub max_retries: Option<u64>,
    /// Initial retry delay in milliseconds.
    #[serde(default)]
    pub initial_delay_ms: Option<u64>,
    /// Maximum retry delay in milliseconds.
    #[serde(default)]
    pub max_delay_ms: Option<u64>,
    /// Use provider retry hints when present.
    #[serde(default)]
    pub use_provider_retry_hint: Option<bool>,
    /// Error match conditions.
    #[config_doc(nested)]
    #[serde(default)]
    pub r#match: ProviderRetryRuleMatch,
}

/// Provider error retry rule match conditions.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, ConfigDoc)]
#[config_doc(section = "retry_rule_match")]
pub struct ProviderRetryRuleMatch {
    /// Provider error category to match.
    #[serde(default)]
    pub category: Option<ProviderErrorCategory>,
    /// Provider error code to match exactly.
    #[serde(default)]
    pub code: Option<String>,
    /// Provider error message to match exactly.
    #[serde(default)]
    pub message_equals: Option<String>,
    /// Provider error message substring to match.
    #[serde(default)]
    pub message_contains: Option<String>,
    /// Provider-native error message to match exactly.
    #[serde(default)]
    pub provider_message_equals: Option<String>,
    /// Provider-native error message substring to match.
    #[serde(default)]
    pub provider_message_contains: Option<String>,
}

impl ProviderRetryRuleMatch {
    /// Return whether this matcher has at least one configured condition.
    #[must_use]
    pub const fn has_conditions(&self) -> bool {
        self.category.is_some()
            || self.code.is_some()
            || self.message_equals.is_some()
            || self.message_contains.is_some()
            || self.provider_message_equals.is_some()
            || self.provider_message_contains.is_some()
    }
}

impl ProviderRetryRule {
    /// Deep-merge another rule with field-level override precedence.
    pub fn merge_override(&mut self, override_rule: Self) {
        if override_rule.enabled.is_some() {
            self.enabled = override_rule.enabled;
        }
        if override_rule.provider_plugin_id.is_some() {
            self.provider_plugin_id = override_rule.provider_plugin_id;
        }
        if override_rule.provider_plugin_id_contains.is_some() {
            self.provider_plugin_id_contains = override_rule.provider_plugin_id_contains;
        }
        if override_rule.model_id.is_some() {
            self.model_id = override_rule.model_id;
        }
        if override_rule.model_id_contains.is_some() {
            self.model_id_contains = override_rule.model_id_contains;
        }
        if override_rule.retry_forever.is_some() {
            self.retry_forever = override_rule.retry_forever;
        }
        if override_rule.max_retries.is_some() {
            self.max_retries = override_rule.max_retries;
        }
        if override_rule.initial_delay_ms.is_some() {
            self.initial_delay_ms = override_rule.initial_delay_ms;
        }
        if override_rule.max_delay_ms.is_some() {
            self.max_delay_ms = override_rule.max_delay_ms;
        }
        if override_rule.use_provider_retry_hint.is_some() {
            self.use_provider_retry_hint = override_rule.use_provider_retry_hint;
        }
        self.r#match.merge_override(override_rule.r#match);
    }
}

impl ProviderRetryRuleMatch {
    /// Deep-merge another matcher with field-level override precedence.
    pub fn merge_override(&mut self, override_match: Self) {
        if override_match.category.is_some() {
            self.category = override_match.category;
        }
        if override_match.code.is_some() {
            self.code = override_match.code;
        }
        if override_match.message_equals.is_some() {
            self.message_equals = override_match.message_equals;
        }
        if override_match.message_contains.is_some() {
            self.message_contains = override_match.message_contains;
        }
        if override_match.provider_message_equals.is_some() {
            self.provider_message_equals = override_match.provider_message_equals;
        }
        if override_match.provider_message_contains.is_some() {
            self.provider_message_contains = override_match.provider_message_contains;
        }
    }
}

/// Provenance for a granular provider/model capability claim.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CapabilitySource {
    /// Reported directly by the provider API for the selected model/surface.
    ProviderApi,
    /// Maintained in Bcode's bundled compatibility catalog.
    BundledCatalog,
    /// Explicit application or user configuration.
    Configuration,
    /// Learned from a bounded compatibility probe or persisted incompatibility observation.
    Probe,
    /// Deterministic local test provider contract.
    TestContract,
}

/// Mechanism used to provide a supported capability.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CapabilityMechanism {
    /// The selected provider surface implements the capability directly.
    #[default]
    Native,
    /// The provider adapter implements the capability by translating or composing native features.
    AdapterMediated,
}

/// Fidelity of a supported capability relative to its portable contract.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CapabilityFidelity {
    /// The implementation satisfies the complete portable contract.
    #[default]
    Exact,
    /// The implementation is usable but has declared limitations relative to the portable contract.
    Reduced,
}

/// Provider-neutral instruction used to transition completed tool work into authoritative structured
/// output. Hosts add this only for a dedicated structured-output finalization round.
pub const STRUCTURED_OUTPUT_FINALIZATION_INSTRUCTION: &str = "Return the final result now. Produce only the requested structured output from the completed work and tool results.";

/// Execution shape required to supply a supported capability.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CapabilityExecution {
    /// The capability can be applied directly to the caller's provider round.
    #[default]
    Direct,
    /// The capability requires a provider round with no host tools.
    ToolFreeProviderRound,
}

/// One truthful support claim with its provenance, mechanism, fidelity, and execution shape.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum CapabilitySupport {
    /// No trustworthy claim is available. This must never be presented as guaranteed support.
    #[default]
    Unknown,
    /// The feature is supported according to the stated source.
    Supported {
        source: CapabilitySource,
        /// How the selected provider surface supplies the capability.
        #[serde(default)]
        mechanism: CapabilityMechanism,
        /// How completely the implementation satisfies the portable contract.
        #[serde(default)]
        fidelity: CapabilityFidelity,
        /// Provider-round shape required to supply the capability.
        #[serde(default)]
        execution: CapabilityExecution,
    },
    /// The feature is unsupported according to the stated source.
    Unsupported {
        source: CapabilitySource,
        reason: String,
    },
}

impl CapabilitySupport {
    /// Construct a native, exact support claim.
    #[must_use]
    pub const fn supported(source: CapabilitySource) -> Self {
        Self::Supported {
            source,
            mechanism: CapabilityMechanism::Native,
            fidelity: CapabilityFidelity::Exact,
            execution: CapabilityExecution::Direct,
        }
    }

    /// Return whether this is an affirmative, provenance-bearing support claim.
    #[must_use]
    pub const fn is_guaranteed(&self) -> bool {
        matches!(self, Self::Supported { .. })
    }

    /// Return this claim's provenance when known.
    #[must_use]
    pub const fn source(&self) -> Option<CapabilitySource> {
        match self {
            Self::Unknown => None,
            Self::Supported { source, .. } | Self::Unsupported { source, .. } => Some(*source),
        }
    }
}

/// Scope at which granular feature negotiation was resolved.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CapabilityScope {
    Provider,
    Model,
}

/// Result of intersecting provider-surface and selected-model claims.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum NegotiatedFeatureSupport {
    /// Both scopes affirm support and preserve their independent provenance.
    Guaranteed {
        provider_source: CapabilitySource,
        model_source: CapabilitySource,
        mechanism: CapabilityMechanism,
        fidelity: CapabilityFidelity,
        execution: CapabilityExecution,
    },
    /// One scope explicitly rejects the feature.
    Unsupported {
        scope: CapabilityScope,
        source: CapabilitySource,
        reason: String,
    },
    /// One scope has no trustworthy claim, so support cannot be guaranteed.
    Unknown { scope: CapabilityScope },
}

impl NegotiatedFeatureSupport {
    /// Return whether both provider and model affirm support.
    #[must_use]
    pub const fn is_guaranteed(&self) -> bool {
        matches!(self, Self::Guaranteed { .. })
    }

    /// Return the scope that could not guarantee the feature, when it is not guaranteed.
    #[must_use]
    pub const fn shortfall_scope(&self) -> Option<CapabilityScope> {
        match self {
            Self::Guaranteed { .. } => None,
            Self::Unsupported { scope, .. } | Self::Unknown { scope } => Some(*scope),
        }
    }

    /// Describe why a feature is not guaranteed, distinguishing an explicit rejection from a
    /// missing claim so an absent capability claim is never mistaken for a real incompatibility.
    ///
    /// `feature` is a human-readable feature name. The description names only the scope and the
    /// supplied provider/model identifiers; remediation guidance belongs to the layer that knows
    /// where claims originate.
    ///
    /// Returns `None` when the feature is guaranteed.
    #[must_use]
    pub fn shortfall_description(
        &self,
        feature: &str,
        provider_id: &str,
        model_id: &str,
    ) -> Option<String> {
        match self {
            Self::Guaranteed { .. } => None,
            Self::Unsupported { scope, reason, .. } => Some(match scope {
                CapabilityScope::Provider => {
                    format!("provider {provider_id} does not support {feature}: {reason}")
                }
                CapabilityScope::Model => {
                    format!("model {model_id} does not support {feature}: {reason}")
                }
            }),
            Self::Unknown { scope } => Some(match scope {
                CapabilityScope::Model => {
                    format!("model {model_id} has no {feature} capability claim")
                }
                CapabilityScope::Provider => {
                    format!("provider {provider_id} has no {feature} capability claim")
                }
            }),
        }
    }
}

/// Provider-neutral model parameter keys used in capability negotiation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelParameterKey {
    Temperature,
    MaxOutputTokens,
    TopP,
    StopSequences,
    ReasoningBudgetTokens,
    ReasoningEffort,
    ReasoningEffortValue,
    ReasoningSummary,
}

/// Structured-output modes negotiated independently from broad JSON capability flags.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StructuredOutputMode {
    JsonSchema,
    StrictJsonSchema,
}

/// Tool selection modes negotiated independently from basic tool transport.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolChoiceMode {
    Auto,
    None,
    Required,
    Named,
    Parallel,
}

/// Tool-schema enforcement modes negotiated independently from tool selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolSchemaMode {
    Permissive,
    Strict,
}

/// Prompt-cache hint families negotiated independently.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PromptCacheFeature {
    ConversationPrefix,
    ExplicitSystem,
    ExplicitTools,
    ExplicitMessage,
    Ttl,
}

/// Media-input families negotiated independently from text input.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaInputFeature {
    UserImage,
    SystemImage,
    AssistantImage,
    ToolMessageImage,
    ImageReference,
    ToolResultImage,
}

/// Granular provider/model feature claims.
///
/// Absent entries are [`CapabilitySupport::Unknown`]. Callers must require affirmative claims from
/// both the provider surface and selected model before presenting behavior as guaranteed.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelFeatureSupport {
    #[serde(default)]
    pub parameters: BTreeMap<ModelParameterKey, CapabilitySupport>,
    #[serde(default)]
    pub structured_output: BTreeMap<StructuredOutputMode, CapabilitySupport>,
    #[serde(default)]
    pub tool_choice: BTreeMap<ToolChoiceMode, CapabilitySupport>,
    #[serde(default)]
    pub tool_schema: BTreeMap<ToolSchemaMode, CapabilitySupport>,
    #[serde(default)]
    pub prompt_cache: BTreeMap<PromptCacheFeature, CapabilitySupport>,
    #[serde(default)]
    pub media_input: BTreeMap<MediaInputFeature, CapabilitySupport>,
}

impl ModelFeatureSupport {
    /// Return the parameter claim, defaulting to unknown.
    #[must_use]
    pub fn parameter(&self, parameter: ModelParameterKey) -> &CapabilitySupport {
        self.parameters
            .get(&parameter)
            .unwrap_or(&CapabilitySupport::Unknown)
    }

    /// Return the structured-output claim, defaulting to unknown.
    #[must_use]
    pub fn structured_output(&self, mode: StructuredOutputMode) -> &CapabilitySupport {
        self.structured_output
            .get(&mode)
            .unwrap_or(&CapabilitySupport::Unknown)
    }

    /// Return the tool-choice claim, defaulting to unknown.
    #[must_use]
    pub fn tool_choice(&self, mode: ToolChoiceMode) -> &CapabilitySupport {
        self.tool_choice
            .get(&mode)
            .unwrap_or(&CapabilitySupport::Unknown)
    }

    /// Return the tool-schema enforcement claim, defaulting to unknown.
    #[must_use]
    pub fn tool_schema(&self, mode: ToolSchemaMode) -> &CapabilitySupport {
        self.tool_schema
            .get(&mode)
            .unwrap_or(&CapabilitySupport::Unknown)
    }

    /// Return the prompt-cache claim, defaulting to unknown.
    #[must_use]
    pub fn prompt_cache(&self, feature: PromptCacheFeature) -> &CapabilitySupport {
        self.prompt_cache
            .get(&feature)
            .unwrap_or(&CapabilitySupport::Unknown)
    }

    /// Return the media-input claim, defaulting to unknown.
    #[must_use]
    pub fn media_input(&self, feature: MediaInputFeature) -> &CapabilitySupport {
        self.media_input
            .get(&feature)
            .unwrap_or(&CapabilitySupport::Unknown)
    }
    /// Return whether every currently defined granular feature has an explicit claim.
    ///
    /// This is useful for provider-surface reports. Model reports may intentionally remain sparse
    /// when model-specific evidence is unavailable.
    #[must_use]
    pub fn has_complete_inventory(&self) -> bool {
        [
            ModelParameterKey::Temperature,
            ModelParameterKey::MaxOutputTokens,
            ModelParameterKey::TopP,
            ModelParameterKey::StopSequences,
            ModelParameterKey::ReasoningBudgetTokens,
            ModelParameterKey::ReasoningEffort,
            ModelParameterKey::ReasoningEffortValue,
            ModelParameterKey::ReasoningSummary,
        ]
        .into_iter()
        .all(|key| self.parameters.contains_key(&key))
            && [
                StructuredOutputMode::JsonSchema,
                StructuredOutputMode::StrictJsonSchema,
            ]
            .into_iter()
            .all(|mode| self.structured_output.contains_key(&mode))
            && [
                ToolChoiceMode::Auto,
                ToolChoiceMode::None,
                ToolChoiceMode::Required,
                ToolChoiceMode::Named,
                ToolChoiceMode::Parallel,
            ]
            .into_iter()
            .all(|mode| self.tool_choice.contains_key(&mode))
            && [ToolSchemaMode::Permissive, ToolSchemaMode::Strict]
                .into_iter()
                .all(|mode| self.tool_schema.contains_key(&mode))
            && [
                PromptCacheFeature::ConversationPrefix,
                PromptCacheFeature::ExplicitSystem,
                PromptCacheFeature::ExplicitTools,
                PromptCacheFeature::ExplicitMessage,
                PromptCacheFeature::Ttl,
            ]
            .into_iter()
            .all(|feature| self.prompt_cache.contains_key(&feature))
            && [
                MediaInputFeature::UserImage,
                MediaInputFeature::SystemImage,
                MediaInputFeature::AssistantImage,
                MediaInputFeature::ToolMessageImage,
                MediaInputFeature::ImageReference,
                MediaInputFeature::ToolResultImage,
            ]
            .into_iter()
            .all(|feature| self.media_input.contains_key(&feature))
    }

    /// Intersect provider-surface and selected-model claims for one requested feature.
    #[must_use]
    pub fn negotiate(
        &self,
        model: &Self,
        feature: RequestedModelFeature,
    ) -> NegotiatedFeatureSupport {
        negotiate_feature_claims(feature.support_in(self), feature.support_in(model))
    }
}

fn negotiate_feature_claims(
    provider: &CapabilitySupport,
    model: &CapabilitySupport,
) -> NegotiatedFeatureSupport {
    if let CapabilitySupport::Unsupported { source, reason } = provider {
        return NegotiatedFeatureSupport::Unsupported {
            scope: CapabilityScope::Provider,
            source: *source,
            reason: reason.clone(),
        };
    }
    if matches!(provider, CapabilitySupport::Unknown) {
        return NegotiatedFeatureSupport::Unknown {
            scope: CapabilityScope::Provider,
        };
    }
    if let CapabilitySupport::Unsupported { source, reason } = model {
        return NegotiatedFeatureSupport::Unsupported {
            scope: CapabilityScope::Model,
            source: *source,
            reason: reason.clone(),
        };
    }
    if matches!(model, CapabilitySupport::Unknown) {
        return NegotiatedFeatureSupport::Unknown {
            scope: CapabilityScope::Model,
        };
    }
    let CapabilitySupport::Supported {
        source: provider_source,
        mechanism: provider_mechanism,
        fidelity: provider_fidelity,
        execution: provider_execution,
    } = provider
    else {
        unreachable!("unsupported and unknown provider claims returned above");
    };
    let CapabilitySupport::Supported {
        source: model_source,
        mechanism: model_mechanism,
        fidelity: model_fidelity,
        execution: model_execution,
    } = model
    else {
        unreachable!("unsupported and unknown model claims returned above");
    };
    NegotiatedFeatureSupport::Guaranteed {
        provider_source: *provider_source,
        model_source: *model_source,
        mechanism: std::cmp::max(*provider_mechanism, *model_mechanism),
        fidelity: std::cmp::max(*provider_fidelity, *model_fidelity),
        execution: std::cmp::max(*provider_execution, *model_execution),
    }
}

/// Provider-level capability.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderCapability {
    Streaming,
    Tools,
    /// Provider transport can request multiple tool calls in one model response.
    ParallelToolCalls,
    Cancellation,
    JsonMode,
    PromptCaching,
    ConversationReuse,
    /// Provider can manage context compaction without a host-authored summary.
    ProviderManagedContext,
    /// Provider exposes an explicit native context-compaction operation.
    NativeContextCompaction,
    NativeWebSearch,
    CodeSearch,
}

/// Secret-free models available through one exact provider account.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderAccountModels {
    /// Opaque account reference; never a credential.
    pub account_reference: String,
    /// Owning model-provider plugin.
    pub provider_plugin_id: String,
    /// Authentication provider label and account label.
    pub display_name: String,
    /// Centrally resolved model catalog for this account.
    pub models: ModelList,
}

/// Application boundary for secret-free, caller-scoped account model discovery.
pub trait ProviderAccountModelsApplication: Sync {
    /// Discover bounded offline catalogs for locally present accounts.
    ///
    /// # Errors
    /// Returns a normalized message when caller configuration or account metadata is unavailable.
    fn provider_account_models(
        &self,
    ) -> impl std::future::Future<Output = Result<Vec<ProviderAccountModels>, String>> + Send;
}

/// Model listing request.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelListRequest {
    #[serde(default)]
    pub provider_context: ProviderRequestContext,
    #[serde(default)]
    pub selected_model_id: Option<String>,
}

/// Authority represented by a provider model listing.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelListAuthority {
    /// User configuration explicitly controls membership.
    Explicit,
    /// Provider discovery authoritatively controls membership.
    Authoritative,
    /// Provider discovery may be supplemented by catalog data.
    Partial,
    /// Provider returned fallback candidates only.
    #[default]
    Fallback,
}

/// Provider-neutral catalog resolution policy.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum ModelCatalogPolicy {
    /// Provider has no catalog mapping.
    #[default]
    Unmapped,
    /// Enrich existing models without expanding membership.
    EnrichOnly {
        provider_id: String,
        target: Option<ModelCatalogSupportHint>,
        authority: ModelListAuthority,
    },
    /// Expand with models matching a support target.
    ExpandSupported {
        provider_id: String,
        target: ModelCatalogSupportHint,
        authority: ModelListAuthority,
    },
    /// Expand with every model in the provider catalog.
    ExpandAll { provider_id: String },
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum HumanReadableModelCatalogPolicy {
    Unmapped,
    EnrichOnly {
        provider_id: String,
        #[serde(default)]
        target: Option<ModelCatalogSupportHint>,
        authority: ModelListAuthority,
    },
    ExpandSupported {
        provider_id: String,
        target: ModelCatalogSupportHint,
        authority: ModelListAuthority,
    },
    ExpandAll {
        provider_id: String,
    },
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum WireModelCatalogPolicy {
    Unmapped,
    EnrichOnly {
        provider_id: String,
        target: Option<ModelCatalogSupportHint>,
        authority: ModelListAuthority,
    },
    ExpandSupported {
        provider_id: String,
        target: ModelCatalogSupportHint,
        authority: ModelListAuthority,
    },
    ExpandAll {
        provider_id: String,
    },
}

impl From<&ModelCatalogPolicy> for HumanReadableModelCatalogPolicy {
    fn from(policy: &ModelCatalogPolicy) -> Self {
        match policy {
            ModelCatalogPolicy::Unmapped => Self::Unmapped,
            ModelCatalogPolicy::EnrichOnly {
                provider_id,
                target,
                authority,
            } => Self::EnrichOnly {
                provider_id: provider_id.clone(),
                target: target.clone(),
                authority: *authority,
            },
            ModelCatalogPolicy::ExpandSupported {
                provider_id,
                target,
                authority,
            } => Self::ExpandSupported {
                provider_id: provider_id.clone(),
                target: target.clone(),
                authority: *authority,
            },
            ModelCatalogPolicy::ExpandAll { provider_id } => Self::ExpandAll {
                provider_id: provider_id.clone(),
            },
        }
    }
}

impl From<&ModelCatalogPolicy> for WireModelCatalogPolicy {
    fn from(policy: &ModelCatalogPolicy) -> Self {
        match policy {
            ModelCatalogPolicy::Unmapped => Self::Unmapped,
            ModelCatalogPolicy::EnrichOnly {
                provider_id,
                target,
                authority,
            } => Self::EnrichOnly {
                provider_id: provider_id.clone(),
                target: target.clone(),
                authority: *authority,
            },
            ModelCatalogPolicy::ExpandSupported {
                provider_id,
                target,
                authority,
            } => Self::ExpandSupported {
                provider_id: provider_id.clone(),
                target: target.clone(),
                authority: *authority,
            },
            ModelCatalogPolicy::ExpandAll { provider_id } => Self::ExpandAll {
                provider_id: provider_id.clone(),
            },
        }
    }
}

macro_rules! impl_model_catalog_policy_from_helper {
    ($helper:ident) => {
        impl From<$helper> for ModelCatalogPolicy {
            fn from(policy: $helper) -> Self {
                match policy {
                    $helper::Unmapped => Self::Unmapped,
                    $helper::EnrichOnly {
                        provider_id,
                        target,
                        authority,
                    } => Self::EnrichOnly {
                        provider_id,
                        target,
                        authority,
                    },
                    $helper::ExpandSupported {
                        provider_id,
                        target,
                        authority,
                    } => Self::ExpandSupported {
                        provider_id,
                        target,
                        authority,
                    },
                    $helper::ExpandAll { provider_id } => Self::ExpandAll { provider_id },
                }
            }
        }
    };
}

impl_model_catalog_policy_from_helper!(HumanReadableModelCatalogPolicy);
impl_model_catalog_policy_from_helper!(WireModelCatalogPolicy);

impl Serialize for ModelCatalogPolicy {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        if serializer.is_human_readable() {
            HumanReadableModelCatalogPolicy::from(self).serialize(serializer)
        } else {
            WireModelCatalogPolicy::from(self).serialize(serializer)
        }
    }
}

impl<'de> Deserialize<'de> for ModelCatalogPolicy {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        if deserializer.is_human_readable() {
            HumanReadableModelCatalogPolicy::deserialize(deserializer).map(Self::from)
        } else {
            WireModelCatalogPolicy::deserialize(deserializer).map(Self::from)
        }
    }
}

/// Provider-neutral catalog support target.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelCatalogSupportHint {
    pub provider: String,
    pub auth_mode: String,
    pub api_surface: String,
    #[serde(default)]
    pub integration: Option<String>,
}

/// Provider hints consumed by the host catalog resolver.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelCatalogHints {
    #[serde(default)]
    pub policy: ModelCatalogPolicy,
    /// Central catalog/evidence availability decisions keyed by exact model id.
    /// Missing entries are unverified, not unsupported.
    #[serde(default)]
    pub availability: BTreeMap<String, ModelAvailability>,
    /// Provider-resolved discovery identity; actual attempts may use another candidate.
    #[serde(default)]
    pub availability_scope: Option<ModelCheckScope>,
}

/// Normalized scoped availability, independent of optional capability declarations.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelAvailability {
    /// Objective support or account-local denial state.
    pub status: ModelAvailabilityStatus,
    /// Serving deployment to which this decision applies.
    pub target: ModelCatalogSupportHint,
    /// Secret-safe reason, never a provider error string.
    pub reason: ModelAvailabilityReason,
    /// Observation time for evidence-derived decisions.
    #[serde(default)]
    pub observed_at_ms: Option<u64>,
    /// Exclusive expiry for evidence-derived decisions.
    #[serde(default)]
    pub expires_at_ms: Option<u64>,
}

/// Availability provenance/status. Absence of declarations means unverified.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelAvailabilityStatus {
    /// Actual completed request verified this deployment.
    Verified,
    /// Catalog explicitly declares this deployment.
    CatalogDeclared,
    /// Neither a declaration nor current evidence establishes support.
    Unverified,
    /// Definitive serving-surface rejection.
    Unsupported,
    /// Account-local entitlement denial, not a global support claim.
    AccountDenied,
}

/// Fixed normalized explanations for availability decisions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelAvailabilityReason {
    /// Completed text generation on the active scope.
    ObservedSuccess,
    /// Definitive provider-surface unsupported response.
    ProviderSurfaceUnsupported,
    /// Current account is not entitled.
    AccountDenied,
    /// Explicit deployment declaration in catalog.
    CatalogDeclaration,
    /// Support has not been verified.
    NoEvidence,
}

/// Bounded, explicitly authorized model-check request. Admission validates 1–16 ids.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelCheckRequest {
    /// Exact provider-native model ids, not prompts.
    pub model_ids: Vec<String>,
    /// Must be true before any provider request is sent.
    pub allow_requests: bool,
}

/// Secret-safe identity actually exercised, not merely the initially selected profile.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelCheckScope {
    /// Effective provider deployment.
    pub target: ModelCatalogSupportHint,
    /// Selected provider profile reference, never an authentication secret.
    pub profile: Option<String>,
    /// Domain-separated digest of serving endpoint/configuration.
    pub endpoint_fingerprint: String,
    /// Domain-separated account-isolation digest, not an account id or token.
    pub account_fingerprint: String,
}

/// Fixed check outcome; inconclusive failures never become support removals.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelCheckStatus {
    /// Completed generation.
    Working,
    /// Definitively unsupported serving surface.
    Unsupported,
    /// Account entitlement denial.
    AccountDenied,
    /// No definitive result.
    Inconclusive,
    /// Admission deadline elapsed.
    Timeout,
    /// Cancelled without a definitive result.
    Cancelled,
}

/// Normalized diagnostic reason without arbitrary provider error text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelCheckReason {
    /// Generation succeeded.
    ObservedSuccess,
    /// Provider classifier established unsupported surface.
    ProviderSurfaceUnsupported,
    /// Provider classifier established account denial.
    AccountDenied,
    /// Failure could not be classified definitively.
    InconclusiveProviderFailure,
    /// Provider emitted no definitive observation.
    NoDefinitiveObservation,
    /// Deadline elapsed.
    Timeout,
    /// Operation cancelled.
    Cancelled,
    /// Provider spending was not explicitly enabled.
    RequestsNotAllowed,
    /// Local check admission rejected the request.
    InvalidRequest,
    /// Optional evidence store unavailable; other application domains remain usable.
    EvidenceStoreUnavailable,
}

/// One completed normalized check, exposing no prompt, response, or raw error.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelCheckResult {
    /// Exact requested model id.
    pub model_id: String,
    /// Definitive or inconclusive result.
    pub status: ModelCheckStatus,
    /// Fixed diagnostic reason.
    pub reason: ModelCheckReason,
    /// True only after atomic evidence publication succeeds.
    pub evidence_persisted: bool,
    /// Actual attempted scope, absent when no request was admitted.
    pub scope: Option<ModelCheckScope>,
}

/// Provider-owned normalized observation of an actual admitted model attempt.
/// Inconclusive statuses are diagnostic only and must not become durable support facts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelAvailabilityObservation {
    /// Actual provider-native model id.
    pub model_id: String,
    /// Normalized definitive or inconclusive outcome.
    pub status: ModelCheckStatus,
    /// Fixed diagnostic reason, never a raw provider error.
    pub reason: ModelCheckReason,
    /// Actual auth candidate and serving identity.
    pub scope: ModelCheckScope,
    /// Request admission timestamp, before provider I/O.
    pub attempt_started_at_ms: u64,
    /// Admission ordinal, not completion sequence.
    pub attempt_ordinal: u64,
    /// Observation completion time.
    pub observed_at_ms: u64,
}

/// Bounded batch report in request order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelCheckReport {
    /// One result per admitted/requested model id.
    pub results: Vec<ModelCheckResult>,
}

/// Model listing response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelList {
    pub models: Vec<ModelInfo>,
    #[serde(default)]
    pub catalog: ModelCatalogHints,
}

/// Model metadata exposed by a provider.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelInfo {
    pub model_id: String,
    pub display_name: String,
    #[serde(default)]
    pub is_default: bool,
    #[serde(default)]
    pub context_window: Option<u32>,
    #[serde(default)]
    pub max_output_tokens: Option<u32>,
    /// Maximum base64-encoded bytes accepted for one image input.
    #[serde(default)]
    pub max_image_input_base64_bytes: Option<u64>,
    #[serde(default)]
    pub capabilities: BTreeSet<ModelCapability>,
    /// Granular model claims. Missing claims are unknown and never guaranteed.
    #[serde(default)]
    pub feature_support: ModelFeatureSupport,
    #[serde(default)]
    pub reasoning: Option<ModelReasoningInfo>,
    #[serde(default)]
    pub cache: ModelCacheInfo,
    #[serde(default)]
    pub metadata_source: Option<ModelMetadataSource>,
    #[serde(default)]
    pub pricing: Option<ModelPricingInfo>,
    /// Provider API surface required to invoke this model, when known.
    ///
    /// Lets the host route a turn to the correct provider adapter (for example Bedrock Converse
    /// vs the Anthropic Messages surface) instead of guessing from the model id.
    #[serde(default)]
    pub api_surface: Option<ModelApiSurface>,
    #[serde(default, skip)]
    pub visibility: ModelVisibility,
}

/// Provider API surface a model must be invoked through.
///
/// This is the provider-neutral semantic the host carries so a provider adapter can select the
/// correct native transport without reimplementing model identity matching.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelApiSurface {
    /// Amazon Bedrock Converse / `ConverseStream` API.
    Converse,
    /// Amazon Bedrock `InvokeModel` API.
    InvokeModel,
    /// Anthropic Messages API surface (`/anthropic/v1/messages`).
    Messages,
    /// `OpenAI` Responses API surface (for example `/openai/v1/responses`).
    Responses,
}

/// Model picker/list visibility metadata.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelVisibility {
    #[default]
    Visible,
    Ignored {
        source: ModelVisibilitySource,
        rule: String,
    },
    Unsupported {
        reason: String,
    },
}

/// Source of a model visibility decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelVisibilitySource {
    Config,
    State,
    Both,
}

/// Model token pricing metadata.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelPricingInfo {
    /// ISO 4217 currency code, for example `USD`.
    pub currency: String,
    /// Pricing unit for each token bucket.
    pub unit: ModelPricingUnit,
    /// Price for uncached input tokens.
    #[serde(default)]
    pub input: Option<ModelTokenPrice>,
    /// Price for cached input tokens.
    #[serde(default)]
    pub cached_input: Option<ModelTokenPrice>,
    /// Price for input tokens written to an explicit prompt cache.
    #[serde(default)]
    pub cache_write_input: Option<ModelTokenPrice>,
    /// Price for generated output tokens.
    #[serde(default)]
    pub output: Option<ModelTokenPrice>,
    /// Conditional token-pricing rules. Empty means the legacy flat buckets above are authoritative.
    #[serde(default)]
    pub rules: Vec<ModelPricingRule>,
    /// Provider/catalog publication or effective revision used for these prices.
    #[serde(default)]
    pub revision: Option<String>,
    /// Request-input threshold separating short and long context pricing classes.
    #[serde(default)]
    pub context_threshold_tokens: Option<u64>,
    /// Price source.
    pub source: ModelPricingSource,
}

/// One normalized conditional token-pricing rule.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ModelPricingRule {
    /// Billed token category.
    pub bucket: ModelPricingBucket,
    /// Optional modality restriction. `None` applies only when no modality split is required.
    #[serde(default)]
    pub modality: Option<ModelTokenModality>,
    /// Optional effective service tier.
    #[serde(default)]
    pub service_tier: Option<String>,
    /// Optional invocation class.
    #[serde(default)]
    pub invocation_class: Option<ModelInvocationClass>,
    /// Optional cache retention required by this rule.
    #[serde(default)]
    pub cache_ttl_seconds: Option<u64>,
    /// Inclusive minimum complete request-input size selecting this rule.
    #[serde(default)]
    pub min_request_input_tokens: Option<u64>,
    /// Inclusive maximum complete request-input size selecting this rule.
    #[serde(default)]
    pub max_request_input_tokens: Option<u64>,
    /// Optional billing scope, such as in-region, geo, or global routing.
    #[serde(default)]
    pub billing_scope: Option<String>,
    /// Token price for this condition.
    pub price: ModelTokenPrice,
}

/// Normalized billed token category.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelPricingBucket {
    Input,
    CacheReadInput,
    CacheWriteInput,
    Output,
}

/// Provider-neutral token modality.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelTokenModality {
    Text,
    Image,
    Audio,
    Video,
}

/// Invocation class affecting usage-based pricing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelInvocationClass {
    OnDemand,
    Batch,
}

/// Pricing context confirmed or derived for one provider round.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelPricingContext {
    #[serde(default)]
    pub service_tier: Option<String>,
    #[serde(default)]
    pub invocation_class: Option<ModelInvocationClass>,
    #[serde(default)]
    pub billing_scope: Option<String>,
    #[serde(default)]
    pub request_input_tokens: Option<u64>,
    #[serde(default)]
    pub cache_ttl_seconds: Option<u64>,
}

/// Detailed provider-reported token usage for one independently priced category.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelTokenUsageDetail {
    pub bucket: ModelPricingBucket,
    pub modality: ModelTokenModality,
    pub tokens: u32,
    #[serde(default)]
    pub cache_ttl_seconds: Option<u64>,
}

/// Model pricing unit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelPricingUnit {
    /// Prices are expressed per one million tokens.
    PerMillionTokens,
}

/// Price for a token bucket.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ModelTokenPrice {
    /// Price in micros of the pricing currency.
    pub micros: u64,
}

impl ModelTokenPrice {
    /// Construct a token price from currency micros.
    #[must_use]
    pub const fn from_micros(micros: u64) -> Self {
        Self { micros }
    }
}

/// Source used by a provider to resolve model pricing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelPricingSource {
    UserOverride,
    ProviderApi,
    RemoteCatalog,
    BundledCatalog,
    PatternMatch,
    Unknown,
}

/// Normalize a provider service-tier label to the model-catalog vocabulary.
///
/// Provider defaults (`default` and `auto`) are represented as `standard`, and `fast` as
/// `priority`. Other labels are trimmed and ASCII-lowercased for stable catalog rule matching.
#[must_use]
pub fn normalize_model_service_tier(service_tier: &str) -> String {
    let normalized = service_tier.trim().to_ascii_lowercase();
    match normalized.as_str() {
        "auto" | "default" => "standard".to_string(),
        "fast" => "priority".to_string(),
        _ => normalized,
    }
}

/// Resolve normalized billing scope from an authoritative effective provider model identifier.
///
/// Bedrock-style `global.` identifiers are global, supported geographic inference-profile prefixes
/// are geo-scoped, and all other effective identifiers are in-region.
#[must_use]
pub fn model_billing_scope_from_effective_id(model_id: &str) -> String {
    if model_id.starts_with("global.") {
        "global"
    } else if model_id
        .split_once('.')
        .is_some_and(|(prefix, _)| matches!(prefix, "us" | "eu" | "apac" | "in"))
    {
        "geo"
    } else {
        "in_region"
    }
    .to_string()
}

/// Estimated model-call cost.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelCostEstimate {
    /// ISO 4217 currency code.
    pub currency: String,
    /// Total estimated cost in micros of the pricing currency.
    pub total_micros: u64,
    /// Per-bucket estimated cost components.
    #[serde(default)]
    pub components: Vec<ModelCostComponent>,
    /// Price metadata source used for the estimate.
    pub source: ModelPricingSource,
    /// Provider/catalog revision used for the estimate.
    #[serde(default)]
    pub revision: Option<String>,
}

/// One component of an estimated model-call cost.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelCostComponent {
    pub bucket: ModelPricingBucket,
    #[serde(default)]
    pub modality: Option<ModelTokenModality>,
    pub tokens: u32,
    pub price: ModelTokenPrice,
    pub cost_micros: u64,
}

impl ModelPricingInfo {
    /// Explain a failed estimate using normalized usage facts.
    /// Call only after `estimate_cost` returns `None`.
    #[must_use]
    pub fn cost_unavailable_reason(
        &self,
        usage: &TokenUsage,
    ) -> bcode_session_models::SessionCostUnavailableReason {
        use bcode_session_models::SessionCostUnavailableReason as Reason;
        if usage.input_tokens.is_none() || usage.output_tokens.is_none() {
            return Reason::ProviderUsageIncomplete;
        }
        if !usage.has_valid_input_breakdown() {
            return Reason::ConflictingUsage;
        }
        if !usage.details.is_empty() && normalized_pricing_usages(usage).is_none() {
            return Reason::DetailedUsageUnavailable;
        }
        if usage.details.is_empty()
            && ((self.cached_input.is_some()
                || self
                    .rules
                    .iter()
                    .any(|rule| rule.bucket == ModelPricingBucket::CacheReadInput))
                && usage.cached_input_tokens.is_none()
                || (self.cache_write_input.is_some()
                    || self
                        .rules
                        .iter()
                        .any(|rule| rule.bucket == ModelPricingBucket::CacheWriteInput))
                    && usage.cache_write_input_tokens.is_none())
        {
            return Reason::ProviderUsageIncomplete;
        }
        if self.rules.iter().any(|rule| {
            rule.service_tier.is_some() && usage.pricing_context.service_tier.is_none()
                || rule.invocation_class.is_some()
                    && usage.pricing_context.invocation_class.is_none()
                || rule.billing_scope.is_some() && usage.pricing_context.billing_scope.is_none()
                || (rule.min_request_input_tokens.is_some()
                    || rule.max_request_input_tokens.is_some())
                    && usage.pricing_context.request_input_tokens.is_none()
        }) {
            return Reason::RequiredPricingContextUnavailable;
        }
        Reason::PricingRuleUnavailableOrAmbiguous
    }

    /// Estimate cost for provider-reported token usage.
    /// Returns `Some` only when the provider reported complete input/output usage and every
    /// non-zero separately priced cache bucket has corresponding pricing. Conditional pricing
    /// rules are selected using the provider-confirmed pricing context carried by the usage.
    /// Legitimate zero-cost or sub-micro estimates remain `Some(0)`. Returns `None` rather than
    /// silently producing a partial total when usage or pricing coverage is incomplete.
    #[must_use]
    pub fn estimate_cost(&self, usage: &TokenUsage) -> Option<ModelCostEstimate> {
        if !self.rules.is_empty() {
            return self.estimate_cost_with_context(usage, &usage.pricing_context);
        }
        let input = usage.input_tokens?;
        let output = usage.output_tokens?;
        let normalized = normalized_pricing_usages(usage)?;
        if !usage.details.is_empty() {
            let components = normalized
                .iter()
                .map(|detail| {
                    let price = match detail.bucket {
                        ModelPricingBucket::Input => self.input,
                        ModelPricingBucket::CacheReadInput => self.cached_input,
                        ModelPricingBucket::CacheWriteInput => self.cache_write_input,
                        ModelPricingBucket::Output => self.output,
                    }?;
                    Some(ModelCostComponent {
                        bucket: detail.bucket,
                        modality: Some(detail.modality),
                        tokens: detail.tokens,
                        price,
                        cost_micros: price_bucket_micros(detail.tokens, Some(price))?,
                    })
                })
                .collect::<Option<Vec<_>>>()?;
            return Some(ModelCostEstimate {
                currency: self.currency.clone(),
                total_micros: components.iter().try_fold(0_u64, |total, component| {
                    total.checked_add(component.cost_micros)
                })?,
                components,
                source: self.source,
                revision: self.revision.clone(),
            });
        }
        let cached = usage.cached_input_tokens.unwrap_or_default();
        let cache_write = usage.cache_write_input_tokens.unwrap_or_default();
        if self.cached_input.is_some() && usage.cached_input_tokens.is_none()
            || self.cache_write_input.is_some() && usage.cache_write_input_tokens.is_none()
        {
            return None;
        }
        let uncached_input = input.saturating_sub(cached).saturating_sub(cache_write);
        if uncached_input > 0 && self.input.is_none()
            || cached > 0 && self.cached_input.is_none()
            || cache_write > 0 && self.cache_write_input.is_none()
            || output > 0 && self.output.is_none()
        {
            return None;
        }
        let components = [
            (ModelPricingBucket::Input, uncached_input, self.input),
            (
                ModelPricingBucket::CacheReadInput,
                cached,
                self.cached_input,
            ),
            (
                ModelPricingBucket::CacheWriteInput,
                cache_write,
                self.cache_write_input,
            ),
            (ModelPricingBucket::Output, output, self.output),
        ]
        .into_iter()
        .filter(|(_, tokens, _)| *tokens > 0)
        .map(|(bucket, tokens, price)| {
            let price = price?;
            Some(ModelCostComponent {
                bucket,
                modality: Some(ModelTokenModality::Text),
                tokens,
                price,
                cost_micros: price_bucket_micros(tokens, Some(price))?,
            })
        })
        .collect::<Option<Vec<_>>>()?;
        let total_micros = components.iter().try_fold(0_u64, |total, component| {
            total.checked_add(component.cost_micros)
        })?;
        Some(ModelCostEstimate {
            currency: self.currency.clone(),
            total_micros,
            components,
            source: self.source,
            revision: self.revision.clone(),
        })
    }

    /// Estimate one provider round using conditional normalized pricing rules.
    #[must_use]
    pub fn estimate_cost_with_context(
        &self,
        usage: &TokenUsage,
        context: &ModelPricingContext,
    ) -> Option<ModelCostEstimate> {
        if self.rules.is_empty() {
            return self.estimate_cost(usage);
        }
        let usages = normalized_pricing_usages(usage)?;
        // Missing cache counters are unknown, not an implicit cold cache. Detailed
        // usage can prove coverage, including a provider-contract zero bucket.
        if usage.details.is_empty()
            && self.rules.iter().any(|rule| match rule.bucket {
                ModelPricingBucket::CacheReadInput => usage.cached_input_tokens.is_none(),
                ModelPricingBucket::CacheWriteInput => usage.cache_write_input_tokens.is_none(),
                ModelPricingBucket::Input | ModelPricingBucket::Output => false,
            })
        {
            return None;
        }
        if usage.details.is_empty()
            && self.rules.iter().any(|rule| {
                rule.modality
                    .is_some_and(|modality| modality != ModelTokenModality::Text)
            })
        {
            return None;
        }
        let mut components = Vec::with_capacity(usages.len());
        for usage in usages {
            let matching = self
                .rules
                .iter()
                .filter(|rule| pricing_rule_matches(rule, &usage, context))
                .collect::<Vec<_>>();
            let [rule] = matching.as_slice() else {
                return None;
            };
            let cost_micros = price_bucket_micros(usage.tokens, Some(rule.price))?;
            components.push(ModelCostComponent {
                bucket: usage.bucket,
                modality: Some(usage.modality),
                tokens: usage.tokens,
                price: rule.price,
                cost_micros,
            });
        }
        Some(ModelCostEstimate {
            currency: self.currency.clone(),
            total_micros: components.iter().try_fold(0_u64, |total, component| {
                total.checked_add(component.cost_micros)
            })?,
            components,
            source: self.source,
            revision: self.revision.clone(),
        })
    }
}

fn detailed_input_tokens(details: &[ModelTokenUsageDetail]) -> u64 {
    details.iter().fold(0_u64, |total, detail| {
        if matches!(
            detail.bucket,
            ModelPricingBucket::Input
                | ModelPricingBucket::CacheReadInput
                | ModelPricingBucket::CacheWriteInput
        ) {
            total.saturating_add(u64::from(detail.tokens))
        } else {
            total
        }
    })
}

fn normalized_pricing_usages(usage: &TokenUsage) -> Option<Vec<ModelTokenUsageDetail>> {
    let input = usage.input_tokens?;
    let output = usage.output_tokens?;
    if usage
        .total_tokens
        .is_some_and(|total| u64::from(total) < u64::from(input) + u64::from(output))
        || usage
            .reasoning_tokens
            .is_some_and(|reasoning| reasoning > output)
        || !usage.has_valid_input_breakdown()
    {
        return None;
    }
    if !usage.details.is_empty() {
        let mut identities = std::collections::BTreeSet::new();
        let mut buckets = std::collections::BTreeMap::<ModelPricingBucket, u64>::new();
        for detail in &usage.details {
            if !identities.insert((detail.bucket, detail.modality, detail.cache_ttl_seconds)) {
                return None;
            }
            let total = buckets.entry(detail.bucket).or_default();
            *total = total.checked_add(u64::from(detail.tokens))?;
        }
        let bucket = |kind| buckets.get(&kind).copied().unwrap_or_default();
        if detailed_input_tokens(&usage.details) != u64::from(input)
            || bucket(ModelPricingBucket::Output) != u64::from(output)
            || usage.cached_input_tokens.is_some_and(|tokens| {
                bucket(ModelPricingBucket::CacheReadInput) != u64::from(tokens)
            })
            || usage.cache_write_input_tokens.is_some_and(|tokens| {
                bucket(ModelPricingBucket::CacheWriteInput) != u64::from(tokens)
            })
        {
            return None;
        }
        return Some(
            usage
                .details
                .iter()
                .filter(|detail| detail.tokens > 0)
                .cloned()
                .collect(),
        );
    }
    let cached = usage.cached_input_tokens.unwrap_or_default();
    let cache_write = usage.cache_write_input_tokens.unwrap_or_default();
    let mut details = Vec::new();
    let uncached = input.saturating_sub(cached).saturating_sub(cache_write);
    for (bucket, tokens) in [
        (ModelPricingBucket::Input, uncached),
        (ModelPricingBucket::CacheReadInput, cached),
        (ModelPricingBucket::CacheWriteInput, cache_write),
        (ModelPricingBucket::Output, output),
    ] {
        if tokens > 0 {
            details.push(ModelTokenUsageDetail {
                bucket,
                modality: ModelTokenModality::Text,
                tokens,
                cache_ttl_seconds: None,
            });
        }
    }
    Some(details)
}

fn pricing_rule_matches(
    rule: &ModelPricingRule,
    usage: &ModelTokenUsageDetail,
    context: &ModelPricingContext,
) -> bool {
    rule.bucket == usage.bucket
        && rule
            .modality
            .is_none_or(|modality| modality == usage.modality)
        && rule
            .service_tier
            .as_deref()
            .is_none_or(|tier| context.service_tier.as_deref() == Some(tier))
        && rule
            .invocation_class
            .is_none_or(|class| context.invocation_class == Some(class))
        && rule
            .billing_scope
            .as_deref()
            .is_none_or(|scope| context.billing_scope.as_deref() == Some(scope))
        && rule
            .cache_ttl_seconds
            .is_none_or(|ttl| usage.cache_ttl_seconds.or(context.cache_ttl_seconds) == Some(ttl))
        && rule.min_request_input_tokens.is_none_or(|minimum| {
            context
                .request_input_tokens
                .is_some_and(|tokens| tokens >= minimum)
        })
        && rule.max_request_input_tokens.is_none_or(|maximum| {
            context
                .request_input_tokens
                .is_some_and(|tokens| tokens <= maximum)
        })
}

fn price_bucket_micros(tokens: u32, price: Option<ModelTokenPrice>) -> Option<u64> {
    u64::try_from(u128::from(tokens) * u128::from(price?.micros) / 1_000_000).ok()
}

/// Source used by a provider to resolve model metadata such as token limits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelMetadataSource {
    ConfigOverride,
    ProviderApi,
    /// Remote model catalog.
    RemoteCatalog,
    /// Catalog embedded in the Bcode binary.
    BundledCatalog,
    PatternMatch,
    ProviderDefault,
    ProviderLive,
    Unknown,
}

/// Per-model/provider cache and continuation capabilities.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelCacheInfo {
    #[serde(default)]
    pub capabilities: BTreeSet<ModelCacheCapability>,
    /// Provider/model-supported explicit prompt-cache TTLs in seconds.
    #[serde(default)]
    pub ttl_seconds: BTreeSet<u64>,
    /// Minimum stable prefix length, in tokens, before the provider caches a prefix.
    ///
    /// `None` means the minimum is unknown; hosts should then apply their own conservative
    /// default rather than assuming every prefix is cacheable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_prefix_tokens: Option<u64>,
}

/// Provider cache/continuation capability.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelCacheCapability {
    PromptCacheKey,
    AutomaticPrefixCache,
    ExplicitCachePoints,
    CacheUsageReporting,
    /// Provider-private continuation state, such as encrypted reasoning items.
    ProviderState,
    PreviousResponseId,
}

/// Source of model reasoning capability metadata.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelReasoningCapabilitySource {
    /// No source was provided.
    #[default]
    Unknown,
    /// User or administrator configuration override.
    ConfigOverride,
    /// Provider model metadata explicitly declared the values.
    ProviderMetadata,
    /// Bcode inferred values from a maintained provider/model compatibility table.
    KnownModelTable,
    /// Generic compatibility fallback; the provider may reject unsupported values.
    GenericFallback,
}

/// Normalized shape a model uses to control reasoning/thinking work.
///
/// Providers express extended thinking in different ways. This is the provider-neutral semantic
/// the rest of Bcode carries so provider adapters can emit the correct native request shape
/// without reimplementing model identity matching.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReasoningControl {
    /// Reasoning depth is requested as an explicit token budget.
    Budget,
    /// The model allocates reasoning depth itself, guided by a named effort level.
    Adaptive,
}

/// Per-model reasoning/thinking controls exposed by a provider.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelReasoningInfo {
    /// Normalized reasoning-control shape, when known.
    ///
    /// `None` means the control shape was not declared; providers keep their historical default.
    #[serde(default)]
    pub control: Option<ReasoningControl>,
    /// Provider-native effort values accepted by the model.
    #[serde(default)]
    pub effort_values: Vec<String>,
    /// Provider-native default effort value, when known.
    #[serde(default)]
    pub default_effort: Option<String>,
    /// Whether provider-visible reasoning summaries can be requested.
    #[serde(default)]
    pub visible_summary_supported: bool,
    /// Provider-native summary/detail values accepted by the model.
    #[serde(default)]
    pub summary_values: Vec<String>,
    /// Provider-native default summary/detail value, when known.
    #[serde(default)]
    pub default_summary: Option<String>,
    /// Whether raw provider reasoning text can be requested.
    #[serde(default)]
    pub raw_reasoning_supported: bool,
    /// Source of this capability metadata.
    #[serde(default)]
    pub source: ModelReasoningCapabilitySource,
}

/// Return advertised reasoning-effort values in stable semantic order.
///
/// Known provider-portable values are ordered from least to greatest effort. Unknown
/// provider-native values remain available after known values in lexical order. Duplicate values
/// are removed, and values not advertised by the provider are never introduced.
#[must_use]
pub fn ordered_reasoning_effort_values(values: &[String]) -> Vec<String> {
    const KNOWN_VALUES: [&str; 7] = ["none", "minimal", "low", "medium", "high", "xhigh", "max"];

    let advertised = values.iter().map(String::as_str).collect::<BTreeSet<_>>();
    let mut ordered = KNOWN_VALUES
        .into_iter()
        .filter(|value| advertised.contains(value))
        .map(ToOwned::to_owned)
        .collect::<Vec<_>>();
    ordered.extend(
        advertised
            .into_iter()
            .filter(|value| !KNOWN_VALUES.contains(value))
            .map(ToOwned::to_owned),
    );
    ordered
}

/// Return the effort following `current` in semantic advertised order, wrapping at the end.
#[must_use]
pub fn next_reasoning_effort_value(values: &[String], current: Option<&str>) -> Option<String> {
    let values = ordered_reasoning_effort_values(values);
    let current_index =
        current.and_then(|current| values.iter().position(|value| value == current));
    let next_index = current_index.map_or(0, |index| (index + 1) % values.len());
    values.get(next_index).cloned()
}

#[cfg(test)]
mod reasoning_effort_order_tests {
    use super::{next_reasoning_effort_value, ordered_reasoning_effort_values};

    fn values(values: &[&str]) -> Vec<String> {
        values.iter().map(ToString::to_string).collect()
    }

    #[test]
    fn orders_known_efforts_semantically_and_removes_duplicates() {
        let advertised = values(&[
            "xhigh", "medium", "none", "high", "minimal", "low", "max", "low",
        ]);

        assert_eq!(
            ordered_reasoning_effort_values(&advertised),
            values(&["none", "minimal", "low", "medium", "high", "xhigh", "max"])
        );
    }

    #[test]
    fn preserves_only_advertised_subset_values() {
        assert_eq!(
            ordered_reasoning_effort_values(&values(&["high", "low"])),
            values(&["low", "high"])
        );
    }

    #[test]
    fn places_unknown_values_after_known_values_deterministically() {
        assert_eq!(
            ordered_reasoning_effort_values(&values(&["turbo", "high", "adaptive", "low"])),
            values(&["low", "high", "adaptive", "turbo"])
        );
    }

    #[test]
    fn next_value_advances_unknown_current_from_first_and_wraps() {
        let advertised = values(&["high", "none", "low"]);
        assert_eq!(
            next_reasoning_effort_value(&advertised, Some("unknown")).as_deref(),
            Some("none")
        );
        assert_eq!(
            next_reasoning_effort_value(&advertised, Some("none")).as_deref(),
            Some("low")
        );
        assert_eq!(
            next_reasoning_effort_value(&advertised, Some("high")).as_deref(),
            Some("none")
        );
        assert_eq!(next_reasoning_effort_value(&[], None), None);
    }

    #[test]
    fn empty_advertisement_stays_empty() {
        assert_eq!(
            ordered_reasoning_effort_values(&[]),
            [] as [std::string::String; 0]
        );
    }
}

/// Per-model capability.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelCapability {
    StreamingText,
    ToolCalls,
    ParallelToolCalls,
    JsonMode,
    Reasoning,
    ImageInput,
    PromptCaching,
    NativeWebSearch,
    CodeSearch,
}

/// User-facing thinking / reasoning effort level for models that support it.
/// Maps to provider-specific parameters (e.g. `reasoning_effort` or budget).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReasoningEffort {
    Low,
    Medium,
    High,
}

/// Provider configuration validation request.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ValidateConfigRequest {
    #[serde(default)]
    pub profile: Option<String>,
    #[serde(default)]
    pub config: BTreeMap<String, String>,
    /// Provider context to validate, including transient auth and endpoint settings.
    #[serde(default)]
    pub provider_context: ProviderRequestContext,
}

/// Binary-codec-safe provider-native request option value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ProviderRequestValue {
    Null,
    Bool(bool),
    Number(String),
    String(String),
    Array(Vec<Self>),
    Object(BTreeMap<String, Self>),
}

impl From<serde_json::Value> for ProviderRequestValue {
    fn from(value: serde_json::Value) -> Self {
        match value {
            serde_json::Value::Null => Self::Null,
            serde_json::Value::Bool(value) => Self::Bool(value),
            serde_json::Value::Number(value) => Self::Number(value.to_string()),
            serde_json::Value::String(value) => Self::String(value),
            serde_json::Value::Array(values) => {
                Self::Array(values.into_iter().map(Self::from).collect())
            }
            serde_json::Value::Object(values) => Self::Object(
                values
                    .into_iter()
                    .map(|(key, value)| (key, Self::from(value)))
                    .collect(),
            ),
        }
    }
}

impl From<ProviderRequestValue> for serde_json::Value {
    fn from(value: ProviderRequestValue) -> Self {
        match value {
            ProviderRequestValue::Null => Self::Null,
            ProviderRequestValue::Bool(value) => Self::Bool(value),
            ProviderRequestValue::Number(value) => value
                .parse::<serde_json::Number>()
                .map_or_else(|_| Self::String(value), Self::Number),
            ProviderRequestValue::String(value) => Self::String(value),
            ProviderRequestValue::Array(values) => {
                Self::Array(values.into_iter().map(Self::from).collect())
            }
            ProviderRequestValue::Object(values) => Self::Object(
                values
                    .into_iter()
                    .map(|(key, value)| (key, Self::from(value)))
                    .collect(),
            ),
        }
    }
}

/// Auth/security diagnostic surfaced while resolving provider credentials.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderAuthDiagnostic {
    /// Severity level, for example `info`, `warning`, or `error`.
    pub severity: String,
    /// Stable diagnostic code.
    pub code: String,
    /// Human-readable diagnostic message.
    pub message: String,
    /// Optional remediation guidance.
    #[serde(default)]
    pub remediation: Option<String>,
}

/// Provider-neutral authentication material resolved by the client from the selected auth profile.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderAuthContext {
    /// Auth profile ID selected by model/profile resolution.
    #[serde(default)]
    pub profile: Option<String>,
    /// Auth backend used to materialize the credentials, for example `sshenv`.
    #[serde(default)]
    pub backend: Option<String>,
    /// Provider/plugin-specific auth scheme, for example `api_key` or `chatgpt`.
    #[serde(default)]
    pub scheme: Option<String>,
    /// Canonical secret names to secret values, for example `api_key`.
    #[serde(default)]
    pub credentials: BTreeMap<String, ProviderAuthCredential>,
    /// Non-secret auth attributes, for example region/profile/base URL hints.
    #[serde(default)]
    pub attributes: BTreeMap<String, String>,
    /// Optional persistence references for credentials that can be refreshed/updated.
    #[serde(default)]
    pub storage: BTreeMap<String, ProviderAuthStorageRef>,
    /// Non-secret diagnostics produced while materializing auth.
    #[serde(default)]
    pub diagnostics: Vec<ProviderAuthDiagnostic>,
}

/// Secret credential value supplied to a provider plugin.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderAuthCredential {
    pub value: String,
    #[serde(default)]
    pub source: Option<String>,
}

/// Location where a credential can be updated after refresh/login.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderAuthStorageRef {
    pub backend: String,
    pub profile: String,
    pub key: String,
    #[serde(default)]
    pub vault: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderAuthCandidate {
    /// Auth profile name for this candidate.
    #[serde(default)]
    pub profile: Option<String>,
    /// Semantic auth material for this candidate.
    #[serde(default)]
    pub auth: ProviderAuthContext,
    /// Compatibility environment values scoped to this candidate.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
}

/// Auth pool routing settings resolved from declarative configuration.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderAuthPoolRouting {
    /// Strategy used after pre-routing modifiers such as priming are satisfied.
    #[serde(default)]
    pub strategy: Option<String>,
    /// Whether to route once to unprimed profiles before normal strategy selection.
    #[serde(default)]
    pub priming_enabled: bool,
    /// Whether priming should include the primary selected auth profile.
    #[serde(default)]
    pub priming_include_primary: bool,
    /// Optional duration after which local fallback priming should be attempted again.
    #[serde(default)]
    pub priming_reprime_after: Option<String>,
    /// Whether provider-confirmed usage windows should drive priming when available.
    #[serde(default)]
    pub priming_provider_windows: bool,
    /// Local fallback duration used when provider usage windows are unavailable.
    #[serde(default)]
    pub priming_fallback_reprime_after: Option<String>,
    /// Required provider usage windows grouped by meter id.
    #[serde(default)]
    pub priming_required_windows: BTreeMap<String, Vec<String>>,
}

/// Request for provider-confirmed auth usage window discovery.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthUsageRequest {
    /// Provider context identifying the auth profile to inspect.
    #[serde(default)]
    pub provider_context: ProviderRequestContext,
    /// Optional usage meter ids the caller is interested in.
    #[serde(default)]
    pub meter_ids: Vec<String>,
}

/// Provider-confirmed auth usage window discovery response.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthUsageResponse {
    /// Whether this provider/auth mode supports usage window discovery.
    #[serde(default)]
    pub supported: bool,
    /// Optional degraded-state explanation when discovery could not produce complete data.
    #[serde(default)]
    pub degraded_reason: Option<String>,
    /// Optional debug metadata useful for provider integration diagnostics.
    #[serde(default)]
    pub debug: BTreeMap<String, String>,
    /// Optional provider capability metadata for this usage response.
    #[serde(default)]
    pub capabilities: AuthUsageCapabilities,
    /// Usage meters returned by the provider.
    #[serde(default)]
    pub meters: Vec<AuthUsageMeterSnapshot>,
    /// Provider-selected windows applicable to automatic priming. Absent means unknown.
    #[serde(default)]
    pub priming_windows: Option<BTreeMap<String, Vec<String>>>,
    /// Summary of banked rate-limit reset credits returned with usage, when available.
    #[serde(default)]
    pub reset_credits: Option<AuthResetCreditsSummary>,
}

/// Provider capability metadata for auth usage discovery.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthUsageCapabilities {
    /// Provider-supported usage capability flags.
    #[serde(default)]
    pub features: BTreeSet<AuthUsageCapability>,
}

/// Individual provider capability for auth usage discovery.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthUsageCapability {
    /// The provider can fetch fresh usage from an upstream service.
    Refresh,
    /// Returned windows may include reset timestamps.
    WindowReset,
    /// Returned windows may include percent usage.
    UsedPercent,
    /// Returned windows may include absolute usage/limit amounts.
    AbsoluteAmounts,
    /// The provider also supports explicit auth priming.
    Priming,
    /// The provider can report banked rate-limit reset credits.
    ResetCredits,
}

/// Provider usage meter containing one or more windows.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthUsageMeterSnapshot {
    /// Stable provider meter id, for example `codex` or `tokens`.
    pub meter_id: String,
    /// Human-readable meter name.
    #[serde(default)]
    pub meter_name: Option<String>,
    /// Provider windows for this meter.
    #[serde(default)]
    pub windows: Vec<AuthUsageWindowSnapshot>,
}

/// Provider-confirmed usage state for one metering window.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthUsageWindowSnapshot {
    /// Stable window id within the meter, for example `primary`, `secondary`, `5h`, or `7d`.
    pub window_id: String,
    /// Window length in seconds when known.
    #[serde(default)]
    pub window_duration_secs: Option<u64>,
    /// Provider reset timestamp in Unix seconds when known.
    #[serde(default)]
    pub resets_at_unix: Option<u64>,
    /// Usage percentage when known. Integer to preserve provider-rounded values exactly.
    #[serde(default)]
    pub used_percent: Option<u32>,
    /// Absolute usage amount when known.
    #[serde(default)]
    pub used_amount: Option<u64>,
    /// Absolute limit amount when known.
    #[serde(default)]
    pub limit_amount: Option<u64>,
    /// Local observation timestamp in Unix seconds.
    #[serde(default)]
    pub observed_at_unix: u64,
    /// Provider/source identifier for this observation.
    #[serde(default)]
    pub source: Option<String>,
}

/// Summary of banked rate-limit reset credits.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthResetCreditsSummary {
    /// Number of reset credits currently available.
    #[serde(default)]
    pub available_count: u32,
}

/// Request for listing provider auth rate-limit reset credits.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthResetCreditsRequest {
    /// Provider context identifying the auth profile to inspect.
    #[serde(default)]
    pub provider_context: ProviderRequestContext,
}

/// Provider auth rate-limit reset credit listing response.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthResetCreditsResponse {
    /// Whether this provider/auth mode supports reset credits.
    #[serde(default)]
    pub supported: bool,
    /// Optional degraded-state explanation when discovery could not produce complete data.
    #[serde(default)]
    pub degraded_reason: Option<String>,
    /// Number of reset credits currently available.
    #[serde(default)]
    pub available_count: u32,
    /// Detailed reset credit rows when available.
    #[serde(default)]
    pub credits: Vec<AuthResetCreditSnapshot>,
    /// Optional debug metadata useful for provider integration diagnostics.
    #[serde(default)]
    pub debug: BTreeMap<String, String>,
}

/// One banked rate-limit reset credit.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthResetCreditSnapshot {
    /// Opaque provider credit id.
    pub credit_id: String,
    /// Provider reset type, for example `codex_rate_limits`.
    pub reset_type: String,
    /// Provider status, for example `available`, `redeeming`, or `redeemed`.
    pub status: String,
    /// Provider-granted timestamp, usually RFC 3339.
    pub granted_at: String,
    /// Provider expiration timestamp, usually RFC 3339.
    #[serde(default)]
    pub expires_at: Option<String>,
    /// Provider display title.
    #[serde(default)]
    pub title: Option<String>,
    /// Provider display description.
    #[serde(default)]
    pub description: Option<String>,
}

/// Request for consuming one provider auth rate-limit reset credit.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthResetCreditConsumeRequest {
    /// Provider context identifying the auth profile to mutate.
    #[serde(default)]
    pub provider_context: ProviderRequestContext,
    /// Idempotency key for one logical reset attempt.
    pub redeem_request_id: String,
    /// Optional opaque provider credit id to consume.
    #[serde(default)]
    pub credit_id: Option<String>,
}

/// Result of consuming one provider auth rate-limit reset credit.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthResetCreditConsumeResponse {
    /// Consume operation status.
    pub status: AuthResetCreditConsumeStatus,
    /// Provider code returned by the consume endpoint.
    #[serde(default)]
    pub provider_code: Option<String>,
    /// Number of rate-limit windows reset by the provider.
    #[serde(default)]
    pub windows_reset: Option<u32>,
    /// Optional human-readable detail.
    #[serde(default)]
    pub message: Option<String>,
    /// Optional reset credits after consuming one, when refresh succeeds.
    #[serde(default)]
    pub after: Option<AuthResetCreditsResponse>,
    /// Optional usage snapshot after consuming one, when refresh succeeds.
    #[serde(default)]
    pub usage_after: Option<AuthUsageResponse>,
    /// Optional debug metadata useful for provider integration diagnostics.
    #[serde(default)]
    pub debug: BTreeMap<String, String>,
}

/// Consume operation status.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthResetCreditConsumeStatus {
    /// Provider/auth mode does not support reset credits.
    #[default]
    Unsupported,
    /// A reset credit was consumed and one or more windows were reset.
    Reset,
    /// No current rate-limit window is eligible for reset.
    NothingToReset,
    /// No earned reset credits are available.
    NoCredit,
    /// The idempotency key already completed a reset successfully.
    AlreadyRedeemed,
    /// Provider returned an unknown result.
    Failed,
}

/// Request for explicitly priming provider auth usage windows.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthPrimeRequest {
    /// Provider context identifying the auth profile to prime.
    #[serde(default)]
    pub provider_context: ProviderRequestContext,
    /// Required usage windows grouped by provider meter id.
    #[serde(default)]
    pub required_windows: BTreeMap<String, Vec<String>>,
    /// Optional model id to use for providers that prime by sending a small model request.
    #[serde(default)]
    pub model_id: Option<String>,
    /// Request timeout in seconds.
    #[serde(default)]
    pub timeout_seconds: Option<u64>,
    /// Prime even when provider usage appears already active.
    #[serde(default)]
    pub force: bool,
}

/// Result of explicitly priming provider auth usage windows.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthPrimeResponse {
    /// Prime operation status.
    pub status: AuthPrimeStatus,
    /// Usage snapshot before priming, when available.
    #[serde(default)]
    pub before: Option<AuthUsageResponse>,
    /// Usage snapshot after priming, when available.
    #[serde(default)]
    pub after: Option<AuthUsageResponse>,
    /// Windows touched by the priming request.
    #[serde(default)]
    pub touched: Vec<AuthUsageWindowRef>,
    /// Optional human-readable detail.
    #[serde(default)]
    pub message: Option<String>,
}

/// Prime operation status.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthPrimeStatus {
    #[default]
    Unsupported,
    AlreadyPrimed,
    Primed,
    Failed,
}

/// Reference to one provider usage window.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthUsageWindowRef {
    /// Provider meter id.
    pub meter_id: String,
    /// Provider window id.
    pub window_id: String,
}

/// Provider-owned typed request extension.
///
/// Extension payload types belong to the provider crate that interprets them. The provider ID
/// scopes serialized data so unrelated providers never receive or interpret the payload.
pub trait ProviderRequestExtension: Serialize + DeserializeOwned {
    /// Provider/plugin ID that owns this extension payload.
    const PROVIDER_ID: &'static str;
}

/// Provider-neutral request context resolved by the host from model/provider profiles.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderRequestContext {
    /// Explicit session account; host revalidates and materializes it at dispatch.
    // Positional IPC requires the option discriminant even when no account is selected.
    #[serde(default)]
    pub account_reference: Option<String>,
    #[serde(default)]
    pub model_profile: Option<String>,
    #[serde(default)]
    pub auth_profile: Option<String>,
    #[serde(default)]
    pub auth_pool: Option<String>,
    /// Auth pool routing settings resolved from declarative configuration.
    #[serde(default)]
    pub auth_pool_routing: ProviderAuthPoolRouting,
    /// Reason the host selected the active auth-pool candidate.
    #[serde(default)]
    pub auth_pool_selection_reason: Option<String>,
    /// Host has frozen account eligibility/order for the running turn. No ambient preference reads.
    #[serde(default)]
    pub account_routing_frozen: bool,
    #[serde(default)]
    pub settings: BTreeMap<String, String>,
    /// Semantic auth material resolved from the selected auth profile.
    #[serde(default)]
    pub auth: Option<ProviderAuthContext>,
    /// Ordered semantic auth candidates resolved from the selected auth pool.
    #[serde(default)]
    pub auth_candidates: Vec<ProviderAuthCandidate>,
    /// Provider-native request fields merged into the outbound provider request.
    ///
    /// This is an advanced untyped escape hatch for provider fields that do not yet have a typed
    /// extension. Prefer [`Self::set_extension`] for stable application code.
    ///
    /// These values are non-secret provider-specific request options resolved from model profiles
    /// and aliases. Providers should validate/reserve core fields before merging.
    #[serde(default)]
    pub request: BTreeMap<String, ProviderRequestValue>,
    /// Transient client-supplied environment values for provider authentication/configuration.
    ///
    /// These values are carried in-memory from the initiating client connection to the provider
    /// plugin. They must not be persisted to session history or unredacted traces.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// Provider API surface the host resolved for the selected model.
    ///
    /// Providers that serve models through more than one transport (for example Bedrock Converse
    /// vs the Anthropic Messages surface) use this to route the turn without reimplementing model
    /// identity matching. `None` means the host did not resolve a surface; providers keep their
    /// historical default.
    #[serde(default)]
    pub api_surface: Option<ModelApiSurface>,
    /// Approved external credential connection selected for this request, never its credential.
    ///
    /// The serving daemon acquires the credential in place at dispatch. Contexts carrying a
    /// binding never fall back to profile, pool, or ambient authentication.
    #[serde(default)]
    pub external_auth_binding: Option<String>,
}

impl ProviderRequestContext {
    /// Encode and store one provider-owned typed request extension.
    ///
    /// # Errors
    ///
    /// Returns an error when the typed extension cannot be represented as JSON.
    pub fn set_extension<E>(&mut self, extension: &E) -> Result<(), serde_json::Error>
    where
        E: ProviderRequestExtension,
    {
        let value = serde_json::to_value(extension)?;
        self.request.insert(
            provider_extension_key(E::PROVIDER_ID),
            ProviderRequestValue::from(value),
        );
        Ok(())
    }

    /// Decode a provider-owned typed request extension when present.
    ///
    /// # Errors
    ///
    /// Returns an error when the stored payload does not match the extension type.
    pub fn extension<E>(&self) -> Result<Option<E>, serde_json::Error>
    where
        E: ProviderRequestExtension,
    {
        self.request
            .get(&provider_extension_key(E::PROVIDER_ID))
            .cloned()
            .map(serde_json::Value::from)
            .map(serde_json::from_value)
            .transpose()
    }

    /// Add one typed extension and return the updated context.
    ///
    /// # Errors
    ///
    /// Returns an error when the typed extension cannot be represented as JSON.
    pub fn with_extension<E>(mut self, extension: &E) -> Result<Self, serde_json::Error>
    where
        E: ProviderRequestExtension,
    {
        self.set_extension(extension)?;
        Ok(self)
    }
}

/// Return whether a provider request key contains a typed extension envelope.
#[must_use]
pub fn is_provider_extension_key(key: &str) -> bool {
    key.starts_with("bcode.extension/")
}

/// Return the provider owner encoded in a typed extension key.
#[must_use]
pub fn provider_extension_owner(key: &str) -> Option<&str> {
    key.strip_prefix("bcode.extension/")
}

fn provider_extension_key(provider_id: &str) -> String {
    format!("bcode.extension/{provider_id}")
}

/// Provider configuration validation response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ValidateConfigResponse {
    pub valid: bool,
    #[serde(default)]
    pub message: Option<String>,
    /// Structured auth/config failures. Empty when validation succeeded.
    #[serde(default)]
    pub failures: Vec<ProviderFailureContext>,
    #[serde(default)]
    pub metadata: BTreeMap<String, String>,
}

/// Provider-native web search request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NativeWebSearchRequest {
    pub query: String,
    #[serde(default)]
    pub max_results: Option<usize>,
    #[serde(default)]
    pub site: Option<String>,
    #[serde(default)]
    pub freshness: Option<String>,
    #[serde(default)]
    pub region: Option<String>,
    #[serde(default)]
    pub safe_search: Option<String>,
    #[serde(default)]
    pub provider_context: ProviderRequestContext,
    #[serde(default)]
    pub metadata: BTreeMap<String, String>,
}

/// Provider-native web search response.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NativeWebSearchResponse {
    pub provider: String,
    #[serde(default)]
    pub results: Vec<NativeWebSearchResult>,
    #[serde(default)]
    pub partial: bool,
    #[serde(default)]
    pub message: Option<String>,
}

/// Provider-native web search result.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NativeWebSearchResult {
    pub title: String,
    pub url: String,
    #[serde(default)]
    pub snippet: String,
    #[serde(default)]
    pub published: Option<String>,
    #[serde(default)]
    pub source: Option<String>,
}

/// Provider-neutral structured output request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StructuredOutputRequest {
    /// Provider-portable output object name containing only ASCII letters, digits, underscores,
    /// and hyphens.
    pub name: String,
    /// JSON schema the provider should satisfy.
    pub schema: serde_json::Value,
    /// Whether provider-native strict schema validation should be requested where supported.
    #[serde(default)]
    pub strict: bool,
}

/// Provider-neutral model tool-choice control.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum ToolChoice {
    /// Let the provider decide whether to call a tool.
    #[default]
    Auto,
    /// Prevent tool calls for this request.
    None,
    /// Require at least one tool call.
    Required,
    /// Require a specific registered tool.
    Tool {
        /// Exact model-callable tool name.
        name: String,
    },
}

/// Provider-neutral policy for model-generated tool calls in one request.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolCallRequestPolicy {
    /// Permit the provider to generate multiple independent tool calls in one response.
    #[serde(default)]
    pub parallel: Option<bool>,
    /// Control whether or which tool the provider should call when supported.
    #[serde(default)]
    pub choice: ToolChoice,
}

/// Capability inputs required before parallel tool calls may be advertised to a provider.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ParallelToolCallCapabilities {
    /// Provider transport support, or `None` when unknown.
    pub provider: Option<bool>,
    /// Selected model support, or `None` when unknown.
    pub model: Option<bool>,
    /// Host runtime can safely authorize, schedule, cancel, and order a parallel tool batch.
    pub runtime: bool,
}

impl ParallelToolCallCapabilities {
    /// Negotiate provider-visible policy from requested intent and all required capabilities.
    #[must_use]
    pub const fn negotiate(self, requested: bool, choice: ToolChoice) -> ToolCallRequestPolicy {
        let parallel = if !requested
            || !self.runtime
            || matches!(self.provider, Some(false))
            || matches!(self.model, Some(false))
        {
            Some(false)
        } else if matches!(self.provider, Some(true)) && matches!(self.model, Some(true)) {
            Some(true)
        } else {
            None
        };
        ToolCallRequestPolicy { parallel, choice }
    }
}

/// Capabilities resolved jointly from the active provider surface and selected model.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ResolvedModelFeatureCapabilities {
    /// Structured-output support for the requested mode, when requested.
    pub structured_output: Option<NegotiatedFeatureSupport>,
    /// Strict tool-schema support when tools are present.
    pub strict_tool_schema: Option<NegotiatedFeatureSupport>,
}

impl ResolvedModelFeatureCapabilities {
    /// Return whether the requested structured-output mode is guaranteed.
    #[must_use]
    pub const fn structured_output_is_guaranteed(&self) -> bool {
        matches!(
            self.structured_output,
            Some(NegotiatedFeatureSupport::Guaranteed { .. })
        )
    }

    /// Return the required structured-output execution shape when guaranteed.
    #[must_use]
    pub const fn structured_output_execution(&self) -> Option<CapabilityExecution> {
        match self.structured_output {
            Some(NegotiatedFeatureSupport::Guaranteed { execution, .. }) => Some(execution),
            _ => None,
        }
    }

    /// Return strict tool-schema policy only when both scopes guarantee it.
    #[must_use]
    pub const fn tool_schema_mode(&self) -> Option<ToolSchemaMode> {
        if matches!(
            self.strict_tool_schema,
            Some(NegotiatedFeatureSupport::Guaranteed { .. })
        ) {
            Some(ToolSchemaMode::Strict)
        } else {
            None
        }
    }
}

/// Request metadata identifying the application turn across its provider/tool rounds.
///
/// Providers may scope ephemeral routing to this identity. It changes on the next application
/// turn and is distinct from the per-request `ModelTurnRequest::turn_id`.
pub const APPLICATION_TURN_ID_METADATA_KEY: &str = "application_turn_id";

/// Versioned capability advertisement and explicit host acceptance of timing events.
/// Hosts must check provider capability metadata before setting this request metadata key.
pub const PROVIDER_ATTEMPT_TIMING_V1: &str = "bcode_provider_attempt_timing_v1";

/// Secret-free terminal snapshot for one adapter attempt. Times are monotonic offsets
/// from attempt entry, not remote queue measurements. `None` means not observed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderAttemptTiming {
    /// One-based attempt ordinal within the provider invocation. An interrupted retry
    /// wait also receives an ordinal, with absent authentication/HTTP milestones.
    pub attempt: u64,
    /// Measured local retry waiting preceding this attempt (zero when none).
    pub retry_wait_before_ms: u64,
    /// Authentication/settings resolution finished.
    pub auth_ready_ms: Option<u64>,
    /// HTTP send future started; not proof of socket transmission.
    pub http_send_ms: Option<u64>,
    /// HTTP response headers received.
    pub response_headers_ms: Option<u64>,
    /// First normalized semantic activity, excluding usage and metadata.
    pub first_semantic_ms: Option<u64>,
    /// First normalized text/tool output, excluding reasoning activity.
    pub first_output_ms: Option<u64>,
    /// Last normalized text/tool lifecycle event, including empty deltas.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_output_ms: Option<u64>,
    /// First nonempty text or tool-argument delta (not a tokenizer measurement).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_output_bytes_ms: Option<u64>,
    /// Last nonempty text or tool-argument delta.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_output_bytes_ms: Option<u64>,
    /// Normalized text/tool lifecycle events observed; excludes reasoning and metadata.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_event_count: Option<u64>,
    /// UTF-8 bytes in text/tool-argument deltas; excludes tool names and final-call copies.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_delta_bytes: Option<u64>,
    /// HTTP body chunk arrivals observed by the adapter, including nonsemantic chunks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stream_chunk_count: Option<u64>,
    /// HTTP body bytes delivered to the adapter; not socket/upload bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stream_body_bytes: Option<u64>,
    /// Maximum interval between consecutive HTTP chunk arrivals. Absent before two chunks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_inter_chunk_gap_ms: Option<u64>,
    /// Successful provider-terminal stream observation, before attempt finalization.
    /// Absent for interrupted/failed streams; not the host's canonical terminal state.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stream_terminal_ms: Option<u64>,
    /// Terminal elapsed time, including interrupted attempts.
    pub terminal_ms: u64,
    /// Terminal classification without provider error text.
    pub outcome: ProviderAttemptOutcome,
}

/// Terminal classification for provider attempt timing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderAttemptOutcome {
    /// The adapter completed the stream.
    Completed,
    /// Cancellation interrupted the attempt.
    Cancelled,
    /// The attempt failed.
    Failed,
}

/// Start a provider model turn.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelTurnRequest {
    /// Optional content-free host lineage. Absence means representation evidence is unavailable.
    /// Validate against `messages` before use; never serialize this metadata into provider input.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_lineage: Option<lineage::RequestContextLineage>,
    pub session_id: SessionId,
    pub turn_id: String,
    /// Selected model ID. Empty means the provider should use its configured default.
    pub model_id: String,
    #[serde(default)]
    pub provider_context: ProviderRequestContext,
    #[serde(default)]
    pub system_prompt: Option<String>,
    pub messages: Vec<ModelMessage>,
    #[serde(default)]
    pub tools: Vec<ToolDefinition>,
    /// Host-resolved policy for provider-generated tool calls.
    #[serde(default)]
    pub tool_call_policy: ToolCallRequestPolicy,
    /// Provider-native schema enforcement requested uniformly for exposed tools.
    #[serde(default)]
    pub tool_schema_mode: Option<ToolSchemaMode>,
    #[serde(default)]
    pub parameters: ModelParameters,
    #[serde(default)]
    pub structured_output: Option<StructuredOutputRequest>,
    #[serde(default)]
    pub context_management: ContextManagementRequest,
    #[serde(default)]
    pub prompt_cache: PromptCacheHints,
    #[serde(default)]
    pub conversation_reuse: ConversationReuseHints,
    #[serde(default)]
    pub metadata: BTreeMap<String, String>,
}

/// Provider-neutral conversation reuse hints for provider-native continuation.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConversationReuseHints {
    /// Provider-native conversation reuse mode selected by the host.
    #[serde(default)]
    pub mode: ConversationReuseMode,
    /// Stable key for the reusable provider conversation state.
    #[serde(default)]
    pub key: Option<String>,
    /// Provider response/turn ID to continue from, when available.
    #[serde(default)]
    pub previous_provider_response_id: Option<String>,
    /// First message index not covered by `previous_provider_response_id`.
    #[serde(default)]
    pub new_messages_start_index: Option<usize>,
    /// Provider-private state from prior turns, such as encrypted reasoning continuation payloads.
    #[serde(default)]
    pub provider_state: Option<serde_json::Value>,
}

/// Provider-native conversation reuse policy level.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConversationReuseMode {
    #[default]
    Off,
    Auto,
}

impl ConversationReuseMode {
    /// Return whether provider-native continuation may be used.
    #[must_use]
    pub const fn is_enabled(self) -> bool {
        matches!(self, Self::Auto)
    }
}

/// Provider-neutral prompt cache hints for a model turn.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromptCacheHints {
    /// Prompt cache mode selected by the host.
    #[serde(default)]
    pub mode: PromptCacheMode,
    /// Stable provider cache partition key for this conversation.
    #[serde(default)]
    pub key: Option<String>,
    /// Requested minimum cache lifetime in seconds.
    #[serde(default)]
    pub ttl_seconds: Option<u64>,
    /// Model-supported explicit cache lifetimes resolved by the host.
    #[serde(default)]
    pub supported_ttl_seconds: BTreeSet<u64>,
    /// Whether the stable system prompt prefix should end with a provider cache point.
    #[serde(default)]
    pub cache_system_prompt: bool,
    /// Whether provider tool definitions should end with a provider cache point.
    #[serde(default)]
    pub cache_tools: bool,
}

/// Prompt caching policy level.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PromptCacheMode {
    Off,
    #[default]
    Auto,
    Aggressive,
}

impl PromptCacheMode {
    /// Return whether provider cache hints should be emitted.
    #[must_use]
    pub const fn is_enabled(self) -> bool {
        !matches!(self, Self::Off)
    }

    /// Return whether conversation-prefix cache points should be emitted.
    #[must_use]
    pub const fn cache_conversation_prefix(self) -> bool {
        matches!(self, Self::Aggressive)
    }
}

/// Provider response after starting a turn.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StartTurnResponse {
    pub provider_turn_id: String,
}

/// Verify that a provider can answer a tiny request with one model.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerifyModelRequest {
    /// Selected model ID to verify.
    pub model_id: String,
    /// Prompt sent to the model.
    pub prompt: String,
    /// Request timeout in seconds.
    #[serde(default)]
    pub timeout_seconds: Option<u64>,
    #[serde(default)]
    pub provider_context: ProviderRequestContext,
    #[serde(default)]
    pub metadata: BTreeMap<String, String>,
}

/// Model verification response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerifyModelResponse {
    pub status: VerifyModelStatus,
    #[serde(default)]
    pub latency_ms: Option<u128>,
    #[serde(default)]
    pub error_code: Option<String>,
    #[serde(default)]
    pub message: Option<String>,
}

/// Verification status for one model.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VerifyModelStatus {
    Working,
    Unauthorized,
    NotFound,
    RateLimited,
    Timeout,
    ProviderError,
    NetworkError,
}

/// Poll queued provider turn events.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PollTurnEventsRequest {
    pub provider_turn_id: String,
}

/// Provider turn event batch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PollTurnEventsResponse {
    pub events: Vec<ProviderTurnEvent>,
}

/// Terminal result of one push-streamed provider turn.
///
/// Returned by [`OP_RUN_TURN`] when the turn-long streaming call completes. Every
/// [`ProviderTurnEvent`] for the turn is delivered as an incremental service event before this
/// response, so this carries only the terminal outcome.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunTurnResponse {
    /// Provider-reported stop reason, when the turn reached one.
    #[serde(default)]
    pub stop_reason: Option<StopReason>,
}

/// Cancel an active provider turn.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CancelTurnRequest {
    pub provider_turn_id: String,
}

/// Finish or clean up a provider turn.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FinishTurnRequest {
    pub provider_turn_id: String,
}

/// Empty acknowledgement response.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AckResponse {}

/// Model message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelMessage {
    pub role: MessageRole,
    pub content: Vec<ContentBlock>,
}

/// Message role.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageRole {
    System,
    User,
    Assistant,
    Tool,
}

/// Provider-neutral content block.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ContentBlock {
    Text {
        text: String,
    },
    Image {
        image: ImageContent,
    },
    ToolCall {
        call: ToolCall,
    },
    ToolResult {
        result: ToolResult,
    },
    /// Provider-neutral cache point hint. Providers that do not support explicit prompt caching should ignore it.
    CachePoint {
        hint: PromptCachePoint,
    },
    ProviderExtension {
        value: serde_json::Value,
    },
}

/// Provider-neutral image content.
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

/// Provider-neutral prompt cache point.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromptCachePoint {
    /// Optional provider-neutral label for diagnostics.
    #[serde(default)]
    pub label: Option<String>,
    /// Optional provider-neutral TTL in seconds.
    #[serde(default)]
    pub ttl_seconds: Option<u64>,
}

/// Model parameters.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ModelParameters {
    #[serde(default)]
    pub temperature: Option<f32>,
    #[serde(default)]
    pub max_output_tokens: Option<u32>,
    #[serde(default)]
    pub top_p: Option<f32>,
    #[serde(default)]
    pub stop_sequences: Vec<String>,
    #[serde(default)]
    pub reasoning_budget_tokens: Option<u32>,
    /// Normalized reasoning-control shape resolved for the selected model.
    ///
    /// Providers use this to choose the native thinking request shape instead of inferring it
    /// from model identity.
    #[serde(default)]
    pub reasoning_control: Option<ReasoningControl>,
    #[serde(default)]
    pub reasoning_effort: Option<ReasoningEffort>,
    #[serde(default)]
    pub reasoning_effort_value: Option<String>,
    #[serde(default)]
    pub reasoning_summary: Option<String>,
}

/// Tool definition supplied to a provider.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolDefinition {
    pub name: String,
    pub description: String,
    pub input_schema: serde_json::Value,
}

/// Tool call emitted by a provider.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: serde_json::Value,
}

/// Tool result supplied back to a provider.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolResult {
    pub call_id: String,
    pub output: String,
    #[serde(default)]
    pub is_error: bool,
    #[serde(default)]
    pub content: Vec<ToolResultContent>,
}

/// Structured model-visible tool result content.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ToolResultContent {
    Text { text: String },
    Image { image: ImageContent },
    ImageRef { image: ImageRefContent },
}

/// Provider-neutral image reference content.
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

pub use bcode_session_models::TurnOutputPosition;

/// Positioned semantic output emitted by a v2 model-provider service.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ProviderOutputEvent {
    /// Visible assistant text belonging to one positioned response segment.
    TextDelta { text: String },
    /// Provider-neutral structured reasoning activity operation.
    ReasoningActivity {
        event: bcode_session_models::ReasoningActivityEvent,
    },
    /// Provider began one positioned tool call.
    ToolCallStarted { call_id: String, name: String },
    /// Provider appended arguments to one positioned tool call.
    ToolCallDelta { call_id: String, delta: String },
    /// Provider completed one positioned tool call.
    ToolCallFinished { call: ToolCall },
}

/// Normalized provider stream event.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ProviderTurnEvent {
    /// Secret-safe provider classification for an actual model/auth attempt.
    ModelAvailability {
        /// Normalized attempted scope and result; no raw provider error payload.
        observation: ModelAvailabilityObservation,
    },
    /// Opt-in version-1 adapter timing. Emit only after explicit host acceptance.
    AttemptTiming {
        /// Bounded secret-free terminal attempt snapshot.
        timing: ProviderAttemptTiming,
    },
    TurnStarted,
    /// Positioned semantic output from a v2 provider.
    Output {
        position: TurnOutputPosition,
        event: ProviderOutputEvent,
    },
    /// Legacy v1 assistant text delta without cross-type position.
    TextDelta {
        text: String,
    },
    ReasoningDelta {
        /// Legacy untyped reasoning text. This compatibility variant loses representation kind,
        /// part identity, ordering, and lifecycle; new producers use [`Self::ReasoningActivity`].
        text: String,
    },
    /// Provider-neutral reasoning activity operation.
    ReasoningActivity {
        event: bcode_session_models::ReasoningActivityEvent,
    },
    ToolCallStarted {
        call_id: String,
        name: String,
    },
    ToolCallDelta {
        call_id: String,
        delta: String,
    },
    ToolCallFinished {
        call: ToolCall,
    },
    Usage {
        usage: TokenUsage,
    },
    /// Provider-confirmed complete input context for this exact request.
    ExactRequestInputTokens {
        tokens: ExactRequestInputTokens,
    },
    /// Provider reported actual request projection/sending metadata.
    RequestProjection {
        projection: ProviderRequestProjection,
    },
    /// Provider compacted the active conversation while serving this turn.
    ContextCompacted {
        /// Lossless provider-native replacement output items.
        messages: Vec<ModelMessage>,
        /// Provider-owned format required to replay the opaque messages.
        context_format: ProviderContextFormat,
    },
    /// Provider-specific metadata that the host may use for invisible optimization state.
    ProviderMetadata {
        key: String,
        value: String,
    },
    Warning {
        message: String,
    },
    RetryScheduled {
        message: String,
        retry_at_unix: u64,
    },
    Error {
        error: ProviderError,
    },
    TurnFinished {
        stop_reason: StopReason,
    },
    Cancelled,
    /// Private billing data, consumed by the session host rather than frontend/model events.
    OriginalUsage {
        original: Box<bcode_session_models::OriginalUsage>,
    },
}

impl ProviderTurnEvent {
    /// Create one positioned v2 provider output event.
    #[must_use]
    pub const fn output(position: TurnOutputPosition, event: ProviderOutputEvent) -> Self {
        Self::Output { position, event }
    }

    /// Return positioned output when this is a v2 output envelope.
    #[must_use]
    pub const fn positioned_output(&self) -> Option<(TurnOutputPosition, &ProviderOutputEvent)> {
        match self {
            Self::Output { position, event } => Some((*position, event)),
            _ => None,
        }
    }
}

impl fmt::Debug for ProviderTurnEvent {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::OriginalUsage { original } => fmt::Debug::fmt(original, formatter),
            Self::ProviderMetadata { key, value } => formatter
                .debug_struct("ProviderMetadata")
                .field("key", key)
                .field("value", &provider_metadata_debug_value(key, value))
                .finish(),
            event => match serde_json::to_value(event) {
                Ok(value) => fmt::Debug::fmt(&value, formatter),
                Err(_) => formatter.write_str("ProviderTurnEvent(<unavailable>)"),
            },
        }
    }
}

fn provider_metadata_debug_value<'a>(key: &str, value: &'a str) -> &'a str {
    if key.starts_with("diagnostic.") {
        value
    } else {
        "[REDACTED]"
    }
}

/// Provider-reported request projection metadata.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderRequestProjection {
    /// Optional observation of actual source representation during conversion, not delivery.
    /// Validate against the exact request lineage; absence or missing entries remain unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_representation: Option<lineage::RequestContextRepresentation>,
    #[serde(default)]
    pub provider: Option<String>,
    #[serde(default)]
    pub api_shape: Option<String>,
    #[serde(default)]
    pub input_item_count: Option<usize>,
    #[serde(default)]
    pub message_count: Option<usize>,
    #[serde(default)]
    pub original_message_count: Option<usize>,
    #[serde(default)]
    pub sent_message_count: Option<usize>,
    #[serde(default)]
    pub omitted_message_count: Option<usize>,
    #[serde(default)]
    pub cache_point_count: Option<usize>,
    #[serde(default)]
    pub emitted_cache_point_count: Option<usize>,
    #[serde(default)]
    pub dropped_cache_point_count: Option<usize>,
    /// Serialized, uncompressed JSON request-body bytes at preparation time.
    ///
    /// This is not a measurement of socket traffic, upload bytes, or provider fetches.
    /// Absent means the adapter did not measure it; zero is a measured empty body.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub serialized_body_bytes: Option<u64>,
    /// Prepared HTTP body bytes after content encoding, excluding headers and socket overhead.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub encoded_body_bytes: Option<u64>,
    #[serde(default)]
    pub used_previous_response_id: bool,
    #[serde(default)]
    pub detail: Option<String>,
}

/// Provider-confirmed complete input-context token count for one request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExactRequestInputTokens(u64);

impl ExactRequestInputTokens {
    /// Create a provider-confirmed request input token count.
    #[must_use]
    pub const fn new(tokens: u64) -> Self {
        Self(tokens)
    }

    /// Return the provider-confirmed token count.
    #[must_use]
    pub const fn get(self) -> u64 {
        self.0
    }
}

/// Provider-neutral token usage metadata.
///
/// A [`ProviderTurnEvent::Usage`] carries one final cumulative usage snapshot for a single
/// provider request. Provider integrations that receive intermediate or repeated usage reports
/// must merge them before emission; hosts must not infer delta-versus-cumulative behavior from a
/// provider identity.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenUsage {
    /// Tokens supplied to the model for this turn or provider round.
    #[serde(default)]
    pub input_tokens: Option<u32>,
    /// Tokens generated by the model for this turn or provider round.
    #[serde(default)]
    pub output_tokens: Option<u32>,
    /// Provider-reported total tokens, when available.
    #[serde(default)]
    pub total_tokens: Option<u32>,
    /// Input tokens served from a provider cache, when available.
    #[serde(default)]
    pub cached_input_tokens: Option<u32>,
    /// Input tokens written to a provider prompt cache, when available.
    #[serde(default)]
    pub cache_write_input_tokens: Option<u32>,
    /// Detailed independently priced token buckets, when reported.
    #[serde(default)]
    pub details: Box<[ModelTokenUsageDetail]>,
    /// Pricing context confirmed by the provider for this round.
    #[serde(default)]
    pub pricing_context: Box<ModelPricingContext>,
    /// Reasoning tokens reported separately by a provider, when available.
    #[serde(default)]
    pub reasoning_tokens: Option<u32>,
}

impl TokenUsage {
    /// Return the most reliable total token count for spend/session metering.
    ///
    /// Uses the provider-reported total when present; otherwise sums input and
    /// output tokens. Cached and reasoning token fields are metadata and are not
    /// added separately because providers commonly include them in input/output
    /// totals.
    #[must_use]
    pub fn metered_total_tokens(&self) -> Option<u32> {
        self.total_tokens.or_else(|| {
            let input = self.input_tokens.unwrap_or_default();
            let output = self.output_tokens.unwrap_or_default();
            (self.input_tokens.is_some() || self.output_tokens.is_some())
                .then_some(input.saturating_add(output))
        })
    }

    /// Return ordinary input tokens after removing cache-read and cache-write subsets.
    ///
    /// Normalized providers report `input_tokens` as the complete model-visible request input;
    /// cache read/write fields describe mutually exclusive subsets of that total.
    #[must_use]
    pub fn uncached_input_tokens(&self) -> Option<u32> {
        self.input_tokens.map(|input| {
            input
                .saturating_sub(self.cached_input_tokens.unwrap_or_default())
                .saturating_sub(self.cache_write_input_tokens.unwrap_or_default())
        })
    }

    /// Whether normalized cache subsets fit inside the complete provider input count.
    #[must_use]
    pub fn has_valid_input_breakdown(&self) -> bool {
        self.input_tokens.map_or_else(
            || self.cached_input_tokens.is_none() && self.cache_write_input_tokens.is_none(),
            |input| {
                u64::from(self.cached_input_tokens.unwrap_or_default())
                    + u64::from(self.cache_write_input_tokens.unwrap_or_default())
                    <= u64::from(input)
            },
        )
    }
}

/// Provider turn stop reason.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopReason {
    EndTurn,
    ToolCall,
    MaxTokens,
    StopSequence,
    /// The provider declined the request as a normal, billed-or-unbilled model outcome.
    Refusal,
    Cancelled,
    Error,
}

/// Granular feature requested by one model turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(tag = "family", content = "feature", rename_all = "snake_case")]
pub enum RequestedModelFeature {
    Parameter(ModelParameterKey),
    StructuredOutput(StructuredOutputMode),
    ToolChoice(ToolChoiceMode),
    ToolSchema(ToolSchemaMode),
    PromptCache(PromptCacheFeature),
    MediaInput(MediaInputFeature),
}

impl RequestedModelFeature {
    /// Return the support claim for this feature.
    #[must_use]
    pub fn support_in(self, support: &ModelFeatureSupport) -> &CapabilitySupport {
        match self {
            Self::Parameter(parameter) => support.parameter(parameter),
            Self::StructuredOutput(mode) => support.structured_output(mode),
            Self::ToolChoice(mode) => support.tool_choice(mode),
            Self::ToolSchema(mode) => support.tool_schema(mode),
            Self::PromptCache(feature) => support.prompt_cache(feature),
            Self::MediaInput(feature) => support.media_input(feature),
        }
    }
}

impl ModelTurnRequest {
    /// Return every granular feature explicitly exercised by this request.
    #[must_use]
    pub fn requested_features(&self) -> BTreeSet<RequestedModelFeature> {
        let mut features = BTreeSet::new();
        collect_parameter_features(&self.parameters, &mut features);
        collect_output_and_tool_features(self, &mut features);
        collect_cache_features(&self.prompt_cache, &mut features);
        collect_content_features(&self.messages, &mut features);
        features
    }

    /// Negotiate every feature exercised by this request across provider and model scopes.
    #[must_use]
    pub fn negotiate_requested_features(
        &self,
        provider: &ModelFeatureSupport,
        model: &ModelFeatureSupport,
    ) -> BTreeMap<RequestedModelFeature, NegotiatedFeatureSupport> {
        self.requested_features()
            .into_iter()
            .map(|feature| (feature, provider.negotiate(model, feature)))
            .collect()
    }

    /// Return requested features that have an explicit unsupported claim.
    #[must_use]
    pub fn explicitly_unsupported_features(
        &self,
        support: &ModelFeatureSupport,
    ) -> BTreeSet<RequestedModelFeature> {
        self.requested_features()
            .into_iter()
            .filter(|feature| {
                matches!(
                    feature.support_in(support),
                    CapabilitySupport::Unsupported { .. }
                )
            })
            .collect()
    }

    /// Return requested features that are affirmatively guaranteed by both provider and model.
    #[must_use]
    pub fn guaranteed_features(
        &self,
        provider: &ModelFeatureSupport,
        model: &ModelFeatureSupport,
    ) -> BTreeSet<RequestedModelFeature> {
        self.requested_features()
            .into_iter()
            .filter(|feature| {
                feature.support_in(provider).is_guaranteed()
                    && feature.support_in(model).is_guaranteed()
            })
            .collect()
    }
}

fn collect_parameter_features(
    parameters: &ModelParameters,
    features: &mut BTreeSet<RequestedModelFeature>,
) {
    for (requested, key) in [
        (
            parameters.temperature.is_some(),
            ModelParameterKey::Temperature,
        ),
        (
            parameters.max_output_tokens.is_some(),
            ModelParameterKey::MaxOutputTokens,
        ),
        (parameters.top_p.is_some(), ModelParameterKey::TopP),
        (
            !parameters.stop_sequences.is_empty(),
            ModelParameterKey::StopSequences,
        ),
        (
            parameters.reasoning_budget_tokens.is_some(),
            ModelParameterKey::ReasoningBudgetTokens,
        ),
        (
            parameters.reasoning_effort.is_some(),
            ModelParameterKey::ReasoningEffort,
        ),
        (
            parameters.reasoning_effort_value.is_some(),
            ModelParameterKey::ReasoningEffortValue,
        ),
        (
            parameters.reasoning_summary.is_some(),
            ModelParameterKey::ReasoningSummary,
        ),
    ] {
        if requested {
            features.insert(RequestedModelFeature::Parameter(key));
        }
    }
}

fn collect_output_and_tool_features(
    request: &ModelTurnRequest,
    features: &mut BTreeSet<RequestedModelFeature>,
) {
    if let Some(structured) = &request.structured_output {
        features.insert(RequestedModelFeature::StructuredOutput(
            if structured.strict {
                StructuredOutputMode::StrictJsonSchema
            } else {
                StructuredOutputMode::JsonSchema
            },
        ));
    }
    if let Some(mode) = request.tool_schema_mode {
        features.insert(RequestedModelFeature::ToolSchema(mode));
    }
    if request.tools.is_empty()
        && matches!(request.tool_call_policy.choice, ToolChoice::Auto)
        && request.tool_call_policy.parallel != Some(true)
    {
        return;
    }
    let mode = match request.tool_call_policy.choice {
        ToolChoice::Auto => ToolChoiceMode::Auto,
        ToolChoice::None => ToolChoiceMode::None,
        ToolChoice::Required => ToolChoiceMode::Required,
        ToolChoice::Tool { .. } => ToolChoiceMode::Named,
    };
    features.insert(RequestedModelFeature::ToolChoice(mode));
    if request.tool_call_policy.parallel == Some(true) {
        features.insert(RequestedModelFeature::ToolChoice(ToolChoiceMode::Parallel));
    }
}

fn collect_cache_features(
    cache: &PromptCacheHints,
    features: &mut BTreeSet<RequestedModelFeature>,
) {
    if cache.mode.cache_conversation_prefix() {
        features.insert(RequestedModelFeature::PromptCache(
            PromptCacheFeature::ConversationPrefix,
        ));
    }
    if cache.cache_system_prompt {
        features.insert(RequestedModelFeature::PromptCache(
            PromptCacheFeature::ExplicitSystem,
        ));
    }
    if cache.cache_tools {
        features.insert(RequestedModelFeature::PromptCache(
            PromptCacheFeature::ExplicitTools,
        ));
    }
}

fn collect_content_features(
    messages: &[ModelMessage],
    features: &mut BTreeSet<RequestedModelFeature>,
) {
    for message in messages {
        for block in &message.content {
            match block {
                ContentBlock::Image { .. } => {
                    let feature = match message.role {
                        MessageRole::User => MediaInputFeature::UserImage,
                        MessageRole::System => MediaInputFeature::SystemImage,
                        MessageRole::Assistant => MediaInputFeature::AssistantImage,
                        MessageRole::Tool => MediaInputFeature::ToolMessageImage,
                    };
                    features.insert(RequestedModelFeature::MediaInput(feature));
                }
                ContentBlock::CachePoint { hint } => {
                    features.insert(RequestedModelFeature::PromptCache(
                        PromptCacheFeature::ExplicitMessage,
                    ));
                    if hint.ttl_seconds.is_some() {
                        features
                            .insert(RequestedModelFeature::PromptCache(PromptCacheFeature::Ttl));
                    }
                }
                ContentBlock::ToolResult { result } => {
                    for content in &result.content {
                        let feature = match content {
                            ToolResultContent::Image { .. } => MediaInputFeature::ToolResultImage,
                            ToolResultContent::ImageRef { .. } => MediaInputFeature::ImageReference,
                            ToolResultContent::Text { .. } => continue,
                        };
                        features.insert(RequestedModelFeature::MediaInput(feature));
                    }
                }
                ContentBlock::Text { .. }
                | ContentBlock::ToolCall { .. }
                | ContentBlock::ProviderExtension { .. } => {}
            }
        }
    }
}

/// Provider capability or operation affected by an auth/config failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderFailureCapability {
    Authentication,
    Configuration,
    ModelDiscovery,
    ModelInvocation,
    ModelVerification,
    TokenRefresh,
    CredentialStorage,
}

/// Non-secret source kind for an auth/config failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderFailureSourceKind {
    Environment,
    AuthProfile,
    ModelProfile,
    ConfigKey,
    Credential,
    CredentialStore,
    ProviderResponse,
    Runtime,
}

/// Structured, actionable, secret-safe provider auth/config failure context.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderFailureContext {
    /// Provider/plugin ID responsible for remediation.
    pub provider_id: String,
    /// Kind of source that is missing or invalid.
    pub source_kind: ProviderFailureSourceKind,
    /// Non-secret source identifier such as an environment variable, profile, or config key.
    pub source: String,
    /// Capability or operation blocked by the failure.
    pub capability: ProviderFailureCapability,
    /// Concrete remediation without secret values.
    pub remediation: String,
}

impl ProviderFailureContext {
    /// Validate required context fields.
    #[must_use]
    pub fn is_actionable(&self) -> bool {
        !self.provider_id.trim().is_empty()
            && !self.source.trim().is_empty()
            && !self.remediation.trim().is_empty()
    }
}

/// Structured provider error.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderError {
    pub code: String,
    pub category: ProviderErrorCategory,
    pub message: String,
    #[serde(default)]
    pub retryable: bool,
    #[serde(default)]
    pub provider_message: Option<Box<str>>,
    /// Structured provider/auth/config failure context when applicable.
    #[serde(default)]
    pub failure: Option<Box<ProviderFailureContext>>,
    /// Provider-assigned request/correlation ID when available.
    #[serde(default)]
    pub request_id: Option<Box<str>>,
    /// Allowlisted non-secret diagnostic fields such as HTTP status or upstream error type.
    #[serde(default)]
    pub diagnostic_context: Box<BTreeMap<String, String>>,
    /// Ordered original error sources, from the provider API toward inner transports.
    #[serde(default)]
    pub sources: Box<Vec<ProviderErrorSource>>,
    #[serde(default)]
    pub retry: Option<Box<ProviderRetryHint>>,
}

impl ProviderError {
    /// Attach actionable auth/config context.
    #[must_use]
    pub fn with_failure(mut self, failure: ProviderFailureContext) -> Self {
        self.failure = Some(Box::new(failure));
        self
    }
}

/// Safe preserved source information for a normalized provider error.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderErrorSource {
    /// Source subsystem, protocol, or upstream provider API.
    pub source: String,
    /// Source-native error code when available.
    #[serde(default)]
    pub code: Option<String>,
    /// Source-native message only when the adapter has determined it is safe to expose.
    #[serde(default)]
    pub message: Option<String>,
}

/// Provider-reported retry timing metadata.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderRetryHint {
    #[serde(default)]
    pub retry_after_ms: Option<u64>,
    #[serde(default)]
    pub retry_at_unix: Option<u64>,
    #[serde(default)]
    pub source: Option<String>,
}

/// Provider error category.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ConfigDocEnum)]
#[serde(rename_all = "snake_case")]
pub enum ProviderErrorCategory {
    Config,
    Auth,
    RateLimit,
    Network,
    Timeout,
    ModelNotFound,
    ContextLength,
    InvalidRequest,
    UnsupportedFeature,
    ProviderInternal,
    Overloaded,
    Cancelled,
}

#[cfg(test)]
mod tests {
    use super::{
        ModelApiSurface, ModelCatalogPolicy, ModelCatalogSupportHint, ModelFeatureSupport,
        ModelInfo, ModelInvocationClass, ModelList, ModelListAuthority, ModelParameterKey,
        ModelPricingBucket, ModelPricingContext, ModelPricingInfo, ModelPricingRule,
        ModelPricingSource, ModelPricingUnit, ModelTokenModality, ModelTokenPrice,
        ModelTokenUsageDetail, ModelTurnRequest, ModelVisibility, ModelVisibilitySource,
        NegotiatedFeatureSupport, ParallelToolCallCapabilities, ProviderError,
        ProviderErrorCategory, ProviderErrorSource, ProviderOperationRequirement,
        ProviderRequestContext, ProviderRequestExtension, ProviderTurnEvent, RequestedModelFeature,
        StructuredOutputMode, TokenUsage, ToolCallRequestPolicy, ToolChoice, ToolChoiceMode,
        ToolSchemaMode, model_billing_scope_from_effective_id, normalize_model_service_tier,
    };

    #[test]
    fn api_surface_round_trips_every_known_wire_value() {
        for (surface, wire) in [
            (ModelApiSurface::Converse, "converse"),
            (ModelApiSurface::InvokeModel, "invoke_model"),
            (ModelApiSurface::Messages, "messages"),
            (ModelApiSurface::Responses, "responses"),
        ] {
            let encoded = serde_json::to_value(surface).expect("serialize api surface");
            assert_eq!(encoded, serde_json::Value::String(wire.to_string()));
            let decoded: ModelApiSurface =
                serde_json::from_value(encoded).expect("deserialize api surface");
            assert_eq!(decoded, surface);
        }
    }

    #[test]
    fn unknown_api_surface_is_rejected_rather_than_coerced() {
        // `ModelApiSurface` crosses the plugin boundary. An unsupported future surface must be
        // surfaced as an error instead of being silently interpreted as a known older variant.
        let error = serde_json::from_value::<ModelApiSurface>(serde_json::Value::String(
            "some_future_surface".to_string(),
        ))
        .expect_err("unknown api surface must be rejected");
        assert!(
            error.to_string().contains("unknown variant"),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn provider_error_diagnostics_round_trip_and_default_for_older_payloads() {
        let error = ProviderError {
            code: "rate_limit".to_string(),
            category: ProviderErrorCategory::RateLimit,
            message: "limited".to_string(),
            retryable: true,
            provider_message: Some("upstream limited".into()),
            failure: Some(Box::new(super::ProviderFailureContext {
                provider_id: "provider".to_string(),
                source_kind: super::ProviderFailureSourceKind::Environment,
                source: "PROVIDER_API_KEY".to_string(),
                capability: super::ProviderFailureCapability::Authentication,
                remediation: "set PROVIDER_API_KEY".to_string(),
            })),
            request_id: Some("req_123".into()),
            diagnostic_context: Box::new(
                std::iter::once(("http_status".to_string(), "429".to_string())).collect(),
            ),
            sources: Box::new(vec![ProviderErrorSource {
                source: "provider_api".to_string(),
                code: Some("limit".to_string()),
                message: Some("upstream limited".to_string()),
            }]),
            retry: None,
        };
        let value = serde_json::to_value(&error).expect("error should encode");
        assert_eq!(
            serde_json::from_value::<ProviderError>(value).expect("error should decode"),
            error
        );

        let old = serde_json::json!({
            "code": "old",
            "category": "network",
            "message": "old payload"
        });
        let decoded: ProviderError = serde_json::from_value(old).expect("old error should decode");
        assert!(decoded.failure.is_none());
        assert!(decoded.request_id.is_none());
        assert!(decoded.diagnostic_context.is_empty());
        assert!(decoded.sources.is_empty());
    }

    #[derive(Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
    struct TestProviderExtension {
        priority: bool,
    }

    impl ProviderRequestExtension for TestProviderExtension {
        const PROVIDER_ID: &'static str = "test.provider";
    }

    #[test]
    fn typed_provider_extensions_are_scoped_and_round_trip() {
        let mut context = ProviderRequestContext::default();
        context
            .set_extension(&TestProviderExtension { priority: true })
            .expect("extension should encode");

        let encoded = serde_json::to_string(&context).expect("context should encode");
        let decoded: ProviderRequestContext =
            serde_json::from_str(&encoded).expect("context should decode");

        assert_eq!(
            decoded
                .extension::<TestProviderExtension>()
                .expect("extension should decode"),
            Some(TestProviderExtension { priority: true })
        );
        assert_eq!(
            decoded
                .request
                .keys()
                .filter(|key| super::is_provider_extension_key(key))
                .count(),
            1
        );
    }

    #[test]
    fn provider_operation_contracts_are_unique_and_documented() {
        let actual = super::MODEL_PROVIDER_OPERATIONS
            .iter()
            .map(|contract| contract.operation)
            .collect::<std::collections::BTreeSet<_>>();

        assert_eq!(actual.len(), super::MODEL_PROVIDER_OPERATIONS.len());
        assert!(super::MODEL_PROVIDER_OPERATIONS.iter().all(|contract| {
            !contract.request_type.is_empty()
                && !contract.response_type.is_empty()
                && !contract.behavior.is_empty()
        }));
    }

    #[test]
    fn provider_baseline_lifecycle_operations_are_required() {
        for operation in [
            super::OP_CAPABILITIES,
            super::OP_MODELS,
            super::OP_VALIDATE_CONFIG,
            super::OP_START_TURN,
            super::OP_POLL_TURN_EVENTS,
            super::OP_CANCEL_TURN,
            super::OP_FINISH_TURN,
        ] {
            let contract = super::provider_operation_contract(operation)
                .expect("published operation should have a contract");
            assert_eq!(contract.requirement, ProviderOperationRequirement::Required);
        }
    }

    #[test]
    fn capability_negotiation_requires_provider_and_model_evidence() {
        let feature = RequestedModelFeature::Parameter(ModelParameterKey::Temperature);
        let mut provider = ModelFeatureSupport::default();
        provider.parameters.insert(
            ModelParameterKey::Temperature,
            super::CapabilitySupport::supported(super::CapabilitySource::BundledCatalog),
        );
        let mut model = ModelFeatureSupport::default();

        assert_eq!(
            provider.negotiate(&model, feature),
            NegotiatedFeatureSupport::Unknown {
                scope: super::CapabilityScope::Model
            }
        );

        model.parameters.insert(
            ModelParameterKey::Temperature,
            super::CapabilitySupport::Unsupported {
                source: super::CapabilitySource::ProviderApi,
                reason: "model rejects temperature".to_string(),
            },
        );
        assert!(matches!(
            provider.negotiate(&model, feature),
            NegotiatedFeatureSupport::Unsupported {
                scope: super::CapabilityScope::Model,
                ..
            }
        ));

        model.parameters.insert(
            ModelParameterKey::Temperature,
            super::CapabilitySupport::supported(super::CapabilitySource::ProviderApi),
        );
        assert!(provider.negotiate(&model, feature).is_guaranteed());
    }

    #[test]
    fn negotiation_shortfall_distinguishes_missing_claims_from_rejections() {
        let unknown_model = NegotiatedFeatureSupport::Unknown {
            scope: super::CapabilityScope::Model,
        };
        assert_eq!(
            unknown_model.shortfall_scope(),
            Some(super::CapabilityScope::Model)
        );
        assert_eq!(
            unknown_model.shortfall_description("structured output", "bcode.bedrock", "m"),
            Some("model m has no structured output capability claim".to_string())
        );

        let unknown_provider = NegotiatedFeatureSupport::Unknown {
            scope: super::CapabilityScope::Provider,
        };
        assert_eq!(
            unknown_provider.shortfall_description("structured output", "bcode.bedrock", "m"),
            Some("provider bcode.bedrock has no structured output capability claim".to_string())
        );

        let unsupported = NegotiatedFeatureSupport::Unsupported {
            scope: super::CapabilityScope::Provider,
            source: super::CapabilitySource::BundledCatalog,
            reason: "surface lacks schema enforcement".to_string(),
        };
        assert_eq!(
            unsupported.shortfall_description("structured output", "bcode.bedrock", "m"),
            Some(
                "provider bcode.bedrock does not support structured output: surface lacks schema enforcement"
                    .to_string()
            )
        );

        let guaranteed = super::negotiate_feature_claims(
            &super::CapabilitySupport::supported(super::CapabilitySource::BundledCatalog),
            &super::CapabilitySupport::supported(super::CapabilitySource::BundledCatalog),
        );
        assert_eq!(guaranteed.shortfall_scope(), None);
        assert!(
            guaranteed
                .shortfall_description("structured output", "p", "m")
                .is_none()
        );
    }

    #[test]
    fn capability_negotiation_preserves_the_weaker_supported_fidelity() {
        let provider = super::CapabilitySupport::supported(super::CapabilitySource::BundledCatalog);
        let model = super::CapabilitySupport::Supported {
            source: super::CapabilitySource::ProviderApi,
            mechanism: super::CapabilityMechanism::AdapterMediated,
            fidelity: super::CapabilityFidelity::Reduced,
            execution: super::CapabilityExecution::ToolFreeProviderRound,
        };

        assert_eq!(
            super::negotiate_feature_claims(&provider, &model),
            NegotiatedFeatureSupport::Guaranteed {
                provider_source: super::CapabilitySource::BundledCatalog,
                model_source: super::CapabilitySource::ProviderApi,
                mechanism: super::CapabilityMechanism::AdapterMediated,
                fidelity: super::CapabilityFidelity::Reduced,
                execution: super::CapabilityExecution::ToolFreeProviderRound,
            }
        );
    }

    #[test]
    fn structured_output_negotiation_covers_supported_and_untrusted_execution_shapes() {
        use super::{
            CapabilityExecution, CapabilityFidelity, CapabilityMechanism, CapabilityScope,
            CapabilitySource, CapabilitySupport, NegotiatedFeatureSupport,
        };

        let supported = |source, mechanism, fidelity, execution| CapabilitySupport::Supported {
            source,
            mechanism,
            fidelity,
            execution,
        };
        let exact_native = supported(
            CapabilitySource::ProviderApi,
            CapabilityMechanism::Native,
            CapabilityFidelity::Exact,
            CapabilityExecution::Direct,
        );
        let reduced_native = supported(
            CapabilitySource::BundledCatalog,
            CapabilityMechanism::Native,
            CapabilityFidelity::Reduced,
            CapabilityExecution::Direct,
        );
        let adapter_tool_free = supported(
            CapabilitySource::ProviderApi,
            CapabilityMechanism::AdapterMediated,
            CapabilityFidelity::Reduced,
            CapabilityExecution::ToolFreeProviderRound,
        );

        assert_eq!(
            super::negotiate_feature_claims(&exact_native, &exact_native),
            NegotiatedFeatureSupport::Guaranteed {
                provider_source: CapabilitySource::ProviderApi,
                model_source: CapabilitySource::ProviderApi,
                mechanism: CapabilityMechanism::Native,
                fidelity: CapabilityFidelity::Exact,
                execution: CapabilityExecution::Direct,
            }
        );
        assert!(matches!(
            super::negotiate_feature_claims(&reduced_native, &exact_native),
            NegotiatedFeatureSupport::Guaranteed {
                mechanism: CapabilityMechanism::Native,
                fidelity: CapabilityFidelity::Reduced,
                execution: CapabilityExecution::Direct,
                ..
            }
        ));
        assert!(matches!(
            super::negotiate_feature_claims(&exact_native, &adapter_tool_free),
            NegotiatedFeatureSupport::Guaranteed {
                mechanism: CapabilityMechanism::AdapterMediated,
                fidelity: CapabilityFidelity::Reduced,
                execution: CapabilityExecution::ToolFreeProviderRound,
                ..
            }
        ));
        assert_eq!(
            super::negotiate_feature_claims(&CapabilitySupport::Unknown, &exact_native),
            NegotiatedFeatureSupport::Unknown {
                scope: CapabilityScope::Provider,
            }
        );
        assert!(matches!(
            super::negotiate_feature_claims(
                &exact_native,
                &CapabilitySupport::Unsupported {
                    source: CapabilitySource::ProviderApi,
                    reason: "model rejects schema".to_string(),
                },
            ),
            NegotiatedFeatureSupport::Unsupported {
                scope: CapabilityScope::Model,
                ..
            }
        ));
        assert!(matches!(
            super::negotiate_feature_claims(&adapter_tool_free, &exact_native),
            NegotiatedFeatureSupport::Guaranteed {
                execution: CapabilityExecution::ToolFreeProviderRound,
                ..
            }
        ));
    }

    #[test]
    fn resolved_feature_capabilities_require_guarantees_for_provider_policy() {
        let unknown = super::ResolvedModelFeatureCapabilities {
            structured_output: Some(super::NegotiatedFeatureSupport::Unknown {
                scope: super::CapabilityScope::Model,
            }),
            strict_tool_schema: Some(super::NegotiatedFeatureSupport::Unsupported {
                scope: super::CapabilityScope::Provider,
                source: super::CapabilitySource::BundledCatalog,
                reason: "unsupported".to_string(),
            }),
        };
        assert!(!unknown.structured_output_is_guaranteed());
        assert_eq!(unknown.tool_schema_mode(), None);

        let guaranteed = super::NegotiatedFeatureSupport::Guaranteed {
            provider_source: super::CapabilitySource::BundledCatalog,
            model_source: super::CapabilitySource::ProviderApi,
            mechanism: super::CapabilityMechanism::Native,
            fidelity: super::CapabilityFidelity::Exact,
            execution: super::CapabilityExecution::Direct,
        };
        let resolved = super::ResolvedModelFeatureCapabilities {
            structured_output: Some(guaranteed.clone()),
            strict_tool_schema: Some(guaranteed),
        };
        assert!(resolved.structured_output_is_guaranteed());
        assert_eq!(
            resolved.tool_schema_mode(),
            Some(super::ToolSchemaMode::Strict)
        );
    }

    #[test]
    fn older_supported_capability_payloads_default_to_native_exact_fidelity() {
        let support: super::CapabilitySupport = serde_json::from_value(serde_json::json!({
            "status": "supported",
            "source": "provider_api"
        }))
        .expect("old supported capability should decode");

        assert_eq!(
            support,
            super::CapabilitySupport::supported(super::CapabilitySource::ProviderApi)
        );
    }

    #[test]
    fn granular_capability_metadata_defaults_to_unknown_for_older_payloads() {
        let provider: super::ProviderCapabilities = serde_json::from_value(serde_json::json!({
            "provider_id": "old",
            "display_name": "Old",
            "capabilities": []
        }))
        .expect("old provider capabilities should decode");
        assert_eq!(provider.feature_support, ModelFeatureSupport::default());
        assert!(
            !provider
                .feature_support
                .parameter(ModelParameterKey::Temperature)
                .is_guaranteed()
        );

        let model: ModelInfo = serde_json::from_value(serde_json::json!({
            "model_id": "old-model",
            "display_name": "Old model"
        }))
        .expect("old model info should decode");
        assert_eq!(model.feature_support, ModelFeatureSupport::default());
    }

    #[test]
    fn request_feature_inventory_tracks_strict_tool_schema_intent() {
        let mut request: ModelTurnRequest = serde_json::from_value(serde_json::json!({
            "session_id": "00000000-0000-0000-0000-000000000000",
            "turn_id": "turn",
            "model_id": "model",
            "messages": [],
            "tools": [{
                "name": "lookup",
                "description": "lookup",
                "input_schema": {"type": "object"}
            }],
            "tool_schema_mode": "strict"
        }))
        .expect("request should decode");

        assert!(
            request
                .requested_features()
                .contains(&RequestedModelFeature::ToolSchema(ToolSchemaMode::Strict))
        );
        request.tool_schema_mode = Some(ToolSchemaMode::Permissive);
        let features = request.requested_features();
        assert!(features.contains(&RequestedModelFeature::ToolSchema(
            ToolSchemaMode::Permissive
        )));
        assert!(!features.contains(&RequestedModelFeature::ToolSchema(ToolSchemaMode::Strict)));
    }

    #[test]
    fn provider_capability_request_round_trips_context() {
        let request = super::ProviderCapabilitiesRequest {
            provider_context: ProviderRequestContext {
                model_profile: Some("profile".to_string()),
                ..ProviderRequestContext::default()
            },
            selected_model_id: Some("model".to_string()),
        };
        let value = serde_json::to_value(&request).expect("request should encode");
        let decoded = serde_json::from_value(value).expect("request should decode");
        assert_eq!(request, decoded);
    }

    #[test]
    fn request_feature_inventory_distinguishes_parameters_outputs_and_tool_modes() {
        let request: ModelTurnRequest = serde_json::from_value(serde_json::json!({
            "session_id": "00000000-0000-0000-0000-000000000000",
            "turn_id": "turn",
            "model_id": "model",
            "messages": [],
            "tools": [{"name":"lookup","description":"lookup","input_schema":{"type":"object"}}],
            "tool_call_policy": {"parallel": true, "choice": {"mode":"required"}},
            "parameters": {"temperature": 0.2},
            "structured_output": {"name":"answer","schema":{"type":"object"},"strict":true}
        }))
        .expect("feature request should decode");
        let requested = request.requested_features();

        assert!(requested.contains(&RequestedModelFeature::Parameter(
            ModelParameterKey::Temperature
        )));
        assert!(requested.contains(&RequestedModelFeature::StructuredOutput(
            StructuredOutputMode::StrictJsonSchema
        )));
        assert!(requested.contains(&RequestedModelFeature::ToolChoice(ToolChoiceMode::Required)));
        assert!(requested.contains(&RequestedModelFeature::ToolChoice(ToolChoiceMode::Parallel)));
    }

    #[test]
    fn request_feature_inventory_tracks_cache_hints_and_media_roles() {
        let mut request: ModelTurnRequest = serde_json::from_value(serde_json::json!({
            "session_id": "00000000-0000-0000-0000-000000000000",
            "turn_id": "turn",
            "model_id": "model",
            "messages": [{
                "role": "system",
                "content": [{
                    "type": "image",
                    "image": {"mime_type":"image/png","data_base64":"AA=="}
                }]
            }],
            "prompt_cache": {"mode":"aggressive"}
        }))
        .expect("media/cache request should decode");
        request.messages.push(super::ModelMessage {
            role: super::MessageRole::Tool,
            content: vec![super::ContentBlock::ToolResult {
                result: super::ToolResult {
                    call_id: "call".to_string(),
                    output: String::new(),
                    is_error: false,
                    content: vec![super::ToolResultContent::ImageRef {
                        image: super::ImageRefContent {
                            path: "artifact://image".to_string(),
                            mime_type: "image/png".to_string(),
                            artifact_id: None,
                            reference_key: None,
                            metadata: super::ImageMetadata::default(),
                        },
                    }],
                },
            }],
        });
        let requested = request.requested_features();

        assert!(requested.contains(&RequestedModelFeature::PromptCache(
            super::PromptCacheFeature::ConversationPrefix
        )));
        assert!(requested.contains(&RequestedModelFeature::MediaInput(
            super::MediaInputFeature::SystemImage
        )));
        assert!(requested.contains(&RequestedModelFeature::MediaInput(
            super::MediaInputFeature::ImageReference
        )));
    }

    #[test]
    fn model_turn_request_defaults_typed_tool_call_policy_when_omitted() {
        let request: ModelTurnRequest = serde_json::from_value(serde_json::json!({
            "session_id": "00000000-0000-0000-0000-000000000000",
            "turn_id": "turn",
            "model_id": "model",
            "messages": []
        }))
        .expect("request without typed policy should decode with the safe default");

        assert_eq!(request.tool_call_policy, ToolCallRequestPolicy::default());
    }

    #[test]
    fn typed_tool_call_policy_round_trips_parallel_intent() {
        let policy = ToolCallRequestPolicy {
            parallel: Some(true),
            ..ToolCallRequestPolicy::default()
        };
        let encoded = serde_json::to_value(&policy).expect("policy should encode");
        let decoded: ToolCallRequestPolicy =
            serde_json::from_value(encoded).expect("policy should decode");

        assert_eq!(decoded, policy);
    }

    #[test]
    fn parallel_tool_policy_preserves_supported_disabled_and_unknown_states() {
        let ready = ParallelToolCallCapabilities {
            provider: Some(true),
            model: Some(true),
            runtime: true,
        };
        assert_eq!(ready.negotiate(true, ToolChoice::Auto).parallel, Some(true));
        assert_eq!(
            ready.negotiate(false, ToolChoice::Auto).parallel,
            Some(false)
        );
        for capabilities in [
            ParallelToolCallCapabilities {
                provider: Some(false),
                ..ready
            },
            ParallelToolCallCapabilities {
                model: Some(false),
                ..ready
            },
            ParallelToolCallCapabilities {
                runtime: false,
                ..ready
            },
        ] {
            assert_eq!(
                capabilities.negotiate(true, ToolChoice::Auto).parallel,
                Some(false)
            );
        }
        for capabilities in [
            ParallelToolCallCapabilities {
                provider: None,
                ..ready
            },
            ParallelToolCallCapabilities {
                model: None,
                ..ready
            },
        ] {
            assert_eq!(
                capabilities.negotiate(true, ToolChoice::Auto).parallel,
                None
            );
        }
    }

    #[test]
    fn model_billing_scope_uses_effective_model_identity() {
        assert_eq!(
            model_billing_scope_from_effective_id("global.anthropic.claude-sonnet-4"),
            "global"
        );
        assert_eq!(
            model_billing_scope_from_effective_id("us.anthropic.claude-sonnet-4-20250514-v1:0"),
            "geo"
        );
        assert_eq!(
            model_billing_scope_from_effective_id("anthropic.claude-sonnet-4"),
            "in_region"
        );
    }

    #[test]
    fn model_service_tiers_normalize_to_catalog_vocabulary() {
        assert_eq!(normalize_model_service_tier("default"), "standard");
        assert_eq!(normalize_model_service_tier(" AUTO "), "standard");
        assert_eq!(normalize_model_service_tier("Priority"), "priority");
        assert_eq!(normalize_model_service_tier(" FAST "), "priority");
        assert_eq!(normalize_model_service_tier("flex"), "flex");
    }

    #[test]
    fn provider_metadata_debug_redacts_private_values() {
        let sentinel = "encrypted-sentinel-do-not-log";
        let event = ProviderTurnEvent::ProviderMetadata {
            key: "provider_state".to_owned(),
            value: sentinel.to_owned(),
        };
        let debug = format!("{event:?}");
        assert!(debug.contains("provider_state"));
        assert!(debug.contains("[REDACTED]"));
        assert!(!debug.contains(sentinel));

        let diagnostic = ProviderTurnEvent::ProviderMetadata {
            key: "diagnostic.safe".to_owned(),
            value: "visible".to_owned(),
        };
        assert!(format!("{diagnostic:?}").contains("visible"));
    }

    #[test]
    fn token_usage_prefers_provider_reported_total() {
        let usage = TokenUsage {
            input_tokens: Some(10),
            output_tokens: Some(5),
            total_tokens: Some(20),
            ..TokenUsage::default()
        };

        assert_eq!(usage.metered_total_tokens(), Some(20));
    }

    #[test]
    fn token_usage_falls_back_to_input_plus_output() {
        let usage = TokenUsage {
            input_tokens: Some(10),
            output_tokens: Some(5),
            ..TokenUsage::default()
        };

        assert_eq!(usage.metered_total_tokens(), Some(15));
    }

    #[test]
    fn pricing_estimate_charges_cached_input_separately() {
        let pricing = ModelPricingInfo {
            currency: "USD".to_string(),
            unit: ModelPricingUnit::PerMillionTokens,
            input: Some(ModelTokenPrice::from_micros(1_000_000)),
            cached_input: Some(ModelTokenPrice::from_micros(100_000)),
            cache_write_input: Some(ModelTokenPrice::from_micros(1_250_000)),
            output: Some(ModelTokenPrice::from_micros(4_000_000)),
            context_threshold_tokens: None,
            rules: Vec::new(),
            revision: None,
            source: ModelPricingSource::BundledCatalog,
        };
        let usage = TokenUsage {
            input_tokens: Some(2_000_000),
            cached_input_tokens: Some(500_000),
            cache_write_input_tokens: Some(100_000),
            output_tokens: Some(250_000),
            ..TokenUsage::default()
        };

        let cost = pricing.estimate_cost(&usage).expect("cost should estimate");

        assert_eq!(cost.total_micros, 2_575_000);
        assert_eq!(cost.components.len(), 4);
        assert_eq!(
            cost.components
                .iter()
                .map(|component| component.cost_micros)
                .sum::<u64>(),
            cost.total_micros
        );
    }

    #[test]
    fn pricing_rejects_overlapping_cache_subsets() {
        let pricing = ModelPricingInfo {
            currency: "USD".to_string(),
            unit: ModelPricingUnit::PerMillionTokens,
            input: Some(ModelTokenPrice::from_micros(1_000_000)),
            cached_input: Some(ModelTokenPrice::from_micros(100_000)),
            cache_write_input: Some(ModelTokenPrice::from_micros(1_250_000)),
            output: Some(ModelTokenPrice::from_micros(4_000_000)),
            context_threshold_tokens: None,
            rules: Vec::new(),
            revision: None,
            source: ModelPricingSource::BundledCatalog,
        };
        let usage = TokenUsage {
            input_tokens: Some(100),
            cached_input_tokens: Some(60),
            cache_write_input_tokens: Some(50),
            output_tokens: Some(1),
            ..TokenUsage::default()
        };

        assert!(pricing.estimate_cost(&usage).is_none());
        assert!(!usage.has_valid_input_breakdown());
    }

    #[test]
    fn pricing_estimate_honors_explicit_non_overlapping_usage_details() {
        let pricing = ModelPricingInfo {
            currency: "USD".to_string(),
            unit: ModelPricingUnit::PerMillionTokens,
            input: Some(ModelTokenPrice::from_micros(1_000_000)),
            cached_input: Some(ModelTokenPrice::from_micros(100_000)),
            cache_write_input: Some(ModelTokenPrice::from_micros(1_250_000)),
            output: Some(ModelTokenPrice::from_micros(4_000_000)),
            context_threshold_tokens: None,
            rules: Vec::new(),
            revision: None,
            source: ModelPricingSource::BundledCatalog,
        };
        let usage = TokenUsage {
            input_tokens: Some(1_000_000),
            cached_input_tokens: Some(0),
            cache_write_input_tokens: Some(900_000),
            output_tokens: Some(25_000),
            details: vec![
                ModelTokenUsageDetail {
                    bucket: ModelPricingBucket::Input,
                    modality: ModelTokenModality::Text,
                    tokens: 100_000,
                    cache_ttl_seconds: None,
                },
                ModelTokenUsageDetail {
                    bucket: ModelPricingBucket::CacheWriteInput,
                    modality: ModelTokenModality::Text,
                    tokens: 900_000,
                    cache_ttl_seconds: Some(30 * 60),
                },
                ModelTokenUsageDetail {
                    bucket: ModelPricingBucket::Output,
                    modality: ModelTokenModality::Text,
                    tokens: 25_000,
                    cache_ttl_seconds: None,
                },
            ]
            .into_boxed_slice(),
            ..TokenUsage::default()
        };

        let cost = pricing.estimate_cost(&usage).expect("cost should estimate");

        assert_eq!(cost.total_micros, 1_325_000);
        assert_eq!(cost.components[0].tokens, 100_000);
        assert_eq!(cost.components[1].tokens, 900_000);
    }

    #[test]
    fn pricing_requires_known_cache_and_complete_output_details() {
        let flat: ModelPricingInfo = serde_json::from_value(serde_json::json!({
            "currency": "USD", "unit": "per_million_tokens", "source": "user_override",
            "input": {"micros": 1_000_000}, "cached_input": {"micros": 100_000},
            "output": {"micros": 1_000_000}
        }))
        .unwrap();
        let mut conditional = flat.clone();
        conditional.rules = serde_json::from_value(serde_json::json!([
            {"bucket": "input", "price": {"micros": 1_000_000}},
            {"bucket": "cache_read_input", "price": {"micros": 100_000}},
            {"bucket": "output", "price": {"micros": 1_000_000}}
        ]))
        .unwrap();
        for pricing in [flat, conditional] {
            let mut usage = TokenUsage {
                input_tokens: Some(1000),
                output_tokens: Some(100),
                ..Default::default()
            };
            assert!(pricing.estimate_cost(&usage).is_none());
            usage.cached_input_tokens = Some(0);
            assert_eq!(pricing.estimate_cost(&usage).unwrap().total_micros, 1100);
            usage.details = vec![ModelTokenUsageDetail {
                bucket: ModelPricingBucket::Input,
                modality: ModelTokenModality::Text,
                tokens: 1000,
                cache_ttl_seconds: None,
            }]
            .into_boxed_slice();
            assert!(pricing.estimate_cost(&usage).is_none());
            usage.details = vec![
                ModelTokenUsageDetail {
                    bucket: ModelPricingBucket::Input,
                    modality: ModelTokenModality::Text,
                    tokens: 1000,
                    cache_ttl_seconds: None,
                },
                ModelTokenUsageDetail {
                    bucket: ModelPricingBucket::Output,
                    modality: ModelTokenModality::Text,
                    tokens: 100,
                    cache_ttl_seconds: None,
                },
            ]
            .into_boxed_slice();
            assert_eq!(pricing.estimate_cost(&usage).unwrap().total_micros, 1100);
        }
    }

    #[test]
    fn pricing_arithmetic_uses_wide_intermediate_and_rejects_overflow() {
        let price = Some(ModelTokenPrice::from_micros(u64::MAX));
        assert_eq!(super::price_bucket_micros(1_000_000, price), Some(u64::MAX));
        assert_eq!(super::price_bucket_micros(1_000_001, price), None);
        assert!(
            !TokenUsage {
                input_tokens: Some(u32::MAX),
                cached_input_tokens: Some(u32::MAX),
                cache_write_input_tokens: Some(1),
                ..Default::default()
            }
            .has_valid_input_breakdown()
        );
    }

    #[test]
    fn pricing_estimate_preserves_zero_cost_as_known() {
        let pricing = ModelPricingInfo {
            currency: "USD".to_string(),
            unit: ModelPricingUnit::PerMillionTokens,
            input: Some(ModelTokenPrice::from_micros(0)),
            cached_input: None,
            cache_write_input: None,
            output: Some(ModelTokenPrice::from_micros(0)),
            context_threshold_tokens: None,
            rules: Vec::new(),
            revision: None,
            source: ModelPricingSource::UserOverride,
        };
        let usage = TokenUsage {
            input_tokens: Some(42),
            output_tokens: Some(0),
            ..TokenUsage::default()
        };

        let estimate = pricing.estimate_cost(&usage).expect("known free cost");
        assert_eq!(estimate.total_micros, 0);
    }

    #[test]
    fn pricing_estimate_preserves_sub_micro_rounding_as_known() {
        let pricing = ModelPricingInfo {
            currency: "USD".to_string(),
            unit: ModelPricingUnit::PerMillionTokens,
            input: Some(ModelTokenPrice::from_micros(1)),
            cached_input: None,
            cache_write_input: None,
            output: Some(ModelTokenPrice::from_micros(1)),
            context_threshold_tokens: None,
            rules: Vec::new(),
            revision: None,
            source: ModelPricingSource::UserOverride,
        };
        let usage = TokenUsage {
            input_tokens: Some(1),
            output_tokens: Some(0),
            ..TokenUsage::default()
        };

        let estimate = pricing.estimate_cost(&usage).expect("known rounded cost");
        assert_eq!(estimate.total_micros, 0);
    }

    #[test]
    fn conditional_pricing_uses_complete_request_input_at_threshold_boundaries() {
        let short_rate = ModelTokenPrice::from_micros(1_000_000);
        let long_rate = ModelTokenPrice::from_micros(2_000_000);
        let pricing = ModelPricingInfo {
            currency: "USD".to_string(),
            unit: ModelPricingUnit::PerMillionTokens,
            input: None,
            cached_input: None,
            cache_write_input: None,
            output: None,
            rules: vec![
                ModelPricingRule {
                    bucket: ModelPricingBucket::Input,
                    modality: Some(ModelTokenModality::Text),
                    service_tier: Some("standard".to_string()),
                    invocation_class: Some(ModelInvocationClass::OnDemand),
                    cache_ttl_seconds: None,
                    min_request_input_tokens: None,
                    max_request_input_tokens: Some(272_000),
                    billing_scope: None,
                    price: short_rate,
                },
                ModelPricingRule {
                    bucket: ModelPricingBucket::Input,
                    modality: Some(ModelTokenModality::Text),
                    service_tier: Some("standard".to_string()),
                    invocation_class: Some(ModelInvocationClass::OnDemand),
                    cache_ttl_seconds: None,
                    min_request_input_tokens: Some(272_001),
                    max_request_input_tokens: None,
                    billing_scope: None,
                    price: long_rate,
                },
            ],
            revision: Some("fixture-v1".to_string()),
            context_threshold_tokens: Some(272_000),
            source: ModelPricingSource::BundledCatalog,
        };
        let usage_at = |request_input_tokens| TokenUsage {
            input_tokens: Some(1_000_000),
            output_tokens: Some(0),
            pricing_context: Box::new(ModelPricingContext {
                service_tier: Some("standard".to_string()),
                invocation_class: Some(ModelInvocationClass::OnDemand),
                request_input_tokens: Some(request_input_tokens),
                ..ModelPricingContext::default()
            }),
            ..TokenUsage::default()
        };

        assert_eq!(
            pricing
                .estimate_cost(&usage_at(272_000))
                .expect("short-context estimate")
                .components[0]
                .price,
            short_rate
        );
        assert_eq!(
            pricing
                .estimate_cost(&usage_at(272_001))
                .expect("long-context estimate")
                .components[0]
                .price,
            long_rate
        );
        assert!(
            pricing
                .estimate_cost(&TokenUsage {
                    input_tokens: Some(1),
                    output_tokens: Some(0),
                    pricing_context: Box::new(ModelPricingContext {
                        service_tier: Some("standard".to_string()),
                        invocation_class: Some(ModelInvocationClass::OnDemand),
                        ..ModelPricingContext::default()
                    }),
                    ..TokenUsage::default()
                })
                .is_none()
        );
    }

    #[test]
    fn conditional_pricing_rejects_overlapping_matching_rules() {
        let duplicate = ModelPricingRule {
            bucket: ModelPricingBucket::Input,
            modality: Some(ModelTokenModality::Text),
            service_tier: Some("standard".to_string()),
            invocation_class: Some(ModelInvocationClass::OnDemand),
            cache_ttl_seconds: None,
            min_request_input_tokens: None,
            max_request_input_tokens: None,
            billing_scope: None,
            price: ModelTokenPrice::from_micros(1_000_000),
        };
        let pricing = ModelPricingInfo {
            currency: "USD".to_string(),
            unit: ModelPricingUnit::PerMillionTokens,
            input: None,
            cached_input: None,
            cache_write_input: None,
            output: None,
            context_threshold_tokens: None,
            rules: vec![duplicate.clone(), duplicate],
            revision: Some("fixture-v1".to_string()),
            source: ModelPricingSource::BundledCatalog,
        };
        let usage = TokenUsage {
            input_tokens: Some(1),
            output_tokens: Some(0),
            pricing_context: Box::new(ModelPricingContext {
                service_tier: Some("standard".to_string()),
                invocation_class: Some(ModelInvocationClass::OnDemand),
                ..ModelPricingContext::default()
            }),
            ..TokenUsage::default()
        };

        assert!(pricing.estimate_cost(&usage).is_none());
    }

    #[test]
    fn pricing_estimate_rejects_partial_pricing_coverage() {
        let pricing = ModelPricingInfo {
            currency: "USD".to_string(),
            unit: ModelPricingUnit::PerMillionTokens,
            input: Some(ModelTokenPrice::from_micros(1)),
            cached_input: None,
            cache_write_input: None,
            output: None,
            context_threshold_tokens: None,
            rules: Vec::new(),
            revision: None,
            source: ModelPricingSource::UserOverride,
        };
        let usage = TokenUsage {
            input_tokens: Some(1),
            output_tokens: Some(1),
            ..TokenUsage::default()
        };

        assert!(pricing.estimate_cost(&usage).is_none());
    }

    #[test]
    fn pricing_estimate_rejects_unknown_separately_priced_cache_usage() {
        let pricing = ModelPricingInfo {
            currency: "USD".to_string(),
            unit: ModelPricingUnit::PerMillionTokens,
            input: Some(ModelTokenPrice::from_micros(1)),
            cached_input: Some(ModelTokenPrice::from_micros(1)),
            cache_write_input: None,
            output: Some(ModelTokenPrice::from_micros(1)),
            context_threshold_tokens: None,
            rules: Vec::new(),
            revision: None,
            source: ModelPricingSource::UserOverride,
        };
        let usage = TokenUsage {
            input_tokens: Some(1),
            output_tokens: Some(1),
            cached_input_tokens: None,
            ..TokenUsage::default()
        };

        assert!(pricing.estimate_cost(&usage).is_none());
    }

    #[test]
    fn pricing_estimate_is_unknown_without_priced_buckets() {
        let pricing = ModelPricingInfo {
            currency: "USD".to_string(),
            unit: ModelPricingUnit::PerMillionTokens,
            input: None,
            cached_input: None,
            cache_write_input: None,
            output: None,
            context_threshold_tokens: None,
            rules: Vec::new(),
            revision: None,
            source: ModelPricingSource::Unknown,
        };

        assert!(pricing.estimate_cost(&TokenUsage::default()).is_none());
    }

    #[test]
    fn overloaded_error_category_serializes_as_snake_case() {
        let encoded = serde_json::to_string(&ProviderErrorCategory::Overloaded)
            .expect("category should encode");
        assert_eq!(encoded, "\"overloaded\"");

        let decoded: ProviderErrorCategory =
            serde_json::from_str(&encoded).expect("category should decode");
        assert_eq!(decoded, ProviderErrorCategory::Overloaded);
    }

    #[test]
    fn model_catalog_policy_preserves_tagged_json_shape() {
        let policy = ModelCatalogPolicy::ExpandSupported {
            provider_id: "openai".to_owned(),
            target: ModelCatalogSupportHint {
                provider: "openai".to_owned(),
                auth_mode: "api_key".to_owned(),
                api_surface: "responses".to_owned(),
                integration: None,
            },
            authority: ModelListAuthority::Partial,
        };

        let encoded = serde_json::to_value(&policy).expect("policy should encode");
        assert_eq!(encoded["kind"], "expand_supported");
        assert_eq!(encoded["provider_id"], "openai");

        let decoded: ModelCatalogPolicy =
            serde_json::from_value(encoded).expect("policy should decode");
        assert_eq!(decoded, policy);
    }

    #[test]
    fn model_list_visibility_is_local_not_serialized() {
        let list = ModelList {
            models: vec![ModelInfo {
                model_id: "hidden".to_string(),
                display_name: "Hidden".to_string(),
                is_default: false,
                context_window: None,
                max_output_tokens: None,
                max_image_input_base64_bytes: None,
                capabilities: std::collections::BTreeSet::new(),
                feature_support: super::ModelFeatureSupport::default(),
                reasoning: None,
                cache: super::ModelCacheInfo::default(),
                metadata_source: None,
                pricing: None,
                api_surface: None,
                visibility: ModelVisibility::Ignored {
                    source: ModelVisibilitySource::State,
                    rule: "hidden".to_string(),
                },
            }],
            catalog: super::ModelCatalogHints::default(),
        };

        let encoded = serde_json::to_string(&list).expect("model list should encode");
        let decoded: ModelList = serde_json::from_str(&encoded).expect("model list should decode");

        assert_eq!(decoded.models[0].visibility, ModelVisibility::Visible);
    }
}

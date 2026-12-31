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

use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::collections::{BTreeMap, BTreeSet};

pub mod diagnostics;
/// Portable execution-route catalog contracts; no harness implementation dependency.
pub mod execution;
pub mod host_operation;
pub mod judgement;
/// Content-free lineage for normalized requests and provider conversion observations.
pub mod lineage;

mod defaults;
mod feature_support;
pub use feature_support::{
    MediaInputFeature, ModelParameterKey, PromptCacheFeature, StructuredOutputMode, ToolChoiceMode,
};

mod usage;
pub use usage::{UsageCaptureSpec, UsageDecoder};

mod status;
pub use status::SessionModelStatus;

mod contract_validation;
pub use contract_validation::{
    ContractViolation, ValidateContract, insert_sorted_unique, sorted_set, sorted_unique,
};

/// The model-provider contract generated from `bpdl/model-provider.bpdl`.
#[allow(
    clippy::all,
    clippy::pedantic,
    clippy::nursery,
    clippy::cargo,
    missing_docs,
    unreachable_pub
)]
pub mod bpdl {
    include!(concat!(env!("OUT_DIR"), "/model_provider.rs"));
}

/// The judgement contracts generated from `bpdl/judgement.bpdl`.
#[allow(
    clippy::all,
    clippy::pedantic,
    clippy::nursery,
    clippy::cargo,
    missing_docs,
    unreachable_pub
)]
pub mod judgement_bpdl {
    include!(concat!(env!("OUT_DIR"), "/judgement.rs"));
}

// The judgement contract names the model-provider types it imports by this crate's path.
extern crate self as bcode_model;

pub use bcode_session_models::{OriginalUsage, ReasoningActivityEvent};
/// Interface identity, operations, endpoints and provider bindings of the generated contract.
pub use bpdl::model_provider as contract;
pub use bpdl::model_provider::{
    AuthPrimeRequest, AuthPrimeResponse, AuthPrimeStatus, AuthResetCreditConsumeRequest,
    AuthResetCreditConsumeResponse, AuthResetCreditConsumeStatus, AuthResetCreditSnapshot,
    AuthResetCreditsRequest, AuthResetCreditsResponse, AuthResetCreditsSummary,
    AuthUsageCapabilities, AuthUsageCapability, AuthUsageMeterSnapshot, AuthUsageRequest,
    AuthUsageResponse, AuthUsageWindowRef, AuthUsageWindowSnapshot, CapabilityExecution,
    CapabilityFidelity, CapabilityMechanism, CapabilitySource, CapabilitySupport,
    CompactContextRequest, CompactContextResponse, ContentBlock, ContextLineageEntry,
    ContextManagementCapabilities, ContextManagementCapabilitiesRequest, ContextManagementRequest,
    ContextRepresentationDisposition, ContextRepresentationEntry, ConversationReuseHints,
    ConversationReuseMode, ExactRequestInputTokens, HistoryCapabilities,
    HistoryCapabilitiesRequest, HistoryPageEntry, HistoryRateLimitDetails, HistoryScopeSupport,
    ImageContent, ImageMetadata, ImageRefContent, ListHistoryPageRequest, ListHistoryPageResponse,
    LoadHistorySnapshotRequest, MediaInputSupport, MessageRole, ModelApiSurface, ModelAvailability,
    ModelAvailabilityObservation, ModelAvailabilityReason, ModelAvailabilityStatus,
    ModelCacheCapability, ModelCacheInfo, ModelCapability, ModelCatalogHints, ModelCatalogPolicy,
    ModelCatalogSupportHint, ModelCheckReason, ModelCheckScope, ModelCheckStatus,
    ModelFeatureSupport, ModelInfo, ModelInvocationClass, ModelList, ModelListAuthority,
    ModelListRequest, ModelMessage, ModelMetadataSource, ModelParameterSupport, ModelParameters,
    ModelPricingBucket, ModelPricingContext, ModelPricingInfo, ModelPricingRule,
    ModelPricingSource, ModelPricingUnit, ModelReasoningCapabilitySource, ModelReasoningInfo,
    ModelTokenModality, ModelTokenPrice, ModelTokenUsageDetail, ModelTurnRequest, ModelVisibility,
    ModelVisibilitySource, NativeWebSearchRequest, NativeWebSearchResponse, NativeWebSearchResult,
    PromptCacheHints, PromptCacheMode, PromptCachePoint, PromptCacheSupport,
    ProviderAttemptOutcome, ProviderAttemptTiming, ProviderAuthCandidate, ProviderAuthContext,
    ProviderAuthCredential, ProviderAuthDiagnostic, ProviderAuthPoolQuota, ProviderAuthPoolRouting,
    ProviderAuthStorageRef, ProviderCapabilities, ProviderCapabilitiesRequest, ProviderCapability,
    ProviderContextFormat, ProviderError, ProviderErrorCategory, ProviderErrorSource,
    ProviderFailureCapability, ProviderFailureContext, ProviderFailureSourceKind, ProviderMetadata,
    ProviderOutputEvent, ProviderRequestContext, ProviderRequestProjection, ProviderRequestValue,
    ProviderRetryHint, ProviderRetryRule, ProviderRetryRuleMatch, ProviderTurnEvent,
    ReasoningControl, ReasoningEffort, RequestContextLineage, RequestContextRepresentation,
    RunTurnResponse, StartupModelChoicesResponse, StartupModelReadiness, StartupReadinessRequest,
    StartupReadinessResponse, StartupRecommendation, StartupRecommendationRequest,
    StartupRecommendationResponse, StopReason, StructuredOutputRequest, StructuredOutputSupport,
    TokenUsage, ToolCall, ToolCallRequestPolicy, ToolChoice, ToolChoiceSupport, ToolDefinition,
    ToolResult, ToolResultContent, ToolSchemaMode, ToolSchemaSupport, UploadedImageVisualProbe,
    ValidateConfigRequest, ValidateConfigResponse, VerifyImageUploadRequest,
    VerifyImageUploadResponse, VerifyModelRequest, VerifyModelResponse, VerifyModelStatus,
};

/// Provider context setting for explicit catalog provider mapping.
pub const CATALOG_PROVIDER_ID_SETTING: &str = "catalog_provider_id";

/// Host opt-in for private original billing events on otherwise compatible provider interfaces.
/// Set this request metadata key to `"true"`.
pub const CAPTURE_ORIGINAL_USAGE_METADATA_KEY: &str = "bcode_capture_original_usage";

/// The checked request frame of one `run_turn` call.
///
/// # Errors
///
/// Returns an error when the request cannot be encoded.
pub fn run_turn_payload(request: &ModelTurnRequest) -> Result<Vec<u8>, String> {
    let message = bmux_plugin_sdk::encode_service_message(&contract::client::RunTurnRequest {
        request: request.clone(),
    })
    .map_err(|error| error.to_string())?;
    bmux_plugin_sdk::service_contract::encode(
        contract::INTERFACE_ID_STR,
        contract::SERVICE_CONTRACT,
        &message,
    )
    .map_err(|error| error.to_string())
}

/// Decode the checked response frame `run_turn` ends with.
///
/// # Errors
///
/// Returns an error when `payload` is not a `run_turn` response frame.
pub fn decode_run_turn_response(payload: &[u8]) -> Result<RunTurnResponse, String> {
    bmux_plugin_sdk::service_contract::decode_response(payload)
        .and_then(bmux_plugin_sdk::decode_service_message::<RunTurnResponse>)
        .map_err(|error| error.to_string())
}

/// Encode one `run_turn` event as the contract's typed event frame.
///
/// # Errors
///
/// Returns an error when the event cannot be encoded.
pub fn encode_turn_event(event: &ProviderTurnEvent) -> Result<Vec<u8>, String> {
    bmux_plugin_sdk::encode_service_message::<contract::client::RunTurnEvent>(event)
        .map_err(|error| error.to_string())
}

/// Decode and validate one `run_turn` event frame.
///
/// # Errors
///
/// Returns an error when `payload` is not a turn event frame or the event breaks a contract
/// invariant.
pub fn decode_turn_event(payload: &[u8]) -> Result<ProviderTurnEvent, String> {
    let event = bmux_plugin_sdk::decode_service_message::<contract::client::RunTurnEvent>(payload)
        .map_err(|error| error.to_string())?;
    event
        .validate_contract()
        .map_err(|violation| violation.to_string())?;
    Ok(event)
}

impl RunTurnResponse {
    /// A turn that ended with `stop_reason` and reported everything else through its events.
    #[must_use]
    pub fn stopped(stop_reason: StopReason) -> Self {
        Self {
            stop_reason: Some(stop_reason),
            ..Self::default()
        }
    }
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

/// Provider-neutral instruction used to transition completed tool work into authoritative structured
/// output. Hosts add this only for a dedicated structured-output finalization round.
pub const STRUCTURED_OUTPUT_FINALIZATION_INSTRUCTION: &str = "Return the final result now. Produce only the requested structured output from the completed work and tool results.";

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
        /// Adapter-mediated if either claim is, otherwise native.
        mechanism: CapabilityMechanism,
        /// Reduced if either claim is, otherwise exact.
        fidelity: CapabilityFidelity,
        /// A tool-free provider round if either claim requires one, otherwise direct.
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
    /// `feature` is a human-readable feature name. The description names the feature, the scope's
    /// supplied provider/model identifier and any rejection reason; remediation guidance belongs
    /// to the layer that knows where claims originate.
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

impl ModelFeatureSupport {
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

/// Secret-free models available through one exact provider account.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderAccountModels {
    /// Opaque account reference; never a credential.
    pub account_reference: String,
    /// Owning model-provider plugin.
    pub provider_plugin_id: String,
    /// Authentication provider label and account label.
    pub display_name: String,
    /// Centrally resolved model catalog for this account; also empty when resolving it failed.
    pub models: ModelList,
}

/// Application boundary for secret-free, caller-scoped account model discovery.
pub trait ProviderAccountModelsApplication: Sync {
    /// Discover bounded catalogs for locally present accounts.
    ///
    /// Providers may list models over the network, but receive no credentials for it.
    ///
    /// # Errors
    /// Returns a normalized message when caller configuration or account metadata is unavailable.
    fn provider_account_models(
        &self,
    ) -> impl std::future::Future<Output = Result<Vec<ProviderAccountModels>, String>> + Send;
}

/// Bounded, explicitly authorized model-check request. Admission validates 1–16 ids.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelCheckRequest {
    /// Exact provider-native model ids, not prompts.
    pub model_ids: Vec<String>,
    /// Must be true before any provider request is sent.
    pub allow_requests: bool,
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
    /// Actual attempted scope, absent unless the provider reported an observation of the attempt.
    pub scope: Option<ModelCheckScope>,
}

/// Bounded batch report in request order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelCheckReport {
    /// One result per admitted/requested model id.
    pub results: Vec<ModelCheckResult>,
}

// A price is a plain amount; the generated record derives `Clone` only.
impl Copy for ModelTokenPrice {}

impl ModelTokenPrice {
    /// Construct a token price from currency micros.
    #[must_use]
    pub const fn from_micros(micros: u64) -> Self {
        Self { micros }
    }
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
    let profile_id = model_id
        .split_once(":inference-profile/")
        .map_or(model_id, |(_, profile)| profile);
    if profile_id.starts_with("global.") {
        "global"
    } else if profile_id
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
    /// Price per million tokens applied to this component.
    pub price: ModelTokenPrice,
    /// Cost of `tokens` in micros of the pricing currency, rounded down.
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
    /// Without rules this is [`Self::estimate_cost`], and `context` is ignored.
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
///
/// An absent or unadvertised `current` selects the first value. Returns `None` when `values` is
/// empty.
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

impl From<serde_json::Value> for ProviderRequestValue {
    fn from(value: serde_json::Value) -> Self {
        match value {
            serde_json::Value::Null => Self::Null,
            serde_json::Value::Bool(value) => Self::Bool { value },
            serde_json::Value::Number(value) => Self::Number {
                value: value.to_string(),
            },
            serde_json::Value::String(value) => Self::String { value },
            serde_json::Value::Array(values) => Self::Array {
                value: values.into_iter().map(Self::from).collect(),
            },
            serde_json::Value::Object(values) => Self::Object {
                value: values
                    .into_iter()
                    .map(|(key, value)| (key, Self::from(value)))
                    .collect(),
            },
        }
    }
}

impl From<ProviderRequestValue> for serde_json::Value {
    fn from(value: ProviderRequestValue) -> Self {
        match value {
            ProviderRequestValue::Null => Self::Null,
            ProviderRequestValue::Bool { value } => Self::Bool(value),
            ProviderRequestValue::Number { value } => value
                .parse::<serde_json::Number>()
                .map_or(Self::String(value), Self::Number),
            ProviderRequestValue::String { value } => Self::String(value),
            ProviderRequestValue::Array { value } => {
                Self::Array(value.into_iter().map(Self::from).collect())
            }
            ProviderRequestValue::Object { value } => Self::Object(
                value
                    .into_iter()
                    .map(|(key, value)| (key, Self::from(value)))
                    .collect(),
            ),
        }
    }
}

/// Provider-owned typed request extension.
///
/// Extension payload types belong to the provider crate that interprets them. The provider ID
/// scopes the serialized key, so decoding an extension type reads only its owner's payload. The
/// request context does not filter payloads by the provider that receives it.
pub trait ProviderRequestExtension: Serialize + DeserializeOwned {
    /// Provider/plugin ID that owns this extension payload.
    const PROVIDER_ID: &'static str;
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
///
/// Hosts must check provider capability metadata before setting this request metadata key.
/// Both metadata values are `"true"`.
pub const PROVIDER_ATTEMPT_TIMING_V1: &str = "bcode_provider_attempt_timing_v1";

impl ConversationReuseMode {
    /// Return whether provider-native continuation may be used.
    #[must_use]
    pub const fn is_enabled(self) -> bool {
        matches!(self, Self::Auto)
    }
}

impl PromptCacheMode {
    /// Return whether provider cache hints should be emitted.
    #[must_use]
    pub const fn is_enabled(self) -> bool {
        !matches!(self, Self::Off)
    }

    /// Return whether this mode requests [`PromptCacheFeature::ConversationPrefix`].
    ///
    /// Where the model supports explicit cache points, hosts may place them in messages in any
    /// enabled mode, not only when this is true.
    #[must_use]
    pub const fn cache_conversation_prefix(self) -> bool {
        matches!(self, Self::Aggressive)
    }
}

impl PromptCacheHints {
    /// Hints that ask the provider for no prompt caching at all.
    ///
    /// The default hints are not this: their mode is [`PromptCacheMode::Auto`].
    #[must_use]
    pub fn off() -> Self {
        Self {
            mode: PromptCacheMode::Off,
            ..Self::default()
        }
    }
}

/// Empty acknowledgement response.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AckResponse {}

pub use bcode_session_models::TurnOutputPosition;

impl ProviderTurnEvent {
    /// Create one positioned v2 provider output event.
    #[must_use]
    pub const fn output(position: TurnOutputPosition, event: ProviderOutputEvent) -> Self {
        Self::Output {
            position: position.get(),
            event,
        }
    }

    /// Return positioned output when this is a v2 output envelope.
    #[must_use]
    pub const fn positioned_output(&self) -> Option<(TurnOutputPosition, &ProviderOutputEvent)> {
        match self {
            Self::Output { position, event } => Some((TurnOutputPosition::new(*position), event)),
            _ => None,
        }
    }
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
    pub const fn support_in(self, support: &ModelFeatureSupport) -> &CapabilitySupport {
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
    /// Remove every cache key, hint and cache point when the cache mode is off.
    ///
    /// Provider adapters call this before they project a request, so that a contradictory hint
    /// or a leftover point cannot ask for caching that the user turned off. Requests with an
    /// enabled mode are unchanged.
    pub fn enforce_prompt_cache_mode(&mut self) {
        if !self.prompt_cache.mode.is_enabled() {
            self.disable_prompt_cache();
        }
    }

    /// Turn prompt caching off for this request and remove everything that asks for it.
    pub fn disable_prompt_cache(&mut self) {
        self.prompt_cache = PromptCacheHints::off();
        for message in &mut self.messages {
            message
                .content
                .retain(|block| !matches!(block, ContentBlock::CachePoint { .. }));
        }
    }

    /// Return every granular feature explicitly exercised by this request.
    ///
    /// [`PromptCacheHints::ttl_seconds`] adds no feature; only a cache point's TTL requests
    /// [`PromptCacheFeature::Ttl`].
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

impl ProviderFailureContext {
    /// Validate required context fields.
    #[must_use]
    pub fn is_actionable(&self) -> bool {
        !self.provider_id.trim().is_empty()
            && !self.source.trim().is_empty()
            && !self.remediation.trim().is_empty()
    }
}

impl ProviderError {
    /// Attach actionable auth/config context.
    #[must_use]
    pub fn with_failure(mut self, failure: ProviderFailureContext) -> Self {
        self.failure = Some(Box::new(failure));
        self
    }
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
        ProviderErrorCategory, ProviderErrorSource, ProviderRequestContext,
        ProviderRequestExtension, ProviderTurnEvent, RequestedModelFeature, StructuredOutputMode,
        TokenUsage, ToolCallRequestPolicy, ToolChoice, ToolChoiceMode, ToolSchemaMode,
        model_billing_scope_from_effective_id, normalize_model_service_tier,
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
            diagnostic_context: std::iter::once(("http_status".to_string(), "429".to_string()))
                .collect(),
            sources: vec![ProviderErrorSource {
                source: "provider_api".to_string(),
                code: Some("limit".to_string()),
                message: Some("upstream limited".to_string()),
            }],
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
        assert_eq!(decoded.sources, []);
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
        assert_eq!(
            model_billing_scope_from_effective_id(
                "arn:aws:bedrock:us-east-1:123456789012:inference-profile/global.anthropic.claude-fable-5-1"
            ),
            "global"
        );
        assert_eq!(
            model_billing_scope_from_effective_id(
                "arn:aws:bedrock:us-east-1:123456789012:inference-profile/us.anthropic.claude-fable-5-1"
            ),
            "geo"
        );
        assert_eq!(
            model_billing_scope_from_effective_id("us-gov.anthropic.claude-fable-5-1"),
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
            metadata: super::ProviderMetadata {
                key: "provider_state".to_owned(),
                value: sentinel.to_owned(),
            },
        };
        let debug = format!("{event:?}");
        assert!(debug.contains("provider_state"));
        assert!(debug.contains("[REDACTED]"));
        assert!(!debug.contains(sentinel));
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
            ],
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
            }];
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
            ];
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
            pricing_context: ModelPricingContext {
                service_tier: Some("standard".to_string()),
                invocation_class: Some(ModelInvocationClass::OnDemand),
                request_input_tokens: Some(request_input_tokens),
                ..ModelPricingContext::default()
            },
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
                    pricing_context: ModelPricingContext {
                        service_tier: Some("standard".to_string()),
                        invocation_class: Some(ModelInvocationClass::OnDemand),
                        ..ModelPricingContext::default()
                    },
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
            pricing_context: ModelPricingContext {
                service_tier: Some("standard".to_string()),
                invocation_class: Some(ModelInvocationClass::OnDemand),
                ..ModelPricingContext::default()
            },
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
    fn model_list_visibility_is_host_assigned() {
        let list = ModelList {
            models: vec![ModelInfo {
                model_id: "hidden".to_string(),
                display_name: "Hidden".to_string(),
                is_default: false,
                context_window: None,
                max_output_tokens: None,
                max_image_input_base64_bytes: None,
                capabilities: Vec::new(),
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

        // The host carries its visibility decisions with the list, but a provider's own list
        // must leave every model visible.
        let encoded = serde_json::to_string(&list).expect("model list should encode");
        let decoded: ModelList = serde_json::from_str(&encoded).expect("model list should decode");
        assert_eq!(decoded, list);
        assert!(super::ValidateContract::validate_contract(&decoded).is_err());
        let mut from_provider = decoded;
        from_provider.models[0].visibility = ModelVisibility::Visible;
        assert!(super::ValidateContract::validate_contract(&from_provider).is_ok());
    }

    #[test]
    fn enforcing_the_cache_mode_removes_every_cache_request_only_when_off() {
        let request: super::ModelTurnRequest = serde_json::from_value(serde_json::json!({
            "session_id": "00000000-0000-0000-0000-000000000001",
            "turn_id": "turn",
            "model_id": "model",
            "messages": [{"role": "user", "content": [
                {"type": "text", "text": "hello"},
                {"type": "cache_point", "hint": {"ttl_seconds": 3600}}
            ]}],
            "prompt_cache": {
                "mode": "aggressive",
                "key": "session",
                "ttl_seconds": 3600,
                "cache_system_prompt": true,
                "cache_tools": true
            }
        }))
        .unwrap();

        let mut enabled = request.clone();
        enabled.enforce_prompt_cache_mode();
        assert_eq!(enabled, request);

        let mut off = request;
        off.prompt_cache.mode = super::PromptCacheMode::Off;
        off.enforce_prompt_cache_mode();
        assert_eq!(off.prompt_cache, super::PromptCacheHints::off());
        assert_eq!(
            off.messages[0].content,
            [super::ContentBlock::Text {
                text: "hello".to_string()
            }]
        );
    }

    #[test]
    fn history_request_diagnostics_omit_context_and_source_identity() {
        let context = ProviderRequestContext {
            env: [("PRIVATE_TOKEN".into(), "secret-marker".into())].into(),
            auth_profile: Some("private-profile".into()),
            ..Default::default()
        };
        let load = super::LoadHistorySnapshotRequest {
            schema_version: 1,
            provider_context: context.clone(),
            conversation_id: "private-conversation".into(),
            selected_node: Some("private-branch".into()),
        };
        let list = super::ListHistoryPageRequest {
            schema_version: 1,
            provider_context: context,
            offset: 0,
            limit: 20,
            archived: false,
        };
        for diagnostic in [format!("{load:?}"), format!("{list:#?}")] {
            for private in [
                "PRIVATE_TOKEN",
                "secret-marker",
                "private-profile",
                "private-conversation",
                "private-branch",
            ] {
                assert!(!diagnostic.contains(private));
            }
        }
        // Redaction is diagnostic-only; the authorized service still receives context.
        let wire = serde_json::to_vec(&load).unwrap();
        let decoded: super::LoadHistorySnapshotRequest = serde_json::from_slice(&wire).unwrap();
        assert_eq!(decoded.provider_context, load.provider_context);
        assert_eq!(decoded.conversation_id, load.conversation_id);
        assert_eq!(decoded.selected_node, load.selected_node);
    }
}

#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Versioned schema types for Bcode model catalog documents.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

pub use live::{LIVE_SNAPSHOT_SCHEMA_VERSION, LiveCatalogSnapshot, LiveModel, LiveModelMetadata};

mod evidence;
mod live;
pub use evidence::{
    EVIDENCE_SCHEMA_VERSION, EvidenceCapability, EvidenceDocument, EvidenceOutcome,
    EvidenceResolution, EvidenceScope, ModelSupportEvidence,
};

/// Normalized model-catalog diagnostics exposed at the application boundary.
///
/// This portable snapshot uses the enclosing application protocol's version semantics.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelCatalogDiagnostics {
    /// Revision bundled with the running application.
    pub embedded_revision: String,
    /// Revision provided by the remote catalog, when available.
    pub remote_revision: Option<String>,
    /// Whether remote catalog access is enabled.
    pub remote_enabled: bool,
    /// Normalized cache availability status: `disabled`, `missing`, `fresh`, `stale`, `expired`
    /// or `corrupt`. Determined at startup; a successful refresh changes it to `fresh`.
    pub cache_state: String,
    /// Age in seconds of the cached catalog as of startup, when known. A successful refresh resets
    /// it to zero; it does not otherwise advance.
    pub cache_age_seconds: Option<u64>,
    /// Whether a refresh is currently running.
    pub refresh_in_progress: bool,
    /// Most recent refresh attempt as Unix epoch milliseconds.
    pub last_refresh_attempt_ms: Option<u64>,
    /// Most recent successful refresh as Unix epoch milliseconds.
    pub last_refresh_success_ms: Option<u64>,
    /// Public, secret-safe failure message from the most recent refresh.
    pub last_refresh_error: Option<String>,
}

/// Catalog schema version emitted by this crate.
pub const SCHEMA_VERSION: &str = "3.0.0";

/// Complete model catalog document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogDocument {
    /// Semantic schema version for this document.
    pub schema_version: String,
    /// Catalog revision, normally a hash of the names and contents of the provider files.
    pub catalog_revision: String,
    /// Generation timestamp, encoded as RFC 3339 text. `1970-01-01T00:00:00Z` means that the
    /// generator was given no time.
    pub generated_at: String,
    /// Providers keyed by stable provider id.
    #[serde(default)]
    pub providers: BTreeMap<String, ProviderCatalog>,
}

impl CatalogDocument {
    /// Construct an empty catalog document.
    #[must_use]
    pub fn empty(catalog_revision: impl Into<String>, generated_at: impl Into<String>) -> Self {
        Self {
            schema_version: SCHEMA_VERSION.to_string(),
            catalog_revision: catalog_revision.into(),
            generated_at: generated_at.into(),
            providers: BTreeMap::new(),
        }
    }
}

/// Catalog data for a single provider.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderCatalog {
    /// Stable provider id, for example `openai` or `bedrock`.
    pub provider_id: String,
    /// Human-readable provider name.
    pub display_name: String,
    /// Provider integration/API kind.
    pub kind: CatalogProviderKind,
    /// Provider homepage or documentation URL.
    #[serde(default)]
    pub website_url: Option<String>,
    /// Default interactive model id.
    #[serde(default)]
    pub default_model_id: Option<String>,
    /// Default Codex/subscription model id.
    #[serde(default)]
    pub default_codex_model_id: Option<String>,
    /// Fallback model ids in preference order, considered when choosing a recommended model.
    /// Remote catalog overlays append ids to the bundled list.
    #[serde(default)]
    pub fallback_model_ids: Vec<String>,
    /// Provider-wide default metadata. Catalog enrichment currently applies only
    /// `max_image_input_base64_bytes`, to discovered models that still lack that limit.
    #[serde(default)]
    pub defaults: Option<ModelCatalogDefaults>,
    /// Provider error-handling metadata.
    #[serde(default)]
    pub error_handling: ProviderErrorHandlingMetadata,
    /// Models keyed by provider-native model id.
    #[serde(default)]
    pub models: BTreeMap<String, ModelCatalogEntry>,
}

/// Provider error-handling metadata.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderErrorHandlingMetadata {
    /// Provider-declared recoverable error patterns.
    #[serde(default)]
    pub recoverable_error_patterns: Vec<RecoverableErrorPattern>,
}

/// Provider-declared recoverable error pattern.
///
/// All set `scope` and `match` fields must match. A pattern with a blank `id`, no scope field or no
/// match condition is ignored.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecoverableErrorPattern {
    /// Stable pattern identifier.
    pub id: String,
    /// Whether this pattern is enabled by default.
    #[serde(default)]
    pub enabled_by_default: bool,
    /// Provider/model scope for this pattern.
    #[serde(default)]
    pub scope: RecoverableErrorPatternScope,
    /// Error match conditions.
    #[serde(default)]
    pub r#match: RecoverableErrorPatternMatch,
}

/// Provider/model scope for a recoverable error pattern.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecoverableErrorPatternScope {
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
}

/// Error match conditions for a recoverable error pattern.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecoverableErrorPatternMatch {
    /// Provider error category to match, in `snake_case` such as `rate_limit`. An unrecognized
    /// name is ignored, which drops this condition.
    #[serde(default)]
    pub category: Option<String>,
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

/// Provider-wide default model metadata.
///
/// Catalog enrichment currently applies only `max_image_input_base64_bytes`, to any discovered
/// model that still lacks that limit, whether or not it has a catalog entry.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelCatalogDefaults {
    /// Default context window in tokens.
    #[serde(default)]
    pub context_window: Option<u32>,
    /// Default maximum output tokens.
    #[serde(default)]
    pub max_output_tokens: Option<u32>,
    /// Default maximum base64-encoded bytes for one image input.
    #[serde(default)]
    pub max_image_input_base64_bytes: Option<u64>,
    /// Default capability metadata.
    #[serde(default)]
    pub capabilities: CatalogCapabilities,
    /// Default reasoning-specific metadata.
    #[serde(default)]
    pub reasoning: Option<CatalogReasoning>,
}

/// Provider integration/API kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CatalogProviderKind {
    /// Provider uses an OpenAI-compatible API shape.
    OpenAiCompatible,
    /// Amazon Bedrock provider.
    Bedrock,
    /// Anthropic-native provider.
    Anthropic,
    /// Google-native provider.
    Google,
    /// OpenRouter-compatible aggregation provider.
    OpenRouter,
    /// Another provider kind.
    Other,
}

/// Catalog entry for one model.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelCatalogEntry {
    /// Provider-native model id.
    pub model_id: String,
    /// Human-readable model name.
    pub display_name: String,
    /// Supported aliases; exact model ids, prefix patterns (`prefix*`) or substring patterns
    /// (`*text*`).
    #[serde(default)]
    pub aliases: BTreeSet<String>,
    /// Provider/public availability status.
    pub status: CatalogModelStatus,
    /// Bcode support status for this model.
    #[serde(default)]
    pub bcode_support: BcodeSupportStatus,
    /// Model context window in tokens.
    #[serde(default)]
    pub context_window: Option<u32>,
    /// Maximum output tokens.
    #[serde(default)]
    pub max_output_tokens: Option<u32>,
    /// Maximum base64-encoded bytes for one image input.
    #[serde(default)]
    pub max_image_input_base64_bytes: Option<u64>,
    /// Provider-specific model family name.
    #[serde(default)]
    pub family: Option<String>,
    /// Provider-specific model kind/classification.
    #[serde(default)]
    pub provider_model_kind: Option<String>,
    /// Replacement model id, when this model is deprecated.
    #[serde(default)]
    pub replaced_by: Option<String>,
    /// Human notes for this model.
    #[serde(default)]
    pub notes: Option<String>,
    /// Public documentation URL for this model.
    #[serde(default)]
    pub documentation_url: Option<String>,
    /// Pricing metadata.
    #[serde(default)]
    pub pricing: Option<CatalogPricing>,
    /// Capability metadata.
    #[serde(default)]
    pub capabilities: CatalogCapabilities,
    /// Reasoning-specific metadata.
    #[serde(default)]
    pub reasoning: Option<CatalogReasoning>,
    /// Provider API surface required to invoke this model.
    ///
    /// Some providers serve newer models only through particular surfaces. Catalog enrichment
    /// records the surface on the resolved model so requests can be routed to it; declaring one
    /// does not by itself mark the model unsupported.
    #[serde(default)]
    pub api_surface: Option<CatalogApiSurface>,
    /// Provider-native extended-thinking control shape, when reasoning is supported.
    #[serde(default)]
    pub thinking_mode: Option<CatalogThinkingMode>,
    /// Compatibility targets this model is objectively known to support.
    ///
    /// Deprecated for newly-authored catalog data. Use [`Self::deployments`] when operational
    /// metadata differs by serving target.
    #[serde(default)]
    pub supported_by: BTreeSet<ModelSupportTarget>,
    /// Explicit serving targets removed by trusted definitive surface evidence.
    /// This does not change support on other deployments or global model status.
    #[serde(default)]
    pub unsupported_by: BTreeSet<ModelSupportTarget>,
    /// Serving deployments with target-specific operational metadata.
    #[serde(default)]
    pub deployments: Vec<ModelDeployment>,
    /// Live provider metadata overlaid from generated snapshots. A remote catalog overlay also sets
    /// this, so its presence alone does not mean that the provider listed the model.
    #[serde(default)]
    pub live: Option<LiveModelMetadata>,
    /// Metadata source/verification data.
    #[serde(default)]
    pub source: CatalogSourceMetadata,
}

/// Operational metadata for one concrete model serving deployment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelDeployment {
    /// Provider/authentication/API-surface identity for this deployment.
    #[serde(flatten)]
    pub target: ModelSupportTarget,
    /// Effective input context window exposed by this deployment.
    #[serde(default)]
    pub context_window: Option<u32>,
    /// Maximum output tokens exposed by this deployment.
    #[serde(default)]
    pub max_output_tokens: Option<u32>,
    /// Deployment-specific capabilities, applied on top of the model-level ones. A `false` boolean
    /// flag does not remove a model-level capability.
    #[serde(default)]
    pub capabilities: CatalogCapabilities,
    /// Deployment-specific reasoning metadata.
    #[serde(default)]
    pub reasoning: Option<CatalogReasoning>,
    /// Deployment-specific pricing metadata.
    #[serde(default)]
    pub pricing: Option<CatalogPricing>,
    /// Field of assistant messages in which this deployment takes its own reasoning back.
    ///
    /// Absent means that reasoning must not be sent back. It applies to Chat Completions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_replay: Option<CatalogReasoningField>,
}

/// Field of a Chat Completions assistant message that carries reasoning.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CatalogReasoningField {
    /// `reasoning_content`, as `DeepSeek` and most compatible servers name it.
    ReasoningContent,
    /// `reasoning`, as vLLM and `OpenRouter` name it.
    Reasoning,
}

/// Objective compatibility target for a model.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ModelSupportTarget {
    /// Provider domain, for example `openai`, `openrouter`, or `bedrock`.
    pub provider: String,
    /// Authentication mode required for this target, for example `api_key` or
    /// `chatgpt_subscription`.
    pub auth_mode: String,
    /// Provider API surface, for example `responses_api`, `chat_completions`, or
    /// `chatgpt_codex`.
    pub api_surface: String,
    /// Optional integration/runtime qualifier, for example `bcode` or `provider_native`.
    #[serde(default)]
    pub integration: Option<String>,
}

impl ModelSupportTarget {
    /// Construct a support target.
    #[must_use]
    pub fn new(
        provider: impl Into<String>,
        auth_mode: impl Into<String>,
        api_surface: impl Into<String>,
        integration: Option<impl Into<String>>,
    ) -> Self {
        Self {
            provider: provider.into(),
            auth_mode: auth_mode.into(),
            api_surface: api_surface.into(),
            integration: integration.map(Into::into),
        }
    }

    /// Return true when this target is compatible with the requested active target.
    ///
    /// The check is directional, with `self` as the declared target: provider, authentication mode
    /// and API surface must be equal, and an absent or `provider_native` integration on `self`
    /// accepts any requested integration.
    #[must_use]
    pub fn matches(&self, target: &Self) -> bool {
        self.provider == target.provider
            && self.auth_mode == target.auth_mode
            && self.api_surface == target.api_surface
            && (self.integration == target.integration
                || self.integration.is_none()
                || self.integration.as_deref() == Some("provider_native"))
    }
}

/// Provider/public status for a catalog model.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CatalogModelStatus {
    /// Generally available/stable.
    Stable,
    /// Preview/beta/experimental.
    Preview,
    /// Deprecated but still possibly callable.
    Deprecated,
    /// Unavailable or removed.
    Unavailable,
    /// Status is not known.
    Unknown,
}

/// Bcode support status for a catalog model.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BcodeSupportStatus {
    /// Bcode support is known and expected to work.
    Supported,
    /// Some Bcode features may not work.
    PartiallySupported,
    /// Bcode does not currently support this model.
    Unsupported,
    /// Support status has not been verified.
    #[default]
    Unknown,
}

/// Token pricing metadata.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogPricing {
    /// ISO 4217 currency code.
    pub currency: String,
    /// Unit the price applies to.
    pub unit: CatalogPricingUnit,
    /// Input token price in currency micros.
    #[serde(default)]
    pub input_micros: Option<u64>,
    /// Cached input token price in currency micros.
    #[serde(default)]
    pub cached_input_micros: Option<u64>,
    /// Cache write token price in currency micros.
    #[serde(default)]
    pub cache_write_input_micros: Option<u64>,
    /// Output token price in currency micros.
    #[serde(default)]
    pub output_micros: Option<u64>,
    /// Request-input threshold separating short and long context rules.
    ///
    /// Informational: cost estimates use each rule's own request-size bounds.
    #[serde(default)]
    pub context_threshold_tokens: Option<u64>,
    /// Stable source revision for this normalized price set.
    #[serde(default)]
    pub revision: Option<String>,
    /// Conditional pricing rules. Empty means the flat fields above are authoritative. Otherwise
    /// each billed usage must match exactly one rule, or there is no cost estimate.
    #[serde(default)]
    pub rules: Vec<CatalogPricingRule>,
}

/// One conditional token-pricing rule owned by the model catalog.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct CatalogPricingRule {
    /// Billed token category.
    pub bucket: CatalogPricingBucket,
    /// Optional modality restriction.
    #[serde(default)]
    pub modality: Option<CatalogTokenModality>,
    /// Optional effective service tier.
    #[serde(default)]
    pub service_tier: Option<String>,
    /// Optional invocation class.
    #[serde(default)]
    pub invocation_class: Option<CatalogInvocationClass>,
    /// Optional cache retention in seconds.
    #[serde(default)]
    pub cache_ttl_seconds: Option<u64>,
    /// Inclusive minimum complete request input size.
    #[serde(default)]
    pub min_request_input_tokens: Option<u64>,
    /// Inclusive maximum complete request input size.
    #[serde(default)]
    pub max_request_input_tokens: Option<u64>,
    /// Optional deployment/billing scope.
    #[serde(default)]
    pub billing_scope: Option<String>,
    /// Price in currency micros per configured pricing unit.
    pub price_micros: u64,
}

/// Catalog token-pricing category.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CatalogPricingBucket {
    /// Input tokens neither read from nor written to the prompt cache.
    Input,
    CacheReadInput,
    CacheWriteInput,
    Output,
}

/// Catalog token modality.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CatalogTokenModality {
    Text,
    Image,
    Audio,
    Video,
}

/// Catalog invocation class.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CatalogInvocationClass {
    OnDemand,
    Batch,
}

/// Pricing unit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CatalogPricingUnit {
    /// Price is per one million tokens.
    PerMillionTokens,
}

/// Model capability flags.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[allow(clippy::struct_excessive_bools)]
pub struct CatalogCapabilities {
    /// Accepts text input.
    #[serde(default)]
    pub text_input: bool,
    /// Accepts image input.
    #[serde(default)]
    pub image_input: bool,
    /// Produces text output.
    #[serde(default)]
    pub text_output: bool,
    /// Supports tool/function calling.
    #[serde(default)]
    pub tool_use: bool,
    /// Supports multiple independent tool calls in one model response.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parallel_tool_calls: Option<bool>,
    /// Supports requiring some tool call (`tool_choice = required` / `any`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub required_tool_choice: Option<bool>,
    /// Supports requiring one named tool.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub named_tool_choice: Option<bool>,
    /// Accepts strict tool schemas (`strict: true` function definitions).
    ///
    /// When unset, `tool_use` implies strict support. Set `false` for models whose serving route
    /// accepts tools but rejects strict schema semantics.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub strict_tool_schemas: Option<bool>,
    /// Supports structured output controls.
    #[serde(default)]
    pub structured_outputs: bool,
    /// Supports reasoning controls or reasoning models.
    #[serde(default)]
    pub reasoning: bool,
    /// Supports prompt/cache discounts or cache controls.
    #[serde(default)]
    pub prompt_cache: bool,
    /// Supports developer-selected explicit cache breakpoints.
    #[serde(default)]
    pub explicit_prompt_cache: bool,
    /// Supported prompt-cache TTL values in seconds.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub prompt_cache_ttl_seconds: BTreeSet<u64>,
    /// Minimum stable prefix length, in tokens, before the provider caches a prefix.
    ///
    /// Shorter prefixes are accepted by the provider but never written to or read from its
    /// prompt cache, so hosts should not spend cache breakpoints on them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_cache_min_prefix_tokens: Option<u64>,
    /// Supports native provider web search.
    #[serde(default)]
    pub native_web_search: bool,
}

/// Provider API surface required to invoke a model.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CatalogApiSurface {
    /// Amazon Bedrock `Converse` / `ConverseStream` API.
    Converse,
    /// Amazon Bedrock `InvokeModel` API.
    InvokeModel,
    /// Anthropic Messages API surface (`/anthropic/v1/messages`, "bedrock-mantle").
    Messages,
    /// `OpenAI` Responses API surface (for example `/openai/v1/responses`, "bedrock-mantle").
    Responses,
}

/// Provider-native extended-thinking control shape.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CatalogThinkingMode {
    /// Explicit token budget (`thinking.type = "enabled"`, `budget_tokens = N`).
    Budget,
    /// Adaptive thinking (`thinking.type = "adaptive"`); budget is not accepted.
    Adaptive,
}

/// Reasoning-specific metadata.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogReasoning {
    /// Supported effort values.
    #[serde(default)]
    pub effort_values: BTreeSet<String>,
    /// Default effort value.
    #[serde(default)]
    pub default_effort: Option<String>,
    /// Supported summary values.
    #[serde(default)]
    pub summary_values: BTreeSet<String>,
    /// Default summary value.
    #[serde(default)]
    pub default_summary: Option<String>,
    /// Raw provider reasoning text can be requested.
    #[serde(default)]
    pub raw_reasoning_supported: bool,
}

/// Source and verification metadata for a catalog model.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogSourceMetadata {
    /// Pricing source identifier or URL.
    #[serde(default)]
    pub pricing: Option<String>,
    /// Metadata source identifier or URL.
    #[serde(default)]
    pub metadata: Option<String>,
    /// Verification timestamp, encoded as RFC 3339 text.
    #[serde(default)]
    pub last_verified_at: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deployment_round_trip_preserves_target_specific_limits() {
        let deployment = ModelDeployment {
            target: ModelSupportTarget::new(
                "openai",
                "chatgpt_subscription",
                "chatgpt_codex",
                Some("bcode"),
            ),
            context_window: Some(372_000),
            max_output_tokens: Some(128_000),
            capabilities: CatalogCapabilities::default(),
            reasoning: None,
            pricing: None,
            reasoning_replay: None,
        };

        let value = serde_json::to_value(&deployment).expect("serialize deployment");
        let decoded: ModelDeployment =
            serde_json::from_value(value).expect("deserialize deployment");
        assert_eq!(decoded, deployment);
    }

    #[test]
    fn generic_integration_target_matches_specific_runtime_integration() {
        let generic = ModelSupportTarget::new("openai", "api_key", "responses_api", None::<String>);
        let runtime = ModelSupportTarget::new("openai", "api_key", "responses_api", Some("bcode"));

        assert!(generic.matches(&runtime));
    }

    #[test]
    fn api_surface_round_trips_every_known_wire_value() {
        for (surface, wire) in [
            (CatalogApiSurface::Converse, "converse"),
            (CatalogApiSurface::InvokeModel, "invoke_model"),
            (CatalogApiSurface::Messages, "messages"),
            (CatalogApiSurface::Responses, "responses"),
        ] {
            let encoded = serde_json::to_value(surface).expect("serialize api surface");
            assert_eq!(encoded, serde_json::Value::String(wire.to_string()));
            let decoded: CatalogApiSurface =
                serde_json::from_value(encoded).expect("deserialize api surface");
            assert_eq!(decoded, surface);
        }
    }

    #[test]
    fn unknown_api_surface_is_rejected_rather_than_coerced() {
        // Unknown future surfaces must fail closed instead of silently decoding as a known
        // older variant.
        let error = serde_json::from_value::<CatalogApiSurface>(serde_json::Value::String(
            "some_future_surface".to_string(),
        ))
        .expect_err("unknown api surface must be rejected");
        assert!(
            error.to_string().contains("unknown variant"),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn different_api_surfaces_do_not_match() {
        let responses =
            ModelSupportTarget::new("openai", "api_key", "responses_api", Some("bcode"));
        let codex = ModelSupportTarget::new(
            "openai",
            "chatgpt_subscription",
            "chatgpt_codex",
            Some("bcode"),
        );

        assert!(!responses.matches(&codex));
    }
}

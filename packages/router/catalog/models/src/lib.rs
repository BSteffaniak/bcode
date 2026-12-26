#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Serde-compatible model metadata types for brouter: fallback catalog data,
//! override modes, and metadata provenance.

use serde::{Deserialize, Serialize};

/// Source type for model metadata.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MetadataSource {
    /// A model's `metadata_overrides` value applied in `force` mode.
    UserForcedOverride,
    /// Reported by the provider's API.
    ProviderApi,
    /// Provider metadata served from a cache. brouter does not currently assign
    /// this source.
    ProviderCache,
    /// A model's `metadata_overrides` value applied in `fallback` mode.
    UserVerifiedFallback,
    /// The fallback catalog embedded in brouter.
    BrouterFallbackCatalog,
    /// The user's configuration, outside `metadata_overrides`.
    UserConfig,
    /// No source supplied or recorded.
    Unknown,
}

/// User override behavior for configured model metadata.
///
/// Each value is resolved on its own, so one price can be overridden without the other.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MetadataOverrideMode {
    /// Override values take precedence over live provider metadata, the model's
    /// configuration, and the fallback catalog.
    Force,
    /// Override values apply only where neither live provider metadata nor the
    /// model's configuration supplies one; they precede the fallback catalog.
    #[default]
    Fallback,
    /// Override values are not applied to the resolved metadata. No comparison
    /// against other sources is currently performed.
    Validate,
}

impl MetadataOverrideMode {
    /// Parses an override mode from configuration.
    ///
    /// Matching is case-sensitive, and any value other than `"force"` or
    /// `"validate"` yields [`Self::Fallback`].
    #[must_use]
    pub fn from_name(value: &str) -> Self {
        match value {
            "force" => Self::Force,
            "validate" => Self::Validate,
            _ => Self::Fallback,
        }
    }
}

/// Provenance for one resolved metadata field.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MetadataProvenance {
    pub source: MetadataSource,
    /// Name or identifier of the specific source, such as a documentation title.
    pub source_label: Option<String>,
    pub source_url: Option<String>,
    /// The user's stated reason for a metadata override. `OpenAI` Codex usage
    /// data instead records where in the provider's response it was found.
    pub reason: Option<String>,
    /// When the value was verified or fetched, in Unix milliseconds.
    pub verified_at_ms: Option<u64>,
}

impl MetadataProvenance {
    /// Creates field provenance for a metadata source.
    #[must_use]
    pub const fn new(source: MetadataSource) -> Self {
        Self {
            source,
            source_label: None,
            source_url: None,
            reason: None,
            verified_at_ms: None,
        }
    }
}

impl Default for MetadataProvenance {
    fn default() -> Self {
        Self::new(MetadataSource::Unknown)
    }
}

/// Resolved metadata and provenance attached to a routeable model.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedModelMetadata {
    /// Provenance of the model's context window, not the size itself.
    pub context_window: MetadataProvenance,
    /// The output token limit itself, or `None` if no source supplied one.
    pub max_output_tokens: Option<u32>,
    pub max_output_tokens_source: MetadataProvenance,
    /// Provenance shared by the input and output costs.
    pub cost: MetadataProvenance,
    /// Whether both prices are known and valid. A price that is not counts as 0 in
    /// cost estimates, so the model only seems to be free.
    #[serde(default)]
    pub has_known_price: bool,
    /// Provenance of the model's capability list, not the list itself.
    pub capabilities: MetadataProvenance,
}

/// Curated fallback metadata for one provider model.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CatalogModelMetadata {
    /// Provider kind this entry applies to: `open-ai-compatible`, `anthropic`,
    /// or `openai-codex`.
    pub provider_kind: String,
    /// Vendor grouping within the provider kind, such as `openai` or
    /// `anthropic`, used together with the kind to match configured providers.
    ///
    /// Routing setup uses `anthropic` for Anthropic providers, `openai` for
    /// Codex providers and for OpenAI-compatible ones whose base URL contains
    /// `openai.com`, and otherwise the provider ID.
    pub provider_family: String,
    /// Model name as the provider knows it, matched exactly.
    pub upstream_model: String,
    /// Context window in tokens. Without it, the entry is not added as a
    /// routeable model of its own.
    pub context_window: Option<u32>,
    pub max_output_tokens: Option<u32>,
    /// Price per million input tokens. `None` is an unknown price, which counts as zero in
    /// cost estimates; see [`ResolvedModelMetadata::has_known_price`].
    pub input_cost_per_million: Option<f64>,
    /// Price per million output tokens, resolved apart from the input price. `None` has the
    /// same meaning as there.
    pub output_cost_per_million: Option<f64>,
    /// Capability names; unrecognized names are ignored during routing setup.
    pub capabilities: Vec<String>,
    /// Name of the source of this entry, carried into its provenance.
    pub source_label: String,
    pub source_url: Option<String>,
    /// When this entry was verified, in Unix milliseconds.
    pub verified_at_ms: Option<u64>,
}

/// Top-level fallback catalog data file.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CatalogFile {
    #[serde(default)]
    pub models: Vec<CatalogModelMetadata>,
}

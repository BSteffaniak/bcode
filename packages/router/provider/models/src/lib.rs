#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Provider and model metadata types for brouter.

use std::collections::BTreeMap;

use brouter_catalog_models::ResolvedModelMetadata;
use serde::{Deserialize, Serialize};

/// Stable identifier for a configured provider.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ProviderId(String);

impl ProviderId {
    /// Creates a provider identifier.
    #[must_use]
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// Returns the provider identifier as a string slice.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl From<String> for ProviderId {
    fn from(value: String) -> Self {
        Self::new(value)
    }
}

impl From<&str> for ProviderId {
    fn from(value: &str) -> Self {
        Self::new(value)
    }
}

impl std::fmt::Display for ProviderId {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// Stable identifier for a routeable model, whether configured, aliased,
/// discovered, or a virtual variant.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ModelId(String);

impl ModelId {
    /// Creates a model identifier.
    #[must_use]
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// Returns the model identifier as a string slice.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl From<String> for ModelId {
    fn from(value: String) -> Self {
        Self::new(value)
    }
}

impl From<&str> for ModelId {
    fn from(value: &str) -> Self {
        Self::new(value)
    }
}

impl std::fmt::Display for ModelId {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// Capabilities a model may provide.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelCapability {
    Chat,
    Code,
    /// JSON output, required when a request sets a response format.
    Json,
    Tools,
    Vision,
    /// Runs locally, as the local-only routing objective requires.
    Local,
    Reasoning,
    Embeddings,
}

impl std::str::FromStr for ModelCapability {
    type Err = ParseModelCapabilityError;

    /// Parses the `snake_case` name of a capability, such as `chat`.
    ///
    /// # Errors
    ///
    /// Returns [`ParseModelCapabilityError`] when `value` is not exactly one of
    /// those names; matching is case-sensitive.
    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "chat" => Ok(Self::Chat),
            "code" => Ok(Self::Code),
            "json" => Ok(Self::Json),
            "tools" => Ok(Self::Tools),
            "vision" => Ok(Self::Vision),
            "local" => Ok(Self::Local),
            "reasoning" => Ok(Self::Reasoning),
            "embeddings" => Ok(Self::Embeddings),
            _ => Err(ParseModelCapabilityError),
        }
    }
}

/// Error returned when parsing a model capability fails.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParseModelCapabilityError;

impl std::fmt::Display for ParseModelCapabilityError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("unknown model capability")
    }
}

impl std::error::Error for ParseModelCapabilityError {}

/// Routeable model metadata used by router candidate selection.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RouteableModel {
    pub id: ModelId,
    pub provider: ProviderId,
    /// Model name sent to the provider, which may differ from `id`.
    pub upstream_model: String,
    /// Context window in tokens. The router excludes the model when a request
    /// needs more than this.
    pub context_window: u32,
    /// Price in US dollars per million input tokens, used to estimate request
    /// cost. The router counts a negative price as zero. An unknown price is
    /// zero too; see [`ResolvedModelMetadata::has_known_price`].
    pub input_cost_per_million: f64,
    /// Price in US dollars per million output tokens, used to estimate request
    /// cost. The router counts a negative price as zero. An unknown price is
    /// zero too; see [`ResolvedModelMetadata::has_known_price`].
    pub output_cost_per_million: f64,
    /// Relative quality score used in ranking; higher is better.
    pub quality: u8,
    pub capabilities: Vec<ModelCapability>,
    /// Key-value pairs that routing selectors and preferences match on, and
    /// that provider attribute mappings can turn into request fields.
    pub attributes: BTreeMap<String, String>,
    /// Labels for showing alongside the model in routing output.
    pub display_badges: Vec<String>,
    /// Highest estimated cost in US dollars of one chat request to this model,
    /// or `None` for no limit. It is the lowest of the limits that apply, and
    /// also set for aliases and virtual variants.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_estimated_cost: Option<f64>,
    /// Provenance of the context window, cost, and capabilities, plus the
    /// maximum output tokens and its provenance.
    pub metadata: ResolvedModelMetadata,
}

impl RouteableModel {
    /// Returns true when the model declares the requested capability.
    #[must_use]
    pub fn has_capability(&self, capability: ModelCapability) -> bool {
        self.capabilities.contains(&capability)
    }
}

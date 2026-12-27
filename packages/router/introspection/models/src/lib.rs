#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Generic live provider catalog/account introspection models for brouter.

use std::collections::BTreeMap;

use brouter_catalog_models::MetadataProvenance;
use brouter_provider_models::{ModelCapability, ModelId, ProviderId};
use serde::{Deserialize, Serialize};

/// Generic introspection request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct IntrospectionRequest {
    /// Asks for the model catalog. The `OpenAI` Codex adapter never returns one.
    pub include_catalog: bool,
    /// Asks for account state. Among the built-in adapters, only the
    /// `OpenRouter`-compatible and `OpenAI` Codex ones can return it.
    pub include_account: bool,
    /// Asks for usage limits. Among the built-in adapters, only `OpenAI` Codex
    /// reads this: it fetches account state if this or `include_account` is set.
    pub include_limits: bool,
}

impl Default for IntrospectionRequest {
    fn default() -> Self {
        Self {
            include_catalog: true,
            include_account: true,
            include_limits: true,
        }
    }
}

/// Generic provider introspection snapshot.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IntrospectionSnapshot {
    pub provider: ProviderId,
    /// Unix time in milliseconds at which the snapshot was built.
    pub fetched_at_ms: u64,
    pub source: SnapshotSource,
    /// `None` if no model catalog was requested or the adapter provides none.
    pub catalog: Option<ModelCatalogSnapshot>,
    /// `None` if there is no account state, for example because it was not
    /// requested, is unsupported, or could not be read.
    pub account: Option<AccountSnapshot>,
    pub warnings: Vec<IntrospectionWarning>,
}

/// Snapshot source metadata.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotSource {
    pub kind: SnapshotSourceKind,
    /// Provider URL or API base associated with the data, if any.
    ///
    /// It must not contain credentials, as snapshots are cached and shown.
    pub endpoint: Option<String>,
    /// Optional name that further identifies the source.
    pub label: Option<String>,
}

impl SnapshotSource {
    /// Creates a provider API source.
    #[must_use]
    pub fn provider_api(endpoint: impl Into<String>) -> Self {
        Self {
            kind: SnapshotSourceKind::ProviderApi,
            endpoint: Some(endpoint.into()),
            label: None,
        }
    }
}

/// Source kind for a snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SnapshotSourceKind {
    ProviderApi,
    /// Reused from the introspection cache.
    Cache,
    /// Assembled locally by brouter, for example from configured resource pools.
    Runtime,
    Unknown,
}

/// Non-fatal introspection warning.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IntrospectionWarning {
    /// Short machine-readable identifier, such as `cache_fallback`.
    pub code: String,
    pub message: String,
}

impl IntrospectionWarning {
    /// Creates an introspection warning.
    #[must_use]
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
        }
    }
}

/// Generic model catalog snapshot.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ModelCatalogSnapshot {
    /// Catalog entries keyed by upstream model name.
    pub models: BTreeMap<String, CatalogModel>,
}

/// Generic catalog model entry.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CatalogModel {
    /// Name by which the provider knows the model.
    pub upstream_model: String,
    /// Other names for the model. Routing does not match on them.
    #[serde(default)]
    pub aliases: Vec<String>,
    pub fields: ModelMetadataFields,
    /// Capability data as reported by the provider, without interpretation. The
    /// built-in adapters leave it empty.
    #[serde(default)]
    pub raw_capabilities: BTreeMap<String, String>,
    /// Uninterpreted provider data about the model. The built-in adapters store
    /// every field of the provider's model object here, not only parameters.
    #[serde(default)]
    pub raw_parameters: BTreeMap<String, serde_json::Value>,
}

/// Generic model metadata fields.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ModelMetadataFields {
    /// Context window size in tokens. Some providers report 0 for a size they do
    /// not know.
    pub context_window: MetadataField<u32>,
    pub max_output_tokens: MetadataField<u32>,
    /// Price in US dollars per million input tokens.
    pub input_cost_per_million: MetadataField<f64>,
    /// Price in US dollars per million output tokens.
    pub output_cost_per_million: MetadataField<f64>,
    pub capabilities: MetadataField<Vec<ModelCapability>>,
    /// Names of the request parameters that the model accepts.
    pub supported_parameters: MetadataField<Vec<String>>,
}

/// Value plus field provenance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MetadataField<T> {
    /// `None` if unknown, even when `provenance` names a source.
    pub value: Option<T>,
    pub provenance: MetadataProvenance,
}

impl<T> MetadataField<T> {
    /// Creates an empty metadata field.
    #[must_use]
    pub fn empty() -> Self {
        Self {
            value: None,
            provenance: MetadataProvenance::default(),
        }
    }

    /// Creates a metadata field with a value and provenance.
    #[must_use]
    pub const fn new(value: T, provenance: MetadataProvenance) -> Self {
        Self {
            value: Some(value),
            provenance,
        }
    }
}

impl<T> Default for MetadataField<T> {
    fn default() -> Self {
        Self::empty()
    }
}

/// Generic account state snapshot.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct AccountSnapshot {
    /// Provider's identifier for the account or API key.
    pub account_id: Option<String>,
    pub status: AccountStatus,
    #[serde(default)]
    pub pools: Vec<ResourcePool>,
}

/// Account availability status.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccountStatus {
    Available,
    Exhausted,
    /// The provider refuses the account, so its models are excluded from routing.
    Disabled,
    #[default]
    Unknown,
}

/// Generic resource pool used for quota, credits, allowances, and rate limits.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ResourcePool {
    /// Pool identifier. A configured pool is merged with a fetched or cached
    /// pool of the same provider that has this identifier.
    pub id: String,
    /// Descriptive only; `applies_to` determines which models the pool affects.
    pub scope: ResourceScope,
    pub kind: ResourceKind,
    pub unit: ResourceUnit,
    /// Amount still available, measured in `unit`.
    pub remaining: Option<f64>,
    /// Size of the whole pool, measured in `unit`.
    pub total: Option<f64>,
    /// Amount already consumed, measured in `unit`.
    pub used: Option<f64>,
    /// Refill time as Unix time in milliseconds.
    pub refill_at_ms: Option<u64>,
    /// Reset time as Unix time in milliseconds.
    pub reset_at_ms: Option<u64>,
    /// Expiry time as Unix time in milliseconds. An expired pool no longer
    /// affects routing.
    pub expires_at_ms: Option<u64>,
    pub applies_to: ResourceSelector,
    pub provenance: MetadataProvenance,
}

impl ResourcePool {
    /// Returns whether the pool has expired at a Unix time in milliseconds.
    #[must_use]
    pub fn is_expired(&self, now_ms: u64) -> bool {
        self.expires_at_ms
            .is_some_and(|expires_at_ms| expires_at_ms <= now_ms)
    }

    /// Returns remaining / total, clamped to the range 0 to 1, when both values
    /// are known and total is positive.
    #[must_use]
    pub fn remaining_ratio(&self) -> Option<f64> {
        let remaining = self.remaining?;
        let total = self.total?;
        (total > 0.0).then_some((remaining / total).clamp(0.0, 1.0))
    }
}

/// Resource scope.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResourceScope {
    Provider,
    Account,
    Model,
    /// Limited to a routing attribute, such as a latency class.
    Attribute,
    #[default]
    Unknown,
}

/// Resource kind.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResourceKind {
    MonetaryCredit,
    SubscriptionAllowance,
    TokenBudget,
    RequestBudget,
    RateLimit,
    PriorityAllowance,
    #[default]
    Unknown,
}

/// Resource unit.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResourceUnit {
    Usd,
    Tokens,
    Requests,
    RequestsPerMinute,
    TokensPerMinute,
    Percent,
    #[default]
    Unknown,
}

/// Generic selector describing which candidates a resource applies to.
///
/// A candidate must satisfy every non-empty field; an empty field places no
/// restriction.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResourceSelector {
    /// The candidate's provider must be one of these.
    #[serde(default)]
    pub providers: Vec<ProviderId>,
    /// The candidate's upstream model name must be one of these.
    #[serde(default)]
    pub upstream_models: Vec<String>,
    /// The candidate's brouter model ID must be one of these. Aliases and virtual
    /// variants have IDs of their own.
    #[serde(default)]
    pub configured_models: Vec<ModelId>,
    /// Attributes that must all match. When matching against request controls,
    /// the server compares `reasoning_effort` with the selected value, and
    /// accepts `latency_class` or `service_tier` if either the model's latency
    /// class or the selected service tier matches.
    #[serde(default)]
    pub attributes: BTreeMap<String, String>,
    /// The candidate must have all of these.
    #[serde(default)]
    pub capabilities: Vec<ModelCapability>,
}

/// Generic dynamic policy effect produced from introspected state.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DynamicPolicyEffect {
    /// Removes matching models from routing. The server also downgrades
    /// expensive request controls if a remaining model matches with them, but not
    /// a reasoning effort that the client asked for.
    Exclude {
        selector: ResourceSelector,
        reason: String,
    },
    /// Lowers the routing score of matching models.
    Penalize {
        selector: ResourceSelector,
        /// Amount subtracted from the score.
        penalty: f64,
        reason: String,
    },
    /// Removes matching models that have the attribute `key` set to `value`.
    /// The server also downgrades a matching `latency_class` or
    /// `reasoning_effort` request control, but not an effort that the client
    /// asked for.
    DisableAttribute {
        selector: ResourceSelector,
        key: String,
        value: String,
        reason: String,
    },
}

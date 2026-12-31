#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Serde-compatible configuration models for brouter.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

/// Top-level brouter configuration.
///
/// Unknown keys are an error, here and in the nested tables.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct BrouterConfig {
    #[serde(default)]
    pub server: ServerConfig,
    #[serde(default)]
    pub router: RouterConfig,
    #[serde(default)]
    pub telemetry: TelemetryConfig,
    /// Upstream providers, keyed by provider id.
    #[serde(default)]
    pub providers: BTreeMap<String, ProviderConfig>,
    /// Routeable models, keyed by the model id that routing and selectors refer to.
    #[serde(default)]
    pub models: BTreeMap<String, ModelConfig>,
}

/// HTTP server configuration.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ServerConfig {
    /// IP address to listen on. Host names such as `localhost` are rejected at startup, and IPv6
    /// addresses need brackets.
    #[serde(default = "default_host")]
    pub host: String,
    #[serde(default = "default_port")]
    pub port: u16,
    /// Environment variable holding the API key that clients must present. When unset, the
    /// server does not authenticate requests.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key_env: Option<String>,
    /// Largest accepted JSON request body. `None` means unlimited; a configured `0` is read as
    /// `None`. Defaults to 64 MiB.
    #[serde(
        default = "default_max_request_body_bytes",
        deserialize_with = "deserialize_max_request_body_bytes"
    )]
    pub max_request_body_bytes: Option<usize>,
    /// Origins allowed by CORS; `*` allows any. Invalid entries are ignored with a warning.
    /// When empty, no CORS layer is added.
    #[serde(default)]
    pub cors_allowed_origins: Vec<String>,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            host: default_host(),
            port: default_port(),
            api_key_env: None,
            max_request_body_bytes: default_max_request_body_bytes(),
            cors_allowed_origins: Vec::new(),
        }
    }
}

impl ServerConfig {
    /// Returns the TCP bind address for the configured server.
    #[must_use]
    pub fn bind_address(&self) -> String {
        format!("{}:{}", self.host, self.port)
    }
}

fn default_host() -> String {
    "127.0.0.1".to_string()
}

const fn default_port() -> u16 {
    8080
}

#[allow(clippy::unnecessary_wraps)]
const fn default_max_request_body_bytes() -> Option<usize> {
    Some(67_108_864)
}

fn deserialize_max_request_body_bytes<'de, D>(deserializer: D) -> Result<Option<usize>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Option::<usize>::deserialize(deserializer).map(|limit| limit.filter(|limit| *limit != 0))
}

/// Router behavior configuration.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct RouterConfig {
    /// Objective used when no preference, profile or matched rule sets one: `cheapest`,
    /// `fastest`, `balanced` (the default), `strongest` or `local_only`. Validation rejects
    /// other names.
    #[serde(default = "default_objective")]
    pub default_objective: String,
    /// Profile applied when a request does not name one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_profile: Option<String>,
    /// Not currently read; it has no effect on response headers.
    #[serde(default)]
    pub debug_headers: bool,
    #[serde(default)]
    pub scoring: ScoringConfig,
    #[serde(default)]
    pub context: ContextConfig,
    #[serde(default)]
    pub context_reporting: ContextReportingConfig,
    #[serde(default)]
    pub streaming: StreamingConfig,
    #[serde(default)]
    pub metadata: MetadataConfig,
    #[serde(default)]
    pub dynamic_policy: DynamicPolicyConfig,
    /// Rules checked in order; every matching rule applies. If several set the same preferred or
    /// required attribute, the first one wins.
    #[serde(default)]
    pub rules: Vec<RouterRuleConfig>,
    /// Extra model ids, each mapped to the id of a configured model it duplicates.
    #[serde(default)]
    pub aliases: BTreeMap<String, String>,
    /// Named sets of model ids. A request whose model is `group:<name>`, or the bare name, is
    /// restricted to that set. An unknown `group:` name is an error for the client.
    #[serde(default)]
    pub groups: BTreeMap<String, Vec<String>>,
    /// Named profiles, added to the built-in `balanced`, `cheap`, `fast`, `strong`, `local` and
    /// `conserve_quota` profiles. An entry with a built-in name replaces it.
    #[serde(default)]
    pub profiles: BTreeMap<String, RouterProfileConfig>,
    #[serde(default)]
    pub classifier: Option<ClassifierConfig>,
    #[serde(default)]
    pub llm_judge: Option<LlmJudgeConfig>,
    /// Whether, without `llm_judge`, the cheapest chat model with known prices is used as judge
    /// when at least two chat models exist. It has the defaults of [`LlmJudgeConfig`], so it
    /// decides close cases. Off by default, as the judge gets the prompt.
    #[serde(default)]
    pub default_judge: bool,
    /// Consecutive failures after which a provider is skipped for a cooldown period.
    #[serde(default = "default_provider_failure_threshold")]
    pub provider_failure_threshold: u32,
    /// Length of that cooldown period, and of the one in which a provider is not asked to judge
    /// after a judge there failed.
    #[serde(default = "default_provider_cooldown_ms")]
    pub provider_cooldown_ms: u64,
    /// Highest estimated cost allowed for one chat completion attempt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_estimated_cost: Option<f64>,
    /// Highest cumulative estimated cost for the chat completions of a session; not applied to
    /// requests without a session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_session_estimated_cost: Option<f64>,
}

impl Default for RouterConfig {
    fn default() -> Self {
        Self {
            default_objective: default_objective(),
            default_profile: None,
            debug_headers: false,
            scoring: ScoringConfig::default(),
            context: ContextConfig::default(),
            context_reporting: ContextReportingConfig::default(),
            streaming: StreamingConfig::default(),
            metadata: MetadataConfig::default(),
            dynamic_policy: DynamicPolicyConfig::default(),
            rules: Vec::new(),
            aliases: BTreeMap::new(),
            groups: BTreeMap::new(),
            profiles: BTreeMap::new(),
            classifier: None,
            llm_judge: None,
            default_judge: false,
            provider_failure_threshold: default_provider_failure_threshold(),
            provider_cooldown_ms: default_provider_cooldown_ms(),
            max_estimated_cost: None,
            max_session_estimated_cost: None,
        }
    }
}

fn default_objective() -> String {
    "balanced".to_string()
}

const fn default_provider_failure_threshold() -> u32 {
    3
}

const fn default_provider_cooldown_ms() -> u64 {
    30_000
}

/// Context reporting behavior for client-visible responses.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ContextReportingConfig {
    #[serde(default)]
    pub mode: ContextReportingMode,
}

impl Default for ContextReportingConfig {
    fn default() -> Self {
        Self {
            mode: ContextReportingMode::Headers,
        }
    }
}

/// Client-visible context reporting mode.
///
/// In every mode, the server completes a response `usage` that lacks counts, but keeps the counts
/// the provider reported.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ContextReportingMode {
    /// Preserve provider-compatible bodies/streams and omit brouter context headers.
    Compat,
    /// Preserve provider-compatible bodies/streams and emit brouter context headers.
    #[default]
    Headers,
    /// Preserve provider-compatible bodies/streams and emit brouter context headers.
    /// Reserved for future protocol-safe metadata envelopes.
    Envelope,
    /// Emit brouter context headers. Reserved for future opt-in usage rewriting.
    RewriteUsage,
}

impl ContextReportingMode {
    /// Returns true when brouter context headers should be emitted.
    #[must_use]
    pub const fn emits_headers(self) -> bool {
        matches!(self, Self::Headers | Self::Envelope | Self::RewriteUsage)
    }
}

/// Streaming response behavior configuration.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct StreamingConfig {
    /// Whether successful response streams are inspected for token usage. A stream that reports
    /// none gets an estimated usage chunk before its `[DONE]`.
    #[serde(default = "default_streaming_context_usage_observer")]
    pub context_usage_observer: bool,
    /// Not currently read. OpenAI-compatible streaming requests ask for usage unless the client
    /// sends `stream_options` or the provider omits that field.
    #[serde(default = "default_request_stream_usage")]
    pub request_usage: bool,
    /// Longest line of a stream that the usage observer reads. Longer ones are passed on unread.
    #[serde(default = "default_stream_usage_buffer_limit_bytes")]
    pub usage_buffer_limit_bytes: usize,
}

impl Default for StreamingConfig {
    fn default() -> Self {
        Self {
            context_usage_observer: default_streaming_context_usage_observer(),
            request_usage: default_request_stream_usage(),
            usage_buffer_limit_bytes: default_stream_usage_buffer_limit_bytes(),
        }
    }
}

const fn default_streaming_context_usage_observer() -> bool {
    true
}

const fn default_request_stream_usage() -> bool {
    true
}

const fn default_stream_usage_buffer_limit_bytes() -> usize {
    65_536
}

/// Router scoring overrides.
///
/// Unset weights keep the router's defaults.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ScoringConfig {
    /// Multiplier applied to model quality under every objective.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quality_weight: Option<f64>,
    /// Multiplier on estimated cost, subtracted under the `balanced` objective.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub balanced_cost_weight: Option<f64>,
    /// Multiplier on estimated cost, subtracted under the `cheapest` objective.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cheapest_cost_weight: Option<f64>,
    /// Added for local models under `fastest`; half of it is added under `local_only`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_bonus: Option<f64>,
    /// Additional quality multiplier under the `strongest` objective.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub strongest_quality_weight: Option<f64>,
    /// Added to every candidate for a first message needing medium or high reasoning.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_message_reasoning_bonus: Option<f64>,
    /// Added for code-capable models on coding and debugging prompts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code_bonus: Option<f64>,
    /// Added for reasoning-capable models on high-reasoning prompts. Half of it is also added per
    /// matched preferred capability, and a quarter per matched preferred attribute.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_bonus: Option<f64>,
    /// Penalty for a soft deny rule that sets none of its own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policy_penalty: Option<f64>,
}

/// Metadata introspection/cache configuration.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
#[allow(clippy::struct_excessive_bools)]
pub struct MetadataConfig {
    /// Not currently read.
    #[serde(default)]
    pub strict: bool,
    /// Age beyond which cached or in-memory introspection data counts as stale.
    #[serde(default = "default_metadata_max_age_ms")]
    pub max_age_ms: u64,
    /// Whether providers are introspected live at server startup. Otherwise only fresh cached
    /// data is used then.
    #[serde(default = "default_metadata_refresh_on_startup")]
    pub refresh_on_startup: bool,
    /// Period of the background refresh; `0` disables it.
    #[serde(default = "default_metadata_refresh_interval_ms")]
    pub refresh_interval_ms: u64,
    /// Whether stale data is refreshed before routing a request. This applies to every route,
    /// whatever its cost.
    #[serde(default = "default_refresh_before_expensive_route")]
    pub refresh_before_expensive_route: bool,
    /// Whether cached data older than `max_age_ms` may be used when live introspection fails.
    #[serde(default = "default_allow_stale_on_provider_error")]
    pub allow_stale_on_provider_error: bool,
    /// Whether models from the built-in catalog are added as candidates for configured
    /// providers. The catalog fills gaps in configured models' metadata either way.
    #[serde(default = "default_allow_fallback_catalog")]
    pub allow_fallback_catalog: bool,
    /// Introspection cache file; a leading `~/` is expanded. Configuration loading sets a
    /// default when a provider has introspection enabled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_path: Option<String>,
}

impl Default for MetadataConfig {
    fn default() -> Self {
        Self {
            strict: false,
            max_age_ms: default_metadata_max_age_ms(),
            refresh_on_startup: default_metadata_refresh_on_startup(),
            refresh_interval_ms: default_metadata_refresh_interval_ms(),
            refresh_before_expensive_route: default_refresh_before_expensive_route(),
            allow_stale_on_provider_error: default_allow_stale_on_provider_error(),
            allow_fallback_catalog: default_allow_fallback_catalog(),
            cache_path: None,
        }
    }
}

const fn default_metadata_max_age_ms() -> u64 {
    86_400_000
}

const fn default_metadata_refresh_on_startup() -> bool {
    true
}

const fn default_metadata_refresh_interval_ms() -> u64 {
    300_000
}

const fn default_refresh_before_expensive_route() -> bool {
    true
}

const fn default_allow_stale_on_provider_error() -> bool {
    true
}

const fn default_allow_fallback_catalog() -> bool {
    true
}

/// Dynamic account policy configuration.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct DynamicPolicyConfig {
    /// Remaining/total ratio of a resource pool at or below which the models it applies to are
    /// penalized.
    #[serde(default = "default_low_remaining_ratio")]
    pub low_remaining_ratio: f64,
    /// Ratio at or below which those models are excluded instead.
    #[serde(default = "default_critical_remaining_ratio")]
    pub critical_remaining_ratio: f64,
    /// Score penalty for a low pool.
    #[serde(default = "default_low_remaining_penalty")]
    pub low_remaining_penalty: f64,
    /// Whether all of a provider's models are excluded when its account status is exhausted.
    #[serde(default = "default_exclude_when_exhausted")]
    pub exclude_when_exhausted: bool,
    /// Attribute name and value pairs that are disabled while a pool is low. Configuration
    /// loading adds `latency_class = "priority"` and `reasoning_effort = "high"` for names not
    /// already present.
    #[serde(default)]
    pub disable_attributes_when_low: BTreeMap<String, String>,
}

impl Default for DynamicPolicyConfig {
    fn default() -> Self {
        Self {
            low_remaining_ratio: default_low_remaining_ratio(),
            critical_remaining_ratio: default_critical_remaining_ratio(),
            low_remaining_penalty: default_low_remaining_penalty(),
            exclude_when_exhausted: default_exclude_when_exhausted(),
            disable_attributes_when_low: BTreeMap::new(),
        }
    }
}

const fn default_low_remaining_ratio() -> f64 {
    0.25
}

const fn default_critical_remaining_ratio() -> f64 {
    0.05
}

const fn default_low_remaining_penalty() -> f64 {
    30.0
}

const fn default_exclude_when_exhausted() -> bool {
    true
}

/// Context safety configuration.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ContextConfig {
    /// Fraction added to a request's estimated input and output tokens before comparing with a
    /// model's context window.
    #[serde(default = "default_context_safety_margin_ratio")]
    pub safety_margin_ratio: f64,
    /// Whether a session's earlier context size is kept as the minimum required window.
    #[serde(default = "default_preserve_session_context_floor")]
    pub preserve_session_context_floor: bool,
    /// Turns that minimum off, even if `preserve_session_context_floor` is set.
    #[serde(default)]
    pub allow_context_downgrade: bool,
}

impl Default for ContextConfig {
    fn default() -> Self {
        Self {
            safety_margin_ratio: default_context_safety_margin_ratio(),
            preserve_session_context_floor: default_preserve_session_context_floor(),
            allow_context_downgrade: false,
        }
    }
}

const fn default_context_safety_margin_ratio() -> f64 {
    0.15
}

const fn default_preserve_session_context_floor() -> bool {
    true
}

/// Named router profile configuration.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct RouterProfileConfig {
    /// Overrides rule and default objectives; a request preference overrides this.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub objective: Option<String>,
    /// When non-empty, a model must match at least one of these selectors.
    #[serde(default)]
    pub allow: Vec<CandidateSelectorConfig>,
    #[serde(default)]
    pub deny: Vec<DenyRuleConfig>,
    /// Replaces the router-wide context settings.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<ContextConfig>,
}

/// Candidate selector configuration.
///
/// A model must satisfy every non-empty field: be in each of the `models`, `upstream_models` and
/// `providers` lists, and have all the capabilities and attributes. An empty selector fails
/// validation, as it would match all models. So does an unrecognized capability name, as no model
/// can have it. `models` does not cover a listed model's aliases or virtual variants.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct CandidateSelectorConfig {
    #[serde(default)]
    pub models: Vec<String>,
    #[serde(default)]
    pub upstream_models: Vec<String>,
    #[serde(default)]
    pub providers: Vec<String>,
    #[serde(default)]
    pub capabilities: Vec<String>,
    #[serde(default)]
    pub attributes: BTreeMap<String, String>,
}

/// Candidate deny rule configuration.
///
/// Its matching fields work like those of [`CandidateSelectorConfig`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct DenyRuleConfig {
    #[serde(default)]
    pub models: Vec<String>,
    #[serde(default)]
    pub upstream_models: Vec<String>,
    #[serde(default)]
    pub providers: Vec<String>,
    #[serde(default)]
    pub capabilities: Vec<String>,
    #[serde(default)]
    pub attributes: BTreeMap<String, String>,
    #[serde(default = "default_deny_reason")]
    pub reason: String,
    /// Whether matching models are excluded (the default) rather than only penalized.
    #[serde(default = "default_hard_deny")]
    pub hard: bool,
    /// Score penalty when `hard` is false; defaults to the `policy_penalty` scoring weight.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub penalty: Option<f64>,
}

impl Default for DenyRuleConfig {
    fn default() -> Self {
        Self {
            models: Vec::new(),
            upstream_models: Vec::new(),
            providers: Vec::new(),
            capabilities: Vec::new(),
            attributes: BTreeMap::new(),
            reason: default_deny_reason(),
            hard: default_hard_deny(),
            penalty: None,
        }
    }
}

fn default_deny_reason() -> String {
    "denied by routing profile".to_string()
}

const fn default_hard_deny() -> bool {
    true
}

/// Configurable router rule.
///
/// Validation rejects unrecognized intents, objectives and capabilities.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct RouterRuleConfig {
    pub name: String,
    /// The rule matches only if the message contains one of these, ignoring case. Empty means no
    /// text condition.
    #[serde(default)]
    pub when_contains: Vec<String>,
    /// The rule matches only this intent, detected from the message.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub intent: Option<String>,
    /// Whether the whole conversation is checked, instead of only the latest user message. Unset
    /// means so for rules that have `when_contains` and require local models.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub whole_conversation: Option<bool>,
    /// Replaces the default objective on a match; the last matching rule with one wins. If the
    /// rule has a condition, local-only also excludes other models when a profile, a preference or a
    /// later rule sets the objective.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub objective: Option<String>,
    #[serde(default)]
    pub prefer_capabilities: Vec<String>,
    #[serde(default)]
    pub require_capabilities: Vec<String>,
    #[serde(default)]
    pub prefer_attributes: BTreeMap<String, String>,
    #[serde(default)]
    pub require_attributes: BTreeMap<String, String>,
    /// Whether a match can trigger the LLM judge.
    #[serde(default)]
    pub llm_judge: bool,
}

/// LLM judge configuration for model selection reasoning.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct LlmJudgeConfig {
    /// The model to use for LLM judge calls. The judge reads the prompt, so it is passed over if
    /// the profile, the account state or a local-only route keep the prompt from it. It need not
    /// be in the model group of the request.
    pub model: String,
    /// Provider whose other models are tried first if the judge model gives no usable answer. They
    /// are skipped if a request to this provider fails or times out. Also used to call `model`
    /// when it is not a routeable model id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    /// Replaces the built-in judge system prompt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system_prompt: Option<String>,
    /// Longest time that `model` may take for one judgement, by default
    /// [`Self::DEFAULT_TIMEOUT_MS`], as a local model may have to load first. A shorter
    /// `timeout_ms` of the provider applies as well. Models that brouter picks as judges get at
    /// most [`Self::PICKED_TIMEOUT_MS`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
    #[serde(default)]
    pub trigger: LlmJudgeTriggerConfig,
    #[serde(default)]
    pub shortlist: LlmJudgeShortlistConfig,
    #[serde(default)]
    pub output: LlmJudgeOutputConfig,
    #[serde(default)]
    pub budget: LlmJudgeBudgetConfig,
}

impl LlmJudgeConfig {
    /// Default time limit of a judge that the user has configured.
    pub const DEFAULT_TIMEOUT_MS: u64 = 120_000;
    /// Time limit of a judge that brouter picks: the default judge and fallbacks.
    pub const PICKED_TIMEOUT_MS: u64 = 10_000;
}

/// Trigger configuration for when the LLM judge fires.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct LlmJudgeTriggerConfig {
    /// Fire LLM judge when top-2 candidate score gap is below this threshold.
    #[serde(default = "default_llm_judge_score_gap_threshold")]
    pub score_gap_threshold: f64,
    /// Fire LLM judge when a matched rule has `llm_judge` = true (regardless of score gap).
    #[serde(default = "default_llm_judge_rule_triggered")]
    pub rule_triggered: bool,
}

impl Default for LlmJudgeTriggerConfig {
    fn default() -> Self {
        Self {
            score_gap_threshold: default_llm_judge_score_gap_threshold(),
            rule_triggered: default_llm_judge_rule_triggered(),
        }
    }
}

const fn default_llm_judge_score_gap_threshold() -> f64 {
    5.0
}

const fn default_llm_judge_rule_triggered() -> bool {
    true
}

/// Shortlist configuration for LLM judge candidate presentation.
///
/// The judge sees and chooses from the shortlist only. It is not asked if the best scored
/// candidate is not on it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct LlmJudgeShortlistConfig {
    /// Maximum number of candidates to include in the shortlist.
    #[serde(default = "default_llm_judge_shortlist_size")]
    pub size: usize,
    /// Lowest deterministic score of a candidate on the shortlist. Unset means no limit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_score: Option<f64>,
    /// Candidates to keep off the shortlist. They stay available as fallbacks.
    #[serde(default)]
    pub deny: Vec<CandidateSelectorConfig>,
}

const fn default_llm_judge_shortlist_size() -> usize {
    5
}

impl Default for LlmJudgeShortlistConfig {
    fn default() -> Self {
        Self {
            size: default_llm_judge_shortlist_size(),
            min_score: None,
            deny: Vec::new(),
        }
    }
}

/// Output configuration for LLM judge responses.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct LlmJudgeOutputConfig {
    /// Request structured JSON output by setting `response_format` to a JSON object.
    #[serde(default = "default_llm_judge_structured")]
    pub structured: bool,
    /// Maximum tokens for the reasoning response.
    #[serde(default = "default_llm_judge_max_tokens")]
    pub max_tokens: u32,
    /// Temperature for reasoning calls. Values of `0.0` or less are not sent.
    #[serde(default = "default_llm_judge_temperature")]
    pub temperature: f64,
}

impl Default for LlmJudgeOutputConfig {
    fn default() -> Self {
        Self {
            structured: default_llm_judge_structured(),
            max_tokens: default_llm_judge_max_tokens(),
            temperature: default_llm_judge_temperature(),
        }
    }
}

const fn default_llm_judge_structured() -> bool {
    true
}

const fn default_llm_judge_max_tokens() -> u32 {
    4096
}

const fn default_llm_judge_temperature() -> f64 {
    0.3
}

/// Budget configuration for LLM judge calls.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct LlmJudgeBudgetConfig {
    /// Highest estimated cost of one judgement, including answers that could not be used. `0`
    /// allows only judges without a price. Unset means no limit of its own; the limits of the
    /// router, the provider and the model apply in any case.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_estimated_cost: Option<f64>,
}

/// Optional prompt classifier configuration.
///
/// Not currently used: no classifier is called.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ClassifierConfig {
    pub provider: String,
    pub model: String,
}

/// Telemetry storage configuration.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct TelemetryConfig {
    /// Keeps the server's telemetry in memory instead of in a database.
    #[serde(default)]
    pub disabled: bool,
    /// `SQLite` database file; a leading `~/` is expanded. Configuration loading sets a default
    /// unless telemetry is disabled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub database_path: Option<String>,
    #[serde(default)]
    pub events: TelemetryEventsConfig,
}

/// Session routing event log configuration.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
#[allow(clippy::struct_excessive_bools)]
pub struct TelemetryEventsConfig {
    /// Stops routing events from being recorded.
    #[serde(default)]
    pub disabled: bool,
    /// Whether events may carry a prompt preview, sized by `prompt_preview_chars`.
    #[serde(default)]
    pub include_prompt: bool,
    /// Not currently read.
    #[serde(default)]
    pub include_judge_prompt: bool,
    /// Whether route decision events list excluded candidates.
    #[serde(default = "default_include_excluded_candidates")]
    pub include_excluded_candidates: bool,
    /// Most scored candidates stored in a route decision event.
    #[serde(default = "default_candidate_limit")]
    pub candidate_limit: usize,
    /// Length of the prompt preview; `0` records none.
    #[serde(default)]
    pub prompt_preview_chars: usize,
}

impl Default for TelemetryEventsConfig {
    fn default() -> Self {
        Self {
            disabled: false,
            include_prompt: false,
            include_judge_prompt: false,
            include_excluded_candidates: default_include_excluded_candidates(),
            candidate_limit: default_candidate_limit(),
            prompt_preview_chars: 0,
        }
    }
}

const fn default_include_excluded_candidates() -> bool {
    true
}

const fn default_candidate_limit() -> usize {
    8
}

/// Upstream chat protocol for OpenAI-compatible providers.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum WireApi {
    /// Forward Chat Completions requests.
    ChatCompletions,
    /// Translate chat requests and decode Responses events.
    Responses,
}

/// Provider configuration.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ProviderConfig {
    /// API that the provider speaks; see [`Self::kind()`]. What is set here is never changed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<ProviderKind>,
    /// Built-in settings to apply: `openrouter`, `openai`, `anthropic`, `ollama` or `deepseek`.
    /// When unset, the provider id is used as the preset name, unless `kind` is set to another
    /// kind than that preset has. A preset fills in unset connection settings and an unset
    /// `kind`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preset: Option<String>,
    /// API root URL. Required for OpenAI-compatible providers; `openai-codex` ignores it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    /// Chat protocol for OpenAI-compatible providers. Defaults to Responses on
    /// `api.openai.com` and Chat Completions elsewhere.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wire_api: Option<WireApi>,
    /// Environment variable holding the API key. If it is not set or empty, the key is looked up
    /// under this name in the `sshenv` auth profile. If it is empty and there is no profile,
    /// requests are sent without a key. `openai-codex` ignores it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key_env: Option<String>,
    /// HTTP request timeout. Unset means no limit. For streamed chat responses it limits only the
    /// wait for the response to start.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
    /// Highest estimated cost allowed for one chat completion attempt on this provider.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_estimated_cost: Option<f64>,
    /// Secret store for credentials. Unset means `sshenv`, the only supported store.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_backend: Option<String>,
    /// Profile in the secret store that holds this provider's credentials.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_profile: Option<String>,
    /// Vault location; defaults to `$BROUTER_AUTH_VAULT`, else
    /// `~/.local/state/brouter/auth/vault`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_vault_path: Option<String>,
    #[serde(default)]
    pub introspection: ProviderIntrospectionConfig,
    /// Manually declared usage pools, merged by id with live ones; live values take precedence.
    #[serde(default)]
    pub resource_pools: Vec<ResourcePoolConfig>,
    #[serde(default)]
    pub controls: ProviderControlsConfig,
    /// Legacy form of `controls.virtual_variants`; see [`Self::effective_virtual_variants`].
    #[serde(default)]
    pub virtual_variants: VirtualVariantsConfig,
    /// Legacy form of `controls.attribute_mappings`; see [`Self::effective_attribute_mappings`].
    #[serde(default)]
    pub attribute_mappings: BTreeMap<String, BTreeMap<String, AttributeRequestMapping>>,
    /// Legacy form of `controls.omit_request_fields`; see [`Self::effective_omit_request_fields`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub omit_request_fields: Vec<String>,
}

impl ProviderConfig {
    /// Returns the kind of the provider, which is OpenAI-compatible if it is not set.
    #[must_use]
    pub fn kind(&self) -> ProviderKind {
        self.kind.unwrap_or_default()
    }

    /// Returns virtual variants merged from declarative controls and legacy fields.
    #[must_use]
    pub fn effective_virtual_variants(&self) -> VirtualVariantsConfig {
        let mut variants = self.controls.virtual_variants.clone();
        append_missing_strings(
            &mut variants.service_tiers,
            &self.virtual_variants.service_tiers,
        );
        append_missing_strings(
            &mut variants.reasoning_efforts,
            &self.virtual_variants.reasoning_efforts,
        );
        variants
    }

    /// Returns request field mappings merged from declarative controls and legacy fields.
    #[must_use]
    pub fn effective_attribute_mappings(
        &self,
    ) -> BTreeMap<String, BTreeMap<String, AttributeRequestMapping>> {
        let mut mappings = self.controls.attribute_mappings.clone();
        for (attribute, values) in &self.attribute_mappings {
            let target = mappings.entry(attribute.clone()).or_default();
            for (value, mapping) in values {
                target
                    .entry(value.clone())
                    .and_modify(|existing| existing.merge_missing(mapping))
                    .or_insert_with(|| mapping.clone());
            }
        }
        mappings
    }

    /// Returns request fields to omit, merged from declarative controls and legacy fields.
    #[must_use]
    pub fn effective_omit_request_fields(&self) -> Vec<String> {
        let mut fields = self.controls.omit_request_fields.clone();
        append_missing_strings(&mut fields, &self.omit_request_fields);
        fields
    }
}

fn append_missing_strings(target: &mut Vec<String>, additions: &[String]) {
    let mut seen = target.iter().cloned().collect::<BTreeSet<_>>();
    for value in additions {
        if seen.insert(value.clone()) {
            target.push(value.clone());
        }
    }
}

/// Declarative provider controls for route variants and provider request fields.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ProviderControlsConfig {
    /// Configuration loading fills empty lists for `openai-codex` providers, unless
    /// `introspection.disabled` is set.
    #[serde(default)]
    pub virtual_variants: VirtualVariantsConfig,
    /// Request changes keyed by model attribute name, then attribute value. Not applied to
    /// Anthropic providers.
    #[serde(default)]
    pub attribute_mappings: BTreeMap<String, BTreeMap<String, AttributeRequestMapping>>,
    /// Fields removed from chat completion requests, for Anthropic and `openai-codex` before they
    /// are translated. When none are configured, configuration loading adds `reasoning_effort` and
    /// `thinking` for `DeepSeek` base URLs.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub omit_request_fields: Vec<String>,
}

/// Provider-level virtual request-control variants to expose as routeable candidates.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct VirtualVariantsConfig {
    /// Not expanded for models that already have a `service_tier` or `latency_class` attribute.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub service_tiers: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reasoning_efforts: Vec<String>,
}

/// Configured provider resource pool used with live account usage.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ResourcePoolConfig {
    pub id: String,
    /// `provider`, `account`, `model` or `attribute`; anything else is unknown.
    #[serde(default)]
    pub scope: String,
    /// `monetary_credit`, `subscription_allowance`, `token_budget`, `request_budget`,
    /// `rate_limit` or `priority_allowance`; anything else is unknown.
    #[serde(default)]
    pub kind: String,
    /// `usd`, `tokens`, `requests`, `requests_per_minute`, `tokens_per_minute` or `percent`;
    /// anything else is unknown.
    #[serde(default)]
    pub unit: String,
    /// Amount left. The dynamic policy thresholds apply only when this and `total` are known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remaining: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub used: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refill_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reset_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at_ms: Option<u64>,
    /// Models the pool covers. With no `providers` listed, the owning provider is assumed.
    #[serde(default)]
    pub applies_to: ResourceSelectorConfig,
}

/// Configured resource selector.
///
/// Every non-empty field must match, so an empty selector matches all models of the pool's
/// provider. Validation rejects unrecognized capability names. `models` does not cover a listed
/// model's aliases or virtual variants.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ResourceSelectorConfig {
    #[serde(default)]
    pub models: Vec<String>,
    #[serde(default)]
    pub upstream_models: Vec<String>,
    #[serde(default)]
    pub providers: Vec<String>,
    #[serde(default)]
    pub capabilities: Vec<String>,
    #[serde(default)]
    pub attributes: BTreeMap<String, String>,
}

/// Provider live introspection configuration.
///
/// Configuration loading fills in only what is unset.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ProviderIntrospectionConfig {
    /// Turns introspection off, overriding `enabled`.
    #[serde(default)]
    pub disabled: bool,
    /// Turns introspection on or off. See [`Self::is_enabled`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    /// Requests the provider's model list, by default true.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub catalog: Option<bool>,
    /// Requests account usage, by default false. Configuration loading turns it on for `OpenRouter`
    /// and `openai-codex`, which alone support it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<bool>,
    /// Requests usage limits, by default false. Configuration loading turns it on for
    /// `openai-codex`, which alone acts on it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limits: Option<bool>,
    /// `openai-codex` usage URLs, or paths on `https://chatgpt.com`, tried in order. When empty,
    /// built-in ones are used.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub usage_endpoints: Vec<String>,
}

impl ProviderIntrospectionConfig {
    /// Returns whether the provider is introspected at all.
    #[must_use]
    pub fn is_enabled(&self) -> bool {
        !self.disabled && self.enabled.unwrap_or_default()
    }

    /// Returns whether the provider's model list is requested.
    #[must_use]
    pub fn wants_catalog(&self) -> bool {
        self.catalog.unwrap_or(true)
    }

    /// Returns whether account usage is requested.
    #[must_use]
    pub fn wants_account(&self) -> bool {
        self.account.unwrap_or_default()
    }

    /// Returns whether usage limits are requested.
    #[must_use]
    pub fn wants_limits(&self) -> bool {
        self.limits.unwrap_or_default()
    }
}

/// Provider request mapping applied when a selected model has a matching attribute.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct AttributeRequestMapping {
    #[serde(default)]
    pub request_fields: BTreeMap<String, serde_json::Value>,
    #[serde(default)]
    pub omit_request_fields: Vec<String>,
}

impl AttributeRequestMapping {
    fn merge_missing(&mut self, other: &Self) {
        for field in &other.omit_request_fields {
            if !self.omit_request_fields.contains(field) {
                self.omit_request_fields.push(field.clone());
            }
        }
        for (field, value) in &other.request_fields {
            self.request_fields
                .entry(field.clone())
                .or_insert_with(|| value.clone());
        }
    }
}

/// Returns an environment variable that a setting names, if it holds something.
///
/// An empty or blank value counts as unset, as does one that is not valid Unicode.
#[must_use]
pub fn non_empty_env(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .filter(|value| !value.trim().is_empty())
}

/// Supported provider kinds.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum ProviderKind {
    /// Written `open-ai-compatible` in configuration.
    #[default]
    OpenAiCompatible,
    Anthropic,
    OpenaiCodex,
}

impl ProviderKind {
    /// Parses a provider kind name. Unrecognized names give [`Self::OpenAiCompatible`].
    #[must_use]
    pub fn from_name(value: &str) -> Self {
        match value {
            "anthropic" => Self::Anthropic,
            "openai-codex" | "openai_codex" => Self::OpenaiCodex,
            _ => Self::OpenAiCompatible,
        }
    }

    /// Returns a debug-friendly name for this provider kind.
    #[must_use]
    pub const fn debug_name(&self) -> &'static str {
        match self {
            Self::OpenAiCompatible => "openai-compatible",
            Self::Anthropic => "anthropic",
            Self::OpenaiCodex => "openai-codex",
        }
    }
}

/// Model configuration used by the router.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ModelConfig {
    /// Key of this model's entry in [`BrouterConfig::providers`].
    pub provider: String,
    /// Model name sent to the provider.
    pub model: String,
    /// Context size in tokens. Live provider metadata takes precedence over this. A model with no
    /// size from any source is not selected for chat.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u32>,
    /// Price per million input tokens; `0` means free. It takes precedence over the price that the
    /// provider reports. This and the output price are resolved on their own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_cost_per_million: Option<f64>,
    /// Price per million output tokens, like the input price.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_cost_per_million: Option<f64>,
    /// Ranking score, higher being stronger. Inferred from `capabilities` when unset.
    #[serde(default)]
    pub quality: Option<u8>,
    /// Capability names; unrecognized ones are dropped. They take precedence over what the
    /// provider reports.
    #[serde(default)]
    pub capabilities: Vec<String>,
    /// Key/value labels matched by selectors, rules and provider attribute mappings.
    #[serde(default)]
    pub attributes: BTreeMap<String, String>,
    /// Badges reported in response headers in place of ones derived from `attributes`.
    #[serde(default)]
    pub display_badges: Vec<String>,
    /// Highest estimated cost allowed for one chat completion attempt on this model, also under
    /// its aliases and as a virtual variant.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_estimated_cost: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata_overrides: Option<ModelMetadataOverridesConfig>,
}

/// User-provided model metadata overrides.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ModelMetadataOverridesConfig {
    /// `force` puts these values above live and configured metadata. `fallback` (the default)
    /// uses them only where neither supplies a value. `validate` applies none of them.
    #[serde(default = "default_metadata_override_mode")]
    pub mode: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verified_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_cost_per_million: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_cost_per_million: Option<f64>,
    #[serde(default)]
    pub capabilities: Vec<String>,
}

fn default_metadata_override_mode() -> String {
    "fallback".to_string()
}

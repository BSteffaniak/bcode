#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Routing decision and prompt classification models for brouter.

use std::collections::BTreeMap;

use brouter_catalog_models::ResolvedModelMetadata;
use brouter_introspection_models::DynamicPolicyEffect;
use brouter_provider_models::{ModelCapability, ModelId};
use serde::{Deserialize, Serialize};

/// High-level prompt intent detected by the router.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PromptIntent {
    General,
    Coding,
    Debugging,
    Summarization,
    Extraction,
    Planning,
    Creative,
    Math,
    Agentic,
}

/// Estimated reasoning level required for a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReasoningLevel {
    Low,
    Medium,
    High,
}

/// User or policy objective used when scoring candidates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RoutingObjective {
    /// Penalizes estimated cost by [`ScoringWeights::cheapest_cost_weight`].
    Cheapest,
    /// Gives models with the local capability a score bonus; latency is not
    /// measured.
    Fastest,
    /// Penalizes estimated cost by [`ScoringWeights::balanced_cost_weight`].
    Balanced,
    /// Gives model quality additional weight.
    Strongest,
    /// Excludes models without the local capability.
    LocalOnly,
}

/// Relative user correction applied to one routing request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RoutingPreference {
    /// Uses the balanced objective.
    Balanced,
    /// Uses the strongest objective and prefers reasoning models and high
    /// reasoning effort.
    Stronger,
    /// Uses the fastest objective and prefers the `priority` latency class.
    Faster,
    /// Uses the cheapest objective and prefers the `standard` latency class.
    Cheaper,
    /// Routes the same way as [`Self::Cheaper`].
    Slower,
    /// Uses the local-only objective and requires the local capability.
    Local,
    /// Routes the same way as [`Self::Cheaper`].
    ConserveQuota,
}

impl RoutingPreference {
    /// Parses a routing preference name.
    #[must_use]
    pub fn from_name(value: &str) -> Option<Self> {
        match value {
            "balanced" => Some(Self::Balanced),
            "stronger" | "strong" => Some(Self::Stronger),
            "faster" | "fast" => Some(Self::Faster),
            "cheaper" | "cheap" => Some(Self::Cheaper),
            "slower" | "standard" => Some(Self::Slower),
            "local" | "local_only" | "local-only" => Some(Self::Local),
            "conserve_quota" | "conserve-quota" | "quota" => Some(Self::ConserveQuota),
            _ => None,
        }
    }

    /// Returns this preference as a stable `snake_case` name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Balanced => "balanced",
            Self::Stronger => "stronger",
            Self::Faster => "faster",
            Self::Cheaper => "cheaper",
            Self::Slower => "slower",
            Self::Local => "local",
            Self::ConserveQuota => "conserve_quota",
        }
    }
}

impl std::str::FromStr for PromptIntent {
    type Err = ParsePromptIntentError;

    /// Parses an intent name or one of its short aliases, such as `code`.
    ///
    /// # Errors
    ///
    /// Returns [`ParsePromptIntentError`] when the value is not a recognized
    /// name or alias. Matching is case-sensitive.
    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "general" => Ok(Self::General),
            "coding" | "code" => Ok(Self::Coding),
            "debugging" | "debug" => Ok(Self::Debugging),
            "summarization" | "summary" => Ok(Self::Summarization),
            "extraction" | "extract" => Ok(Self::Extraction),
            "planning" | "plan" => Ok(Self::Planning),
            "creative" => Ok(Self::Creative),
            "math" => Ok(Self::Math),
            "agentic" | "agent" => Ok(Self::Agentic),
            _ => Err(ParsePromptIntentError),
        }
    }
}

/// Error returned when parsing a prompt intent fails.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParsePromptIntentError;

impl std::fmt::Display for ParsePromptIntentError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("unknown prompt intent")
    }
}

impl std::error::Error for ParsePromptIntentError {}

impl RoutingObjective {
    /// Parses a routing objective from configuration or CLI input.
    ///
    /// Unrecognized names, as well as `balanced`, yield [`Self::Balanced`].
    #[must_use]
    pub fn from_name(value: &str) -> Self {
        match value {
            "cheapest" => Self::Cheapest,
            "fastest" => Self::Fastest,
            "strongest" => Self::Strongest,
            "local_only" | "local-only" | "local" => Self::LocalOnly,
            _ => Self::Balanced,
        }
    }
}

/// Candidate scoring weights.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ScoringWeights {
    /// Multiplier applied to each model's quality rating.
    pub quality_weight: f64,
    /// Multiplier on estimated cost, subtracted under
    /// [`RoutingObjective::Balanced`].
    pub balanced_cost_weight: f64,
    /// Multiplier on estimated cost, subtracted under
    /// [`RoutingObjective::Cheapest`].
    pub cheapest_cost_weight: f64,
    /// Added to local models under [`RoutingObjective::Fastest`]; half of it is
    /// added under [`RoutingObjective::LocalOnly`].
    pub local_bonus: f64,
    /// Additional quality multiplier under [`RoutingObjective::Strongest`].
    pub strongest_quality_weight: f64,
    /// Added to every candidate when a first message needs at least medium
    /// reasoning.
    pub first_message_reasoning_bonus: f64,
    /// Added to code-capable models for coding and debugging prompts.
    pub code_bonus: f64,
    /// Added to reasoning-capable models for high-reasoning prompts. Half of it
    /// is also added per matched preferred capability, and a quarter per matched
    /// preferred attribute.
    pub reasoning_bonus: f64,
    /// Subtracted for a matching soft deny rule that sets no penalty of its own.
    pub policy_penalty: f64,
}

impl Default for ScoringWeights {
    fn default() -> Self {
        Self {
            quality_weight: 1.0,
            balanced_cost_weight: 20.0,
            cheapest_cost_weight: 100.0,
            local_bonus: 10.0,
            strongest_quality_weight: 0.5,
            first_message_reasoning_bonus: 8.0,
            code_bonus: 15.0,
            reasoning_bonus: 20.0,
            policy_penalty: 30.0,
        }
    }
}

/// Context safety settings used before model scoring.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ContextPolicy {
    /// Fraction added on top of the estimated input and output tokens; ignored
    /// unless finite and positive.
    pub safety_margin_ratio: f64,
    /// Requires models to fit at least the session's context tokens, unless
    /// [`Self::allow_context_downgrade`] is set.
    pub preserve_session_context_floor: bool,
    /// Disables the session context floor.
    pub allow_context_downgrade: bool,
}

impl Default for ContextPolicy {
    fn default() -> Self {
        Self {
            safety_margin_ratio: 0.15,
            preserve_session_context_floor: true,
            allow_context_downgrade: false,
        }
    }
}

/// Runtime options for a single routing request.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RoutingOptions {
    /// When set, only these models are candidates. When `None`, a request that
    /// names a specific model is restricted to that model.
    pub allowed_models: Option<Vec<ModelId>>,
    /// Name of the [`RoutingProfile`] to apply; unknown names are ignored.
    pub profile: Option<String>,
    /// When set, determines the objective in place of rules and the profile.
    pub preference: Option<RoutingPreference>,
    /// Context size of the session so far, used as a floor according to the
    /// [`ContextPolicy`].
    pub session_context_tokens: Option<u32>,
    /// Names of rules that matched a message earlier in the session. Those that check
    /// the whole conversation apply again, even if the message is gone.
    #[serde(default)]
    pub session_rules: Vec<String>,
    /// Exclusions and penalties applied to matching candidates.
    pub dynamic_policy_effects: Vec<DynamicPolicyEffect>,
}

/// Candidate selector used by profile allow and deny policies.
///
/// A model matches when it satisfies every non-empty field.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CandidateSelector {
    /// The model's ID must be one of these.
    pub models: Vec<ModelId>,
    /// The model's upstream name must be one of these.
    pub upstream_models: Vec<String>,
    /// The model's provider must be one of these.
    pub providers: Vec<brouter_provider_models::ProviderId>,
    /// The model must have all of these.
    pub capabilities: Vec<ModelCapability>,
    /// Required names that are no known capability. No model has them, so a
    /// selector with one matches nothing.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unknown_capabilities: Vec<String>,
    /// The model must have all of these attribute values.
    pub attributes: BTreeMap<String, String>,
}

impl CandidateSelector {
    /// Returns true when the selector does not constrain candidates.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.models.is_empty()
            && self.upstream_models.is_empty()
            && self.providers.is_empty()
            && self.capabilities.is_empty()
            && self.unknown_capabilities.is_empty()
            && self.attributes.is_empty()
    }
}

/// Profile deny policy.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CandidateDenyRule {
    pub selector: CandidateSelector,
    /// Explanation reported for excluded or penalized candidates.
    pub reason: String,
    /// Excludes matching models when true; otherwise only lowers their score.
    pub hard: bool,
    /// Score penalty for a soft deny; `None` uses
    /// [`ScoringWeights::policy_penalty`].
    pub penalty: Option<f64>,
}

/// Named routing profile.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RoutingProfile {
    /// Overrides the objective chosen by the router default and rules.
    pub objective: Option<RoutingObjective>,
    /// When non-empty, a model must match at least one of these selectors.
    pub allow: Vec<CandidateSelector>,
    pub deny: Vec<CandidateDenyRule>,
    /// Overrides the router's context policy.
    pub context_policy: Option<ContextPolicy>,
}

/// Candidate excluded from selection, with an explainable reason.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExcludedCandidate {
    pub model_id: ModelId,
    pub reason: String,
}

/// Configurable routing rule.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoutingRule {
    pub name: String,
    /// The rule requires the lowercased latest user message (all messages if it
    /// has no text) to contain at least one of these substrings, unless the list
    /// is empty. The substrings are not lowercased.
    pub when_contains: Vec<String>,
    /// When set, the rule only matches prompts with this intent.
    pub intent: Option<PromptIntent>,
    /// Lets any message of the request match, not only the latest user message.
    /// The system and developer messages at its start do not count. One message
    /// must meet all conditions.
    #[serde(default)]
    pub whole_conversation: bool,
    /// Replaces the router's default objective; the last matching rule wins.
    ///
    /// If the rule has a condition, [`RoutingObjective::LocalOnly`] also requires
    /// the local capability, so that no other rule, profile or preference can lift it.
    pub objective: Option<RoutingObjective>,
    pub prefer_capabilities: Vec<ModelCapability>,
    pub require_capabilities: Vec<ModelCapability>,
    /// If several matching rules set the same key, the first one wins.
    pub prefer_attributes: BTreeMap<String, String>,
    /// If several matching rules set the same key, the first one wins and the
    /// other values are not required.
    pub require_attributes: BTreeMap<String, String>,
    /// Lets a match of this rule fire the LLM judge, subject to
    /// [`JudgeTrigger::rule_triggered`].
    #[serde(default)]
    pub llm_judge: bool,
}

/// The message for which a routing rule matched.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MatchedMessage {
    /// Name of the rule.
    pub rule: String,
    /// Position in the messages of the request, starting at 0.
    pub index: usize,
    /// Role of the message, such as `user` or `tool`.
    pub role: String,
}

/// Prompt features extracted before candidate scoring.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromptFeatures {
    pub intent: PromptIntent,
    pub reasoning: ReasoningLevel,
    /// Text of all request messages, joined by newlines.
    pub original_prompt: String,
    /// Rough estimate of one token per four characters.
    pub estimated_input_tokens: u32,
    /// The request's `max_completion_tokens`, else its `max_tokens`, else 1024.
    pub estimated_output_tokens: u32,
    /// Smallest context window a candidate may have. Routing adds the safety
    /// margin and session floor of the [`ContextPolicy`].
    pub required_context_tokens: u32,
    pub required_capabilities: Vec<ModelCapability>,
    pub preferred_capabilities: Vec<ModelCapability>,
    pub required_attributes: BTreeMap<String, String>,
    pub preferred_attributes: BTreeMap<String, String>,
    /// Names of the routing rules that matched.
    pub matched_rules: Vec<String>,
    /// The first message that each matching rule matched. Rules without a
    /// condition have none, nor do those that matched all messages together
    /// because the latest user message has no text.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub matched_messages: Vec<MatchedMessage>,
    /// Names of the rules in `matched_rules` that match nothing in this request and
    /// apply only because they matched earlier in the session.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub session_rules: Vec<String>,
    pub is_first_message: bool,
}

/// How a candidate came to be known to the router. Earlier variants come first in the
/// ranking of candidates, whatever the scores are.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CandidateOrigin {
    /// The user configured the model.
    #[default]
    Configured,
    /// The model was discovered at its provider or is in the fallback catalog.
    Discovered,
    /// Like `Discovered`, but it is only a guess that the model can write code, which
    /// the request needs.
    Guessed,
}

/// One scored router candidate.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ScoredCandidate {
    pub model_id: ModelId,
    /// Candidates are ranked by this first, and only then by score.
    #[serde(default)]
    pub origin: CandidateOrigin,
    /// Higher is better.
    pub score: f64,
    /// Cost of the estimated tokens at the model's per-million prices, with
    /// negative and unknown prices counted as zero; see
    /// [`ResolvedModelMetadata::has_known_price`].
    pub estimated_cost: f64,
    pub reasons: Vec<String>,
    /// Capabilities the model declares.
    pub capabilities: Vec<ModelCapability>,
    pub provider: String,
    /// The model's quality rating; higher is better.
    pub quality: u8,
    #[serde(default)]
    pub attributes: BTreeMap<String, String>,
    #[serde(default)]
    pub display_badges: Vec<String>,
    /// Provenance of the model's metadata and its output token limit.
    #[serde(default)]
    pub metadata: ResolvedModelMetadata,
}

/// Explainable model selection result.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RoutingDecision {
    pub selected_model: ModelId,
    pub objective: RoutingObjective,
    pub features: PromptFeatures,
    /// Reasons scored for the deterministic top pick, plus any notes added by
    /// later adjustments. A judge override does not replace them.
    pub reasons: Vec<String>,
    /// Candidates that passed filtering, ranked by score by the router. Later
    /// stages may move the selected model to the front.
    pub candidates: Vec<ScoredCandidate>,
    #[serde(default)]
    pub excluded_candidates: Vec<ExcludedCandidate>,
    #[serde(default, skip_serializing_if = "SelectedRequestControls::is_empty")]
    pub request_controls: SelectedRequestControls,
    /// Result of the LLM judge, including a failure to parse its response;
    /// `None` when no judge was asked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<ModelReasoning>,
}

/// Concrete request controls of a routing decision or an attempt.
///
/// The server fills in what the provider is really sent.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SelectedRequestControls {
    /// Service tier or latency class, such as `standard` or `priority`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service_tier: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    /// IDs of the provider quota or resource pools that apply to the selection.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub resource_pools: Vec<String>,
}

impl SelectedRequestControls {
    /// Returns true when no request controls were selected.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.service_tier.is_none()
            && self.reasoning_effort.is_none()
            && self.resource_pools.is_empty()
    }
}

/// LLM-generated reasoning attached to a routing decision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelReasoning {
    /// The model used to generate the reasoning.
    pub model_id: ModelId,
    /// Free-text explanation of the routing decision, or a note that the judge
    /// gave no usable answer; [`Self::error`] says why.
    pub rationale: String,
    /// The model chosen by the LLM judge. If it gave no usable answer, the
    /// deterministic top pick.
    pub chosen_model: ModelId,
    /// Service tier chosen by the LLM judge, when present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service_tier: Option<String>,
    /// Reasoning effort chosen by the LLM judge, when present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    /// True when the LLM judge overrode the deterministic top pick.
    pub overridden: bool,
    /// Error message if reasoning generation failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

// Re-export judge types so config package can use them without a circular dep.
pub use brouter_provider_models::ProviderId;

/// Settings for the LLM judge that can re-evaluate a routing decision.
#[derive(Debug, Clone)]
pub struct JudgeConfig {
    /// Judge model tried first; other models serve as fallbacks.
    pub model: ModelId,
    /// Provider whose models are tried first as fallbacks. It also serves
    /// [`Self::model`] if that is not a routeable model. Without it, such a
    /// model is passed over.
    pub provider: Option<ProviderId>,
    /// Replaces the built-in judge system prompt.
    pub system_prompt: Option<String>,
    /// Longest time that [`Self::model`] may take.
    pub timeout: std::time::Duration,
    /// Longest time that a fallback may take.
    pub fallback_timeout: std::time::Duration,
    pub trigger: JudgeTrigger,
    pub shortlist: JudgeShortlistConfig,
    pub output: JudgeOutput,
    /// Highest estimated cost of one judgement in US dollars; `None` means no
    /// limit.
    pub max_estimated_cost: Option<f64>,
}

/// Conditions under which the LLM judge fires.
#[derive(Debug, Clone)]
pub struct JudgeTrigger {
    /// Fires the judge when the top two candidate scores differ by less than
    /// this.
    pub score_gap_threshold: f64,
    /// Whether a matched rule with [`RoutingRule::llm_judge`] also fires it.
    pub rule_triggered: bool,
}

/// Returns true when the judge should fire based on trigger config, score gap, and rule match.
#[must_use]
pub fn should_fire_trigger(trigger: &JudgeTrigger, top_2_gap: f64, rule_triggered: bool) -> bool {
    top_2_gap < trigger.score_gap_threshold || (trigger.rule_triggered && rule_triggered)
}

/// Settings for which candidates the LLM judge is shown.
#[derive(Debug, Clone)]
pub struct JudgeShortlistConfig {
    /// Maximum number of candidates the judge is shown.
    pub size: usize,
    /// Lowest score of a shortlisted candidate; `None` means no limit.
    pub min_score: Option<f64>,
    /// Candidates to keep off the shortlist.
    pub deny: Vec<CandidateSelector>,
}

/// Parameters of the judge's completion request.
#[derive(Debug, Clone, Copy)]
pub struct JudgeOutput {
    /// Requests a JSON object response format.
    pub structured: bool,
    pub max_tokens: u32,
    /// Sent only when greater than zero.
    pub temperature: f64,
}

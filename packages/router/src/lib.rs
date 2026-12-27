#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Prompt analysis and deterministic model routing engine for brouter.

mod llm_judge;

use std::cell::OnceCell;
use std::cmp::Ordering;
use std::collections::BTreeMap;

use brouter_api_models::{ChatCompletionRequest, ChatMessage, MessageContent, ReasoningEffort};
use brouter_introspection_models::{DynamicPolicyEffect, ResourceSelector};
use brouter_provider_models::{ModelCapability, ModelId, RouteableModel};
use brouter_router_models::{
    CandidateDenyRule, CandidateOrigin, CandidateSelector, ContextPolicy, ExcludedCandidate,
    MatchedMessage, PromptFeatures, PromptIntent, ReasoningLevel, RoutingDecision,
    RoutingObjective, RoutingOptions, RoutingPreference, RoutingProfile, RoutingRule,
    ScoredCandidate, ScoringWeights,
};
use serde_json::Value;
use thiserror::Error;

// Judge helpers for use by the server package.
pub use llm_judge::{
    DEFAULT_JUDGE_SYSTEM_PROMPT, JudgeAnswer, JudgeQuestion, build_judge_prompt,
    estimated_judge_cost, judge_request, judge_shortlist, parse_judge_response, top_2_score_gap,
};

/// Reason why a request has no route.
#[derive(Debug, Error)]
pub enum RouterError {
    /// No model that the request and the matching rules allow can serve it.
    #[error("no configured model can satisfy the request{}", rule_list(.rules))]
    NoCandidate {
        /// The matching rules that require something of the model. Each entry names
        /// a rule and the message it matched, without its text.
        rules: Vec<String>,
    },
    /// There are eligible models, but each is over its
    /// [`RouteableModel::max_estimated_cost`].
    #[error("every eligible model exceeds its configured max estimated cost")]
    OverBudget,
    /// The request names a model group that is not configured. The router does
    /// not know the groups itself; its caller resolves them.
    #[error("unknown model group {group:?}")]
    UnknownGroup { group: String },
}

fn rule_list(rules: &[String]) -> String {
    if rules.is_empty() {
        return String::new();
    }
    format!("; the choice is limited by {}", rules.join(", "))
}

/// Deterministic prompt router.
#[derive(Debug, Clone)]
pub struct Router {
    models: Vec<RouteableModel>,
    objective: RoutingObjective,
    weights: ScoringWeights,
    rules: Vec<RoutingRule>,
    profiles: BTreeMap<String, RoutingProfile>,
    context_policy: ContextPolicy,
}

impl Router {
    /// Creates a deterministic router.
    #[must_use]
    pub fn new(models: Vec<RouteableModel>, objective: RoutingObjective) -> Self {
        Self::new_with_scoring(models, objective, ScoringWeights::default())
    }

    /// Creates a deterministic router with custom scoring weights.
    #[must_use]
    pub fn new_with_scoring(
        models: Vec<RouteableModel>,
        objective: RoutingObjective,
        weights: ScoringWeights,
    ) -> Self {
        Self {
            models,
            objective,
            weights,
            rules: Vec::new(),
            profiles: BTreeMap::new(),
            context_policy: ContextPolicy::default(),
        }
    }

    /// Creates a deterministic router with custom scoring weights and rules.
    #[must_use]
    pub fn new_with_rules(
        models: Vec<RouteableModel>,
        objective: RoutingObjective,
        weights: ScoringWeights,
        rules: Vec<RoutingRule>,
    ) -> Self {
        Self {
            models,
            objective,
            weights,
            rules,
            profiles: BTreeMap::new(),
            context_policy: ContextPolicy::default(),
        }
    }

    /// Creates a deterministic router with profiles and context policy.
    #[must_use]
    pub const fn new_with_policy(
        models: Vec<RouteableModel>,
        objective: RoutingObjective,
        weights: ScoringWeights,
        rules: Vec<RoutingRule>,
        profiles: BTreeMap<String, RoutingProfile>,
        context_policy: ContextPolicy,
    ) -> Self {
        Self {
            models,
            objective,
            weights,
            rules,
            profiles,
            context_policy,
        }
    }

    /// Returns configured routeable models.
    #[must_use]
    pub fn models(&self) -> &[RouteableModel] {
        &self.models
    }

    /// Returns configured routing rules.
    #[must_use]
    pub fn rules(&self) -> &[RoutingRule] {
        &self.rules
    }

    /// Selects a model for a chat completion request.
    ///
    /// A request model other than `auto` or `brouter/auto`, and not starting with
    /// `group:` or `profile:`, restricts selection to the configured model with
    /// that ID. The router does not itself resolve groups or profiles from the
    /// model name.
    ///
    /// Input tokens are estimated from message text alone, so tool definitions,
    /// tool calls, and images do not count toward the context a model must fit.
    ///
    /// # Errors
    ///
    /// Returns [`RouterError::NoCandidate`] when no model that the request allows
    /// is eligible: it must have the required capabilities, attributes, and
    /// context window, and be local if the objective is local-only. Returns
    /// [`RouterError::OverBudget`] when all eligible models cost too much.
    pub fn route_chat(
        &self,
        request: &ChatCompletionRequest,
        is_first_message: bool,
    ) -> Result<RoutingDecision, RouterError> {
        self.route_chat_for_models(request, is_first_message, None)
    }

    /// Selects a model for a chat completion request from a restricted model set.
    ///
    /// When `allowed_models` is `Some`, it replaces any restriction implied by the
    /// request's model name. `None` behaves like [`Self::route_chat`].
    ///
    /// # Errors
    ///
    /// Returns an error when no allowed configured model satisfies the request.
    pub fn route_chat_for_models(
        &self,
        request: &ChatCompletionRequest,
        is_first_message: bool,
        allowed_models: Option<&[ModelId]>,
    ) -> Result<RoutingDecision, RouterError> {
        self.route_chat_with_options(
            request,
            is_first_message,
            RoutingOptions {
                allowed_models: allowed_models.map(<[ModelId]>::to_vec),
                profile: None,
                preference: None,
                session_context_tokens: None,
                session_rules: Vec::new(),
                dynamic_policy_effects: Vec::new(),
            },
        )
    }

    /// Selects a model using explicit routing options.
    ///
    /// The objective comes from the preference if set, otherwise from the
    /// profile, otherwise from matching rules or the router's default. A profile
    /// name that is not configured is ignored.
    ///
    /// # Errors
    ///
    /// Returns an error when no configured model satisfies the request and
    /// routing options.
    pub fn route_chat_with_options(
        &self,
        request: &ChatCompletionRequest,
        is_first_message: bool,
        options: RoutingOptions,
    ) -> Result<RoutingDecision, RouterError> {
        let prompt_text = request_prompt_text(request);
        let latest_user = latest_user_message(request);
        let classification_text = latest_user
            .as_ref()
            .map_or(prompt_text.as_str(), |(_, text)| text.as_str());
        let mut features =
            analyze_prompt_texts(classification_text, &prompt_text, request, is_first_message);
        let profile = self.profile(&options);
        let latest = RuleText::new(
            latest_user.as_ref().map(|(index, _)| (*index, "user")),
            classification_text,
        );
        let conversation = if self.rules.iter().any(|rule| rule.whole_conversation) {
            conversation_texts(request)
        } else {
            Vec::new()
        };
        let rule_objective = self.apply_rules(
            &latest,
            &conversation,
            &options.session_rules,
            &mut features,
        );
        let objective = options.preference.map_or_else(
            || {
                profile
                    .and_then(|profile| profile.objective)
                    .unwrap_or(rule_objective)
            },
            preference_objective,
        );
        if let Some(preference) = options.preference {
            apply_routing_preference(preference, &mut features);
        }
        apply_context_policy(
            &mut features,
            profile
                .and_then(|profile| profile.context_policy)
                .unwrap_or(self.context_policy),
            options.session_context_tokens,
        );
        let explicit_model = if options.allowed_models.is_none() && !is_auto_model(&request.model) {
            Some(vec![ModelId::new(request.model.clone())])
        } else {
            None
        };
        let allowed_models = options.allowed_models.or(explicit_model);
        self.route_features_with_objective(
            features,
            objective,
            allowed_models.as_deref(),
            profile,
            &options.dynamic_policy_effects,
        )
    }

    fn profile(&self, options: &RoutingOptions) -> Option<&RoutingProfile> {
        self.profiles.get(options.profile.as_deref()?)
    }

    /// Returns why a model may not get a request at all, whatever it can do.
    ///
    /// This covers what restricts where the request goes: the allowed models of
    /// `options`, the profile, the account state, a local-only route and required
    /// attributes. It does not cover a restriction by the model name of the
    /// request, the context window, capabilities other than local, or cost.
    /// `decision` and `options` are those of the request.
    #[must_use]
    pub fn policy_exclusion(
        &self,
        model: &RouteableModel,
        decision: &RoutingDecision,
        options: &RoutingOptions,
    ) -> Option<String> {
        policy_exclusion_reason(
            model,
            &decision.features,
            decision.objective,
            options.allowed_models.as_deref(),
            self.profile(options),
            &options.dynamic_policy_effects,
        )
    }

    /// Returns why the prompt of a request may not go to a model that the user has
    /// chosen for another purpose, such as judging.
    ///
    /// This covers the profile, the account state and a local-only route. The model
    /// group that a request asks for and the attributes that a rule requires only say
    /// which model shall answer it, so they do not count.
    #[must_use]
    pub fn prompt_exclusion(
        &self,
        model: &RouteableModel,
        decision: &RoutingDecision,
        options: &RoutingOptions,
    ) -> Option<String> {
        prompt_exclusion_reason(
            model,
            &decision.features,
            decision.objective,
            self.profile(options),
            &options.dynamic_policy_effects,
        )
    }

    /// Selects a model for precomputed prompt features.
    ///
    /// Routing rules are matched against an empty prompt, and
    /// `required_context_tokens` is recomputed from the estimated token counts
    /// using the router's context policy.
    ///
    /// # Errors
    ///
    /// Returns [`RouterError::NoCandidate`] when no configured model is eligible:
    /// it must have the required capabilities, attributes, and context window,
    /// and be local if the objective is local-only. Returns
    /// [`RouterError::OverBudget`] when all eligible models cost too much.
    pub fn route_features(&self, features: PromptFeatures) -> Result<RoutingDecision, RouterError> {
        let mut features = features;
        let prompt = RuleText {
            message: None,
            lower: String::new(),
            intent: features.intent.into(),
        };
        let objective = self.apply_rules(&prompt, &[], &[], &mut features);
        apply_context_policy(&mut features, self.context_policy, None);
        self.route_features_with_objective(features, objective, None, None, &[])
    }

    fn route_features_with_objective(
        &self,
        features: PromptFeatures,
        objective: RoutingObjective,
        allowed_models: Option<&[ModelId]>,
        profile: Option<&RoutingProfile>,
        dynamic_policy_effects: &[DynamicPolicyEffect],
    ) -> Result<RoutingDecision, RouterError> {
        let (mut candidates, excluded_candidates, over_budget) = self.scored_candidates(
            &features,
            objective,
            allowed_models,
            profile,
            dynamic_policy_effects,
        );
        candidates.sort_by(compare_candidate_scores);
        let selected = candidates.first().ok_or_else(|| {
            if over_budget {
                RouterError::OverBudget
            } else {
                RouterError::NoCandidate {
                    rules: self.limiting_rules(&features),
                }
            }
        })?;
        let selected_model = selected.model_id.clone();
        let reasons = selected.reasons.clone();
        Ok(RoutingDecision {
            selected_model,
            objective,
            features,
            reasons,
            candidates,
            excluded_candidates,
            request_controls: brouter_router_models::SelectedRequestControls::default(),
            reasoning: None,
        })
    }

    /// Describes the matching rules that require something of the model.
    fn limiting_rules(&self, features: &PromptFeatures) -> Vec<String> {
        self.rules
            .iter()
            .filter(|rule| {
                rule.objective == Some(RoutingObjective::LocalOnly)
                    || !rule.require_capabilities.is_empty()
                    || !rule.require_attributes.is_empty()
            })
            .filter(|rule| features.matched_rules.contains(&rule.name))
            .map(|rule| {
                let name = &rule.name;
                let message = features
                    .matched_messages
                    .iter()
                    .find(|matched| matched.rule == *name);
                if let Some(MatchedMessage { index, role, .. }) = message {
                    format!("rule {name:?}, which matched message {index} ({role})")
                } else if features.session_rules.contains(name) {
                    format!("rule {name:?}, which matched earlier in this session")
                } else {
                    format!("rule {name:?}")
                }
            })
            .collect()
    }

    /// Returns the candidates, the excluded models, and whether a model was
    /// excluded for its cost alone.
    fn scored_candidates(
        &self,
        features: &PromptFeatures,
        objective: RoutingObjective,
        allowed_models: Option<&[ModelId]>,
        profile: Option<&RoutingProfile>,
        dynamic_policy_effects: &[DynamicPolicyEffect],
    ) -> (Vec<ScoredCandidate>, Vec<ExcludedCandidate>, bool) {
        let mut candidates = Vec::new();
        let mut excluded = Vec::new();
        let mut over_budget = false;
        for model in &self.models {
            if let Some(reason) = candidate_exclusion_reason(
                model,
                features,
                objective,
                allowed_models,
                profile,
                dynamic_policy_effects,
            ) {
                excluded.push(ExcludedCandidate {
                    model_id: model.id.clone(),
                    reason,
                });
                continue;
            }
            let mut candidate = score_model(model, features, objective, self.weights);
            if let Some(limit) = model.max_estimated_cost
                && candidate.estimated_cost > limit
            {
                over_budget = true;
                excluded.push(ExcludedCandidate {
                    model_id: model.id.clone(),
                    reason: format!(
                        "estimated cost ${} exceeds the configured limit of ${limit}",
                        candidate.estimated_cost
                    ),
                });
                continue;
            }
            apply_soft_denies(model, profile, self.weights, &mut candidate);
            apply_dynamic_penalties(model, dynamic_policy_effects, &mut candidate);
            candidates.push(candidate);
        }
        (candidates, excluded, over_budget)
    }

    /// Applies the rules that match `latest`. A rule that checks the whole conversation
    /// also applies if it matches one of `conversation` or is in `session_rules`.
    fn apply_rules(
        &self,
        latest: &RuleText<'_>,
        conversation: &[RuleText<'_>],
        session_rules: &[String],
        features: &mut PromptFeatures,
    ) -> RoutingObjective {
        let mut objective = self.objective;
        for rule in &self.rules {
            let earlier = if rule.whole_conversation {
                conversation
            } else {
                &[]
            };
            let matched = earlier
                .iter()
                .chain([latest])
                .find(|text| rule_matches(rule, text));
            if matched.is_none() {
                if !rule.whole_conversation || !session_rules.contains(&rule.name) {
                    continue;
                }
                features.session_rules.push(rule.name.clone());
            }
            features.matched_rules.push(rule.name.clone());
            let has_condition = !rule.when_contains.is_empty() || rule.intent.is_some();
            let message = matched.and_then(|text| text.message);
            if let Some((index, role)) = message.filter(|_| has_condition) {
                features.matched_messages.push(MatchedMessage {
                    rule: rule.name.clone(),
                    index,
                    role: role.to_lowercase(),
                });
            }
            append_unique_capabilities(
                &mut features.required_capabilities,
                &rule.require_capabilities,
            );
            append_unique_capabilities(
                &mut features.preferred_capabilities,
                &rule.prefer_capabilities,
            );
            append_attributes(&mut features.required_attributes, &rule.require_attributes);
            append_attributes(&mut features.preferred_attributes, &rule.prefer_attributes);
            if let Some(rule_objective) = rule.objective {
                objective = rule_objective;
                // A preference, a profile or a later rule can replace the objective,
                // but shall not send elsewhere what this rule keeps local. Without a
                // condition the rule only sets a default, which they may replace.
                if rule_objective == RoutingObjective::LocalOnly && has_condition {
                    append_unique_capabilities(
                        &mut features.required_capabilities,
                        &[ModelCapability::Local],
                    );
                }
            }
        }
        features
            .preferred_attributes
            .entry("latency_class".to_string())
            .or_insert_with(|| "standard".to_string());
        features
            .preferred_attributes
            .entry("reasoning_effort".to_string())
            .or_insert_with(|| reasoning_attribute(features.reasoning).to_string());
        objective
    }
}

/// Extracts prompt features from a chat request.
#[must_use]
pub fn analyze_chat_request(
    request: &ChatCompletionRequest,
    is_first_message: bool,
) -> PromptFeatures {
    let prompt_text = request_prompt_text(request);
    let latest_user = latest_user_message(request);
    let classification_text = latest_user
        .as_ref()
        .map_or(prompt_text.as_str(), |(_, text)| text.as_str());
    analyze_prompt_texts(classification_text, &prompt_text, request, is_first_message)
}

/// Returns the text that a request is classified by: the latest user message or,
/// if that has no text, all messages.
#[must_use]
pub fn deciding_prompt_text(request: &ChatCompletionRequest) -> String {
    latest_user_message(request).map_or_else(|| request_prompt_text(request), |(_, text)| text)
}

const fn preference_objective(preference: RoutingPreference) -> RoutingObjective {
    match preference {
        RoutingPreference::Balanced => RoutingObjective::Balanced,
        RoutingPreference::Stronger => RoutingObjective::Strongest,
        RoutingPreference::Faster => RoutingObjective::Fastest,
        RoutingPreference::Cheaper
        | RoutingPreference::Slower
        | RoutingPreference::ConserveQuota => RoutingObjective::Cheapest,
        RoutingPreference::Local => RoutingObjective::LocalOnly,
    }
}

fn apply_routing_preference(preference: RoutingPreference, features: &mut PromptFeatures) {
    match preference {
        RoutingPreference::Balanced => {}
        RoutingPreference::Stronger => {
            append_unique_capabilities(
                &mut features.preferred_capabilities,
                &[ModelCapability::Reasoning],
            );
            features
                .preferred_attributes
                .insert("reasoning_effort".to_string(), "high".to_string());
        }
        RoutingPreference::Faster => {
            features
                .preferred_attributes
                .insert("latency_class".to_string(), "priority".to_string());
        }
        RoutingPreference::Cheaper
        | RoutingPreference::Slower
        | RoutingPreference::ConserveQuota => {
            features
                .preferred_attributes
                .insert("latency_class".to_string(), "standard".to_string());
        }
        RoutingPreference::Local => {
            append_unique_capabilities(
                &mut features.required_capabilities,
                &[ModelCapability::Local],
            );
        }
    }
}

fn is_auto_model(model: &str) -> bool {
    matches!(model, "auto" | "brouter/auto")
        || model.starts_with("group:")
        || model.starts_with("profile:")
}

fn request_prompt_text(request: &ChatCompletionRequest) -> String {
    request
        .messages
        .iter()
        .map(|message| message.content.as_text())
        .collect::<Vec<_>>()
        .join("\n")
}

/// Returns the index and text of the latest user message, unless it has no text.
fn latest_user_message(request: &ChatCompletionRequest) -> Option<(usize, String)> {
    request
        .messages
        .iter()
        .enumerate()
        .rev()
        .find(|(_, message)| message.role.eq_ignore_ascii_case("user"))
        .map(|(index, message)| (index, message.content.as_text()))
        .filter(|(_, text)| !text.is_empty())
}

/// A text that routing rules are matched against. It is prepared once for all rules,
/// so that a long conversation stays cheap to match.
struct RuleText<'a> {
    /// Index and role of the message; `None` for all messages together.
    message: Option<(usize, &'a str)>,
    lower: String,
    intent: OnceCell<PromptIntent>,
}

impl<'a> RuleText<'a> {
    fn new(message: Option<(usize, &'a str)>, text: &str) -> Self {
        Self {
            message,
            lower: text.to_lowercase(),
            intent: OnceCell::new(),
        }
    }

    fn intent(&self) -> PromptIntent {
        *self.intent.get_or_init(|| detect_intent(&self.lower))
    }
}

/// Returns the messages of a request, oldest first. It leaves out the system and
/// developer messages that it starts with: they are the instructions of the client, not
/// part of the conversation. Later ones can hold a summary of it.
fn conversation_texts(request: &ChatCompletionRequest) -> Vec<RuleText<'_>> {
    request
        .messages
        .iter()
        .enumerate()
        .skip_while(|(_, message)| {
            ["system", "developer"]
                .iter()
                .any(|role| message.role.eq_ignore_ascii_case(role))
        })
        .map(|(index, message)| {
            RuleText::new(Some((index, &message.role)), &conversation_text(message))
        })
        .collect()
}

/// Returns all that a message says: its text, documents, refusal and reasoning, and the
/// arguments of its tool calls.
fn conversation_text(message: &ChatMessage) -> String {
    let mut texts = Vec::new();
    match &message.content {
        MessageContent::Text(text) => texts.push(text.clone()),
        MessageContent::Parts(parts) => parts
            .iter()
            .for_each(|part| collect_texts(part, &mut texts)),
        MessageContent::Null => {}
    }
    for field in [
        "refusal",
        "reasoning_content",
        "reasoning",
        "reasoning_details",
    ] {
        if let Some(value) = message.extra.get(field) {
            collect_texts(value, &mut texts);
        }
    }
    let calls = message.tool_calls.iter().flatten();
    let arguments = calls
        .filter_map(|call| {
            call.pointer("/function/arguments")
                .or_else(|| call.pointer("/custom/input"))
        })
        .chain(
            message
                .extra
                .get("function_call")
                .and_then(|call| call.get("arguments")),
        );
    texts.extend(arguments.map(arguments_text));
    texts.join("\n")
}

/// Adds the texts of a content part or of a reasoning field, but no encoded data.
fn collect_texts(value: &Value, texts: &mut Vec<String>) {
    match value {
        Value::String(text) => texts.push(text.clone()),
        Value::Array(values) => values.iter().for_each(|value| collect_texts(value, texts)),
        Value::Object(object) => {
            for key in [
                "title", "context", "text", "refusal", "thinking", "summary", "content", "source",
            ] {
                if let Some(value) = object.get(key) {
                    collect_texts(value, texts);
                }
            }
            // The source of a plain text document.
            if object.get("type").is_some_and(|kind| kind == "text")
                && let Some(Value::String(data)) = object.get("data")
            {
                texts.push(data.clone());
            }
        }
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
}

/// Returns the arguments of a tool call. JSON is written anew, as the client may have
/// escaped letters in it.
fn arguments_text(arguments: &Value) -> String {
    arguments.as_str().map_or_else(
        || arguments.to_string(),
        |text| {
            serde_json::from_str::<Value>(text)
                .map_or_else(|_| text.to_string(), |value| value.to_string())
        },
    )
}

fn analyze_prompt_texts(
    classification_prompt: &str,
    token_prompt: &str,
    request: &ChatCompletionRequest,
    is_first_message: bool,
) -> PromptFeatures {
    let lower_prompt = classification_prompt.to_lowercase();
    let intent = detect_intent(&lower_prompt);
    let reasoning = request.reasoning_effort.map_or_else(
        || detect_reasoning(&lower_prompt, intent, is_first_message),
        reasoning_level,
    );
    let mut required_capabilities = required_capabilities(intent, reasoning);
    if request
        .tools
        .as_ref()
        .is_some_and(|tools| !tools.is_empty())
    {
        required_capabilities.push(ModelCapability::Tools);
    }
    if request.response_format.is_some() {
        required_capabilities.push(ModelCapability::Json);
    }

    let estimated_input_tokens = estimate_tokens(token_prompt);
    let estimated_output_tokens = request.output_token_limit().unwrap_or(1_024);

    PromptFeatures {
        intent,
        reasoning,
        original_prompt: token_prompt.to_string(),
        estimated_input_tokens,
        estimated_output_tokens,
        required_context_tokens: estimated_input_tokens.saturating_add(estimated_output_tokens),
        required_capabilities,
        preferred_capabilities: Vec::new(),
        required_attributes: BTreeMap::new(),
        preferred_attributes: BTreeMap::new(),
        matched_rules: Vec::new(),
        matched_messages: Vec::new(),
        session_rules: Vec::new(),
        is_first_message,
    }
}

fn detect_intent(prompt: &str) -> PromptIntent {
    if contains_any(
        prompt,
        &["debug", "stack trace", "error:", "exception", "panic"],
    ) {
        PromptIntent::Debugging
    } else if contains_any(
        prompt,
        &["code", "rust", "typescript", "function", "compile"],
    ) {
        PromptIntent::Coding
    } else if contains_any(prompt, &["summarize", "summary", "tl;dr"]) {
        PromptIntent::Summarization
    } else if contains_any(prompt, &["extract", "parse", "json", "schema"]) {
        PromptIntent::Extraction
    } else if contains_any(prompt, &["plan", "architecture", "design", "roadmap"]) {
        PromptIntent::Planning
    } else if contains_any(prompt, &["poem", "story", "creative", "rewrite"]) {
        PromptIntent::Creative
    } else if contains_any(prompt, &["calculate", "proof", "equation", "math"]) {
        PromptIntent::Math
    } else if contains_any(prompt, &["tool", "agent", "workflow", "execute"]) {
        PromptIntent::Agentic
    } else {
        PromptIntent::General
    }
}

const fn reasoning_attribute(reasoning: ReasoningLevel) -> &'static str {
    match reasoning {
        ReasoningLevel::Low => "low",
        ReasoningLevel::Medium => "medium",
        ReasoningLevel::High => "high",
    }
}

fn detect_reasoning(prompt: &str, intent: PromptIntent, is_first_message: bool) -> ReasoningLevel {
    if contains_any(
        prompt,
        &[
            "deeply reason",
            "complex",
            "architecture",
            "prove",
            "root cause",
            "tradeoff",
        ],
    ) || matches!(intent, PromptIntent::Math | PromptIntent::Planning)
    {
        ReasoningLevel::High
    } else if is_first_message
        || matches!(
            intent,
            PromptIntent::Coding | PromptIntent::Debugging | PromptIntent::Agentic
        )
    {
        ReasoningLevel::Medium
    } else {
        ReasoningLevel::Low
    }
}

const fn reasoning_level(effort: ReasoningEffort) -> ReasoningLevel {
    match effort {
        ReasoningEffort::None | ReasoningEffort::Minimal | ReasoningEffort::Low => {
            ReasoningLevel::Low
        }
        ReasoningEffort::Medium => ReasoningLevel::Medium,
        ReasoningEffort::High | ReasoningEffort::Max => ReasoningLevel::High,
    }
}

fn required_capabilities(intent: PromptIntent, reasoning: ReasoningLevel) -> Vec<ModelCapability> {
    let mut capabilities = vec![ModelCapability::Chat];
    if matches!(intent, PromptIntent::Coding | PromptIntent::Debugging) {
        capabilities.push(ModelCapability::Code);
    }
    if matches!(reasoning, ReasoningLevel::High) {
        capabilities.push(ModelCapability::Reasoning);
    }
    capabilities
}

fn rule_matches(rule: &RoutingRule, text: &RuleText<'_>) -> bool {
    let contains_matches = rule.when_contains.is_empty()
        || rule
            .when_contains
            .iter()
            .any(|needle| text.lower.contains(needle));
    contains_matches && rule.intent.is_none_or(|intent| intent == text.intent())
}

fn append_unique_capabilities(
    capabilities: &mut Vec<ModelCapability>,
    additions: &[ModelCapability],
) {
    for capability in additions {
        if !capabilities.contains(capability) {
            capabilities.push(*capability);
        }
    }
}

fn append_attributes(
    attributes: &mut BTreeMap<String, String>,
    additions: &BTreeMap<String, String>,
) {
    for (key, value) in additions {
        attributes
            .entry(key.clone())
            .or_insert_with(|| value.clone());
    }
}

fn contains_any(prompt: &str, needles: &[&str]) -> bool {
    needles.iter().any(|needle| prompt.contains(needle))
}

fn estimate_tokens(prompt: &str) -> u32 {
    let char_count = prompt.chars().count();
    let token_estimate = char_count.saturating_add(3) / 4;
    u32::try_from(token_estimate).unwrap_or(u32::MAX)
}

fn apply_context_policy(
    features: &mut PromptFeatures,
    context_policy: ContextPolicy,
    session_context_tokens: Option<u32>,
) {
    let current_requirement = features
        .estimated_input_tokens
        .saturating_add(features.estimated_output_tokens);
    let current_requirement =
        add_safety_margin(current_requirement, context_policy.safety_margin_ratio);
    let session_requirement = if context_policy.preserve_session_context_floor
        && !context_policy.allow_context_downgrade
    {
        session_context_tokens.unwrap_or_default()
    } else {
        0
    };
    features.required_context_tokens = current_requirement.max(session_requirement);
}

#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn add_safety_margin(tokens: u32, margin_ratio: f64) -> u32 {
    if !margin_ratio.is_finite() || margin_ratio <= 0.0 {
        return tokens;
    }
    let multiplier = 1.0 + margin_ratio;
    if multiplier >= f64::from(u32::MAX) {
        return u32::MAX;
    }
    let with_margin = (f64::from(tokens) * multiplier).ceil();
    if with_margin >= f64::from(u32::MAX) {
        u32::MAX
    } else {
        with_margin as u32
    }
}

/// Returns why a model may not get the request, whatever it can do.
fn policy_exclusion_reason(
    model: &RouteableModel,
    features: &PromptFeatures,
    objective: RoutingObjective,
    allowed_models: Option<&[ModelId]>,
    profile: Option<&RoutingProfile>,
    dynamic_policy_effects: &[DynamicPolicyEffect],
) -> Option<String> {
    if allowed_models.is_some_and(|allowed| !allowed.contains(&model.id)) {
        return Some("not in requested model group or allowlist".to_string());
    }
    let prompt =
        prompt_exclusion_reason(model, features, objective, profile, dynamic_policy_effects);
    if prompt.is_some() {
        return prompt;
    }
    if !attributes_match(&model.attributes, &features.required_attributes) {
        return Some("missing required routing attributes".to_string());
    }
    None
}

/// Returns why the prompt may not go to a model, whichever model shall answer it.
fn prompt_exclusion_reason(
    model: &RouteableModel,
    features: &PromptFeatures,
    objective: RoutingObjective,
    profile: Option<&RoutingProfile>,
    dynamic_policy_effects: &[DynamicPolicyEffect],
) -> Option<String> {
    if let Some(profile) = profile
        && !profile.allow.is_empty()
        && !profile
            .allow
            .iter()
            .any(|selector| selector_matches_model(selector, model))
    {
        return Some("not allowed by routing profile".to_string());
    }
    if let Some(deny) = hard_matching_deny(profile, model) {
        return Some(format!("denied by routing profile: {}", deny.reason));
    }
    if let Some(reason) = dynamic_exclusion_reason(model, dynamic_policy_effects) {
        return Some(reason);
    }
    if objective == RoutingObjective::LocalOnly && !model.has_capability(ModelCapability::Local) {
        return Some("local-only objective requires local capability".to_string());
    }
    if features
        .required_capabilities
        .contains(&ModelCapability::Local)
        && !model.has_capability(ModelCapability::Local)
    {
        return Some("missing required capability Local".to_string());
    }
    None
}

fn candidate_exclusion_reason(
    model: &RouteableModel,
    features: &PromptFeatures,
    objective: RoutingObjective,
    allowed_models: Option<&[ModelId]>,
    profile: Option<&RoutingProfile>,
    dynamic_policy_effects: &[DynamicPolicyEffect],
) -> Option<String> {
    let policy = policy_exclusion_reason(
        model,
        features,
        objective,
        allowed_models,
        profile,
        dynamic_policy_effects,
    );
    if policy.is_some() {
        return policy;
    }
    if model.context_window < features.required_context_tokens {
        return Some(format!(
            "context_window {} below required context {}",
            model.context_window, features.required_context_tokens
        ));
    }
    if let Some(capability) = features
        .required_capabilities
        .iter()
        .find(|capability| !model.has_capability(**capability))
    {
        return Some(format!("missing required capability {capability:?}"));
    }
    None
}

fn hard_matching_deny<'a>(
    profile: Option<&'a RoutingProfile>,
    model: &RouteableModel,
) -> Option<&'a CandidateDenyRule> {
    profile.and_then(|profile| {
        profile
            .deny
            .iter()
            .find(|deny| deny.hard && selector_matches_model(&deny.selector, model))
    })
}

fn selector_matches_model(selector: &CandidateSelector, model: &RouteableModel) -> bool {
    selector.unknown_capabilities.is_empty()
        && (selector.models.is_empty() || selector.models.contains(&model.id))
        && (selector.upstream_models.is_empty()
            || selector.upstream_models.contains(&model.upstream_model))
        && (selector.providers.is_empty() || selector.providers.contains(&model.provider))
        && selector
            .capabilities
            .iter()
            .all(|capability| model.has_capability(*capability))
        && attributes_match(&model.attributes, &selector.attributes)
}

fn dynamic_exclusion_reason(
    model: &RouteableModel,
    effects: &[DynamicPolicyEffect],
) -> Option<String> {
    effects.iter().find_map(|effect| match effect {
        DynamicPolicyEffect::Exclude { selector, reason }
            if resource_selector_matches_model(selector, model) =>
        {
            Some(reason.clone())
        }
        DynamicPolicyEffect::DisableAttribute {
            selector,
            key,
            value,
            reason,
        } if resource_selector_matches_model(selector, model)
            && model.attributes.get(key) == Some(value) =>
        {
            Some(reason.clone())
        }
        _ => None,
    })
}

fn resource_selector_matches_model(selector: &ResourceSelector, model: &RouteableModel) -> bool {
    (selector.providers.is_empty() || selector.providers.contains(&model.provider))
        && (selector.upstream_models.is_empty()
            || selector.upstream_models.contains(&model.upstream_model))
        && (selector.configured_models.is_empty() || selector.configured_models.contains(&model.id))
        && selector
            .capabilities
            .iter()
            .all(|capability| model.has_capability(*capability))
        && attributes_match(&model.attributes, &selector.attributes)
}

fn apply_soft_denies(
    model: &RouteableModel,
    profile: Option<&RoutingProfile>,
    weights: ScoringWeights,
    candidate: &mut ScoredCandidate,
) {
    let Some(profile) = profile else {
        return;
    };
    for deny in &profile.deny {
        if deny.hard || !selector_matches_model(&deny.selector, model) {
            continue;
        }
        let penalty = deny.penalty.unwrap_or(weights.policy_penalty);
        candidate.score -= penalty;
        candidate
            .reasons
            .push(format!("soft-deny penalty {penalty}: {}", deny.reason));
    }
}

fn score_model(
    model: &RouteableModel,
    features: &PromptFeatures,
    objective: RoutingObjective,
    weights: ScoringWeights,
) -> ScoredCandidate {
    let estimated_cost = estimate_cost(model, features);
    let mut score = base_quality_score(model, features, weights);
    let mut reasons = vec![format!("quality score {}", model.quality)];
    if has_negative_cost_metadata(model) {
        reasons.push("ignored negative cost metadata".to_string());
    } else if !model.metadata.has_known_price {
        reasons.push("price unknown, so the estimated cost is too low".to_string());
    }

    apply_objective(
        model,
        objective,
        estimated_cost,
        weights,
        &mut score,
        &mut reasons,
    );
    apply_preferred_capabilities(model, features, weights, &mut score, &mut reasons);
    apply_preferred_attributes(model, features, weights, &mut score, &mut reasons);
    apply_session_bias(features, weights, &mut score, &mut reasons);

    ScoredCandidate {
        model_id: model.id.clone(),
        origin: candidate_origin(model, features),
        score,
        estimated_cost,
        reasons,
        capabilities: model.capabilities.clone(),
        provider: model.provider.to_string(),
        quality: model.quality,
        attributes: model.attributes.clone(),
        display_badges: model.display_badges.clone(),
        metadata: model.metadata.clone(),
    }
}

fn base_quality_score(
    model: &RouteableModel,
    features: &PromptFeatures,
    weights: ScoringWeights,
) -> f64 {
    let mut score = f64::from(model.quality) * weights.quality_weight;
    if model.has_capability(ModelCapability::Code)
        && matches!(
            features.intent,
            PromptIntent::Coding | PromptIntent::Debugging
        )
    {
        score += weights.code_bonus;
    }
    if model.has_capability(ModelCapability::Reasoning)
        && matches!(features.reasoning, ReasoningLevel::High)
    {
        score += weights.reasoning_bonus;
    }
    score
}

fn apply_objective(
    model: &RouteableModel,
    objective: RoutingObjective,
    estimated_cost: f64,
    weights: ScoringWeights,
    score: &mut f64,
    reasons: &mut Vec<String>,
) {
    match objective {
        RoutingObjective::Cheapest => {
            *score = estimated_cost.mul_add(-weights.cheapest_cost_weight, *score);
            reasons.push("cheapest objective penalized cost".to_string());
        }
        RoutingObjective::Fastest => {
            if model.has_capability(ModelCapability::Local) {
                *score += weights.local_bonus;
                reasons.push("fastest objective preferred local model".to_string());
            }
        }
        RoutingObjective::Strongest => {
            *score = f64::from(model.quality).mul_add(weights.strongest_quality_weight, *score);
            reasons.push("strongest objective boosted quality".to_string());
        }
        RoutingObjective::LocalOnly => {
            *score += weights.local_bonus / 2.0;
            reasons.push("local-only objective matched local model".to_string());
        }
        RoutingObjective::Balanced => {
            *score = estimated_cost.mul_add(-weights.balanced_cost_weight, *score);
            reasons.push("balanced objective considered cost".to_string());
        }
    }
}

fn apply_preferred_capabilities(
    model: &RouteableModel,
    features: &PromptFeatures,
    weights: ScoringWeights,
    score: &mut f64,
    reasons: &mut Vec<String>,
) {
    for capability in &features.preferred_capabilities {
        if model.has_capability(*capability) {
            *score += weights.reasoning_bonus / 2.0;
            reasons.push(format!("matched preferred capability {capability:?}"));
        }
    }
}

fn apply_preferred_attributes(
    model: &RouteableModel,
    features: &PromptFeatures,
    weights: ScoringWeights,
    score: &mut f64,
    reasons: &mut Vec<String>,
) {
    for (key, value) in &features.preferred_attributes {
        if model.attributes.get(key) == Some(value) {
            *score += weights.reasoning_bonus / 4.0;
            reasons.push(format!("matched preferred attribute {key}={value}"));
        }
    }
}

fn apply_dynamic_penalties(
    model: &RouteableModel,
    effects: &[DynamicPolicyEffect],
    candidate: &mut ScoredCandidate,
) {
    for effect in effects {
        if let DynamicPolicyEffect::Penalize {
            selector,
            penalty,
            reason,
        } = effect
            && resource_selector_matches_model(selector, model)
        {
            candidate.score -= *penalty;
            candidate
                .reasons
                .push(format!("dynamic policy penalty {penalty}: {reason}"));
        }
    }
}

fn attributes_match(
    model_attributes: &BTreeMap<String, String>,
    required_attributes: &BTreeMap<String, String>,
) -> bool {
    required_attributes
        .iter()
        .all(|(key, value)| model_attributes.get(key) == Some(value))
}

fn apply_session_bias(
    features: &PromptFeatures,
    weights: ScoringWeights,
    score: &mut f64,
    reasons: &mut Vec<String>,
) {
    if features.is_first_message && features.reasoning >= ReasoningLevel::Medium {
        *score += weights.first_message_reasoning_bonus;
        reasons.push("first complex message favored stronger model".to_string());
    }
}

fn estimate_cost(model: &RouteableModel, features: &PromptFeatures) -> f64 {
    cost_of_tokens(
        model,
        features.estimated_input_tokens,
        features.estimated_output_tokens,
    )
}

fn cost_of_tokens(model: &RouteableModel, input_tokens: u32, output_tokens: u32) -> f64 {
    let input_cost_per_million = model.input_cost_per_million.max(0.0);
    let output_cost_per_million = model.output_cost_per_million.max(0.0);
    let input_cost = f64::from(input_tokens) / 1_000_000.0 * input_cost_per_million;
    let output_cost = f64::from(output_tokens) / 1_000_000.0 * output_cost_per_million;
    (input_cost + output_cost).max(0.0)
}

fn has_negative_cost_metadata(model: &RouteableModel) -> bool {
    model.input_cost_per_million < 0.0 || model.output_cost_per_million < 0.0
}

fn candidate_origin(model: &RouteableModel, features: &PromptFeatures) -> CandidateOrigin {
    let has = |attribute: &str| {
        model
            .attributes
            .get(attribute)
            .is_some_and(|value| value == "true")
    };
    if !has("discovered") {
        CandidateOrigin::Configured
    } else if has("guessed_code")
        && features
            .required_capabilities
            .contains(&ModelCapability::Code)
    {
        CandidateOrigin::Guessed
    } else {
        CandidateOrigin::Discovered
    }
}

/// Orders the best candidate first. A model that the user did not configure comes after
/// all that they did, as it is there to fill gaps.
fn compare_candidate_scores(left: &ScoredCandidate, right: &ScoredCandidate) -> Ordering {
    left.origin
        .cmp(&right.origin)
        .then_with(|| {
            right
                .score
                .partial_cmp(&left.score)
                .unwrap_or(Ordering::Equal)
        })
        .then_with(|| left.estimated_cost.total_cmp(&right.estimated_cost))
        .then_with(|| left.model_id.cmp(&right.model_id))
}

#[cfg(test)]
mod tests {
    use brouter_provider_models::{ModelId, ProviderId};
    use serde_json::json;

    use super::*;

    #[test]
    fn chooses_code_model_for_rust_prompt() {
        let router = Router::new(test_models(), RoutingObjective::Balanced);
        let decision = router
            .route_chat(&chat_request("debug this Rust compile error"), true)
            .expect("router should choose a model");

        assert_eq!(decision.selected_model, ModelId::new("coder"));
    }

    #[test]
    fn rule_can_force_local_only_for_private_prompts() {
        let router = Router::new_with_rules(
            test_models(),
            RoutingObjective::Balanced,
            ScoringWeights::default(),
            vec![RoutingRule {
                name: "private-local".to_string(),
                when_contains: vec!["secret".to_string()],
                intent: None,
                whole_conversation: false,
                objective: Some(RoutingObjective::LocalOnly),
                prefer_capabilities: Vec::new(),
                require_capabilities: vec![ModelCapability::Local],
                prefer_attributes: BTreeMap::new(),
                require_attributes: BTreeMap::new(),
                llm_judge: false,
            }],
        );

        let decision = router
            .route_chat(&chat_request("summarize this secret"), true)
            .expect("router should choose local model");

        assert_eq!(decision.selected_model, ModelId::new("general"));
        assert_eq!(decision.objective, RoutingObjective::LocalOnly);
        assert_eq!(decision.features.matched_rules, vec!["private-local"]);
    }

    #[test]
    fn latest_user_message_drives_intent_over_system_context() {
        let router = Router::new_with_rules(
            priority_lane_models(),
            RoutingObjective::Balanced,
            ScoringWeights::default(),
            vec![RoutingRule {
                name: "planning-priority".to_string(),
                when_contains: Vec::new(),
                intent: Some(PromptIntent::Planning),
                whole_conversation: false,
                objective: None,
                prefer_capabilities: Vec::new(),
                require_capabilities: Vec::new(),
                prefer_attributes: BTreeMap::from([(
                    "latency_class".to_string(),
                    "priority".to_string(),
                )]),
                require_attributes: BTreeMap::new(),
                llm_judge: false,
            }],
        );

        let decision = router
            .route_chat(
                &chat_request_with_system("plan debug architecture", "hello"),
                true,
            )
            .expect("router should choose a model");

        assert_eq!(decision.selected_model, ModelId::new("openai_max_strong"));
        assert_eq!(
            decision.features.matched_rules,
            [] as [std::string::String; 0]
        );
    }

    #[test]
    fn explicit_priority_trigger_can_prefer_priority_lane() {
        let router = priority_trigger_router();

        let decision = router
            .route_chat(&chat_request("urgent please answer quickly"), true)
            .expect("router should choose a model");

        assert_eq!(
            decision.selected_model,
            ModelId::new("openai_max_strong_priority")
        );
        assert_eq!(decision.features.matched_rules, vec!["explicit-priority"]);
    }

    #[test]
    fn explicit_priority_trigger_is_not_sticky_across_user_messages() {
        let decision = priority_trigger_router()
            .route_chat(
                &chat_request_with_messages(vec![
                    chat_message("user", "urgent please answer quickly"),
                    chat_message("assistant", "ok"),
                    chat_message("user", "hello"),
                ]),
                false,
            )
            .expect("router should choose a model");

        assert_eq!(decision.selected_model, ModelId::new("openai_max_strong"));
        assert_eq!(
            decision.features.matched_rules,
            [] as [std::string::String; 0]
        );
    }

    fn private_router(conditions: &[&str], intent: Option<PromptIntent>) -> Router {
        Router::new_with_rules(
            test_models(),
            RoutingObjective::Strongest,
            ScoringWeights::default(),
            vec![RoutingRule {
                name: "private".to_string(),
                when_contains: conditions.iter().map(ToString::to_string).collect(),
                intent,
                whole_conversation: true,
                objective: Some(RoutingObjective::LocalOnly),
                prefer_capabilities: Vec::new(),
                require_capabilities: Vec::new(),
                prefer_attributes: BTreeMap::new(),
                require_attributes: BTreeMap::new(),
                llm_judge: false,
            }],
        )
    }

    #[test]
    fn a_conversation_rule_matches_all_but_the_system_prompt() {
        let secret = |role: &str| chat_message(role, "The SECRET is 42");
        let hello = || chat_message("user", "hello");
        for (messages, matched) in [
            (vec![hello()], None),
            (vec![secret("user")], Some((0, "user"))),
            (
                vec![hello(), secret("user"), hello(), secret("user"), hello()],
                Some((1, "user")),
            ),
            (vec![hello(), secret("tool"), hello()], Some((1, "tool"))),
            (vec![hello(), secret("Function")], Some((1, "function"))),
            (
                vec![hello(), secret("assistant"), hello()],
                Some((1, "assistant")),
            ),
            (vec![secret("system"), secret("developer"), hello()], None),
            (
                vec![chat_message("system", "help"), hello(), secret("system")],
                Some((2, "system")),
            ),
        ] {
            let decision = private_router(&["secret"], None)
                .route_chat(&chat_request_with_messages(messages.clone()), false)
                .expect("router should choose a model");

            let expected = matched.map(|(index, role)| MatchedMessage {
                rule: "private".to_string(),
                index,
                role: role.to_string(),
            });
            assert_eq!(
                decision.features.matched_messages,
                expected.into_iter().collect::<Vec<_>>(),
                "{messages:?}"
            );
            let candidates = decision
                .candidates
                .iter()
                .map(|candidate| candidate.model_id.as_str())
                .collect::<Vec<_>>();
            if matched.is_some() {
                assert_eq!(candidates, ["general"], "{messages:?}");
            } else {
                assert_eq!(candidates, ["coder", "general"], "{messages:?}");
            }
        }
    }

    #[test]
    fn one_message_must_meet_all_conditions_of_a_conversation_rule() {
        let is_matched = |messages: &[&str]| {
            let messages = messages.iter().map(|text| chat_message("user", text));
            let request = chat_request_with_messages(messages.collect());
            let decision = private_router(&["secret"], Some(PromptIntent::Creative))
                .route_chat(&request, false)
                .expect("router should choose a model");
            !decision.features.matched_rules.is_empty()
        };

        assert!(is_matched(&["a poem on my secret", "hello"]));
        assert!(!is_matched(&["my secret", "a poem"]));
    }

    #[test]
    fn a_rule_that_matches_all_messages_together_names_none() {
        let image = ChatMessage {
            content: MessageContent::Parts(Vec::new()),
            ..chat_message("user", "")
        };
        let messages = vec![chat_message("system", "a secret"), image];
        let hello = vec![chat_message("user", "hello")];
        for (conditions, messages) in [(&["secret"][..], messages), (&[], hello), (&[], vec![])] {
            let decision = private_router(conditions, None)
                .route_chat(&chat_request_with_messages(messages), true)
                .expect("router should choose a model");

            assert_eq!(decision.features.matched_rules, ["private"]);
            assert_eq!(decision.features.matched_messages, Vec::new());
        }
    }

    #[test]
    fn no_other_objective_lifts_a_local_only_rule() {
        let mut router = private_router(&["secret"], None);
        router.rules.push(RoutingRule {
            name: "later".to_string(),
            when_contains: vec!["hello".to_string()],
            objective: Some(RoutingObjective::Strongest),
            whole_conversation: false,
            ..router.rules[0].clone()
        });
        router.profiles.insert(
            "strong".to_string(),
            RoutingProfile {
                objective: Some(RoutingObjective::Strongest),
                ..RoutingProfile::default()
            },
        );
        let request = chat_request_with_messages(vec![
            chat_message("user", "a secret"),
            chat_message("user", "hello"),
        ]);
        for (profile, preference) in [
            (None, None),
            (Some("strong".to_string()), None),
            (None, Some(RoutingPreference::Stronger)),
        ] {
            let options = RoutingOptions {
                profile,
                preference,
                ..RoutingOptions::default()
            };
            let decision = router
                .route_chat_with_options(&request, false, options.clone())
                .expect("router should choose a model");

            assert_eq!(decision.objective, RoutingObjective::Strongest);
            assert_eq!(decision.candidates.len(), 1, "{options:?}");
            assert_eq!(decision.selected_model, ModelId::new("general"));
            let cloud = &test_models()[1];
            assert!(
                router
                    .prompt_exclusion(cloud, &decision, &options)
                    .is_some()
            );
        }
    }

    #[test]
    fn a_conversation_rule_reads_all_that_a_message_says() {
        let message = |value: Value| -> ChatMessage {
            serde_json::from_value(value).expect("test message should be valid")
        };
        let is_matched = |said: Value| {
            let messages = vec![
                chat_message("user", "hello"),
                message(said),
                chat_message("user", "go on"),
            ];
            let decision = private_router(&["schl\u{fc}ssel"], None)
                .route_chat(&chat_request_with_messages(messages), false)
                .expect("router should choose a model");
            !decision.features.matched_rules.is_empty()
        };
        let user = |part: Value| json!({"role": "user", "content": [part]});
        let document = |source: Value| user(json!({"type": "document", "source": source}));
        let call = |call: Value| json!({"role": "assistant", "tool_calls": [call]});

        for said in [
            json!({"role": "assistant", "content": "Schl\u{fc}ssel"}),
            json!({"role": "assistant", "refusal": "no Schl\u{fc}ssel"}),
            json!({"role": "assistant", "content": [{"type": "refusal", "refusal": "Schl\u{fc}ssel"}]}),
            json!({"role": "assistant", "reasoning_content": "Schl\u{fc}ssel"}),
            json!({"role": "assistant", "reasoning_details": [{"type": "reasoning.text", "text": "Schl\u{fc}ssel"}]}),
            json!({"role": "assistant", "function_call": {"name": "f", "arguments": "{\"a\": \"Schl\u{fc}ssel\"}"}}),
            call(json!({"function": {"name": "f", "arguments": "{\"a\": \"Schl\\u00fcssel\"}"}})),
            call(json!({"function": {"name": "f", "arguments": "no JSON, Schl\u{fc}ssel"}})),
            call(json!({"type": "custom", "custom": {"name": "f", "input": "Schl\u{fc}ssel"}})),
            user(json!({"type": "text", "text": "Schl\u{fc}ssel"})),
            user(json!({"type": "document", "title": "Schl\u{fc}ssel", "source": {}})),
            document(json!({"type": "text", "media_type": "text/plain", "data": "Schl\u{fc}ssel"})),
            document(
                json!({"type": "content", "content": [{"type": "text", "text": "Schl\u{fc}ssel"}]}),
            ),
        ] {
            assert!(is_matched(said.clone()), "{said}");
        }
        for said in [
            json!({"role": "assistant", "tool_calls": []}),
            document(json!({"type": "base64", "data": "Schl\u{fc}ssel"})),
        ] {
            assert!(!is_matched(said.clone()), "{said}");
        }
    }

    #[test]
    fn a_rule_that_matched_in_the_session_applies_again() {
        let route = |whole_conversation, session_rules: &[&str]| {
            let mut router = private_router(&["secret"], None);
            router.rules[0].whole_conversation = whole_conversation;
            let options = RoutingOptions {
                session_rules: session_rules.iter().map(ToString::to_string).collect(),
                ..RoutingOptions::default()
            };
            let decision = router
                .route_chat_with_options(&chat_request("hello"), false, options)
                .expect("router should choose a model");
            (decision.selected_model, decision.features.session_rules)
        };

        let general = (ModelId::new("general"), vec!["private".to_string()]);
        let coder = (ModelId::new("coder"), Vec::new());
        assert_eq!(route(true, &["private"]), general);
        assert_eq!(route(true, &["removed"]), coder);
        assert_eq!(route(false, &["private"]), coder);
    }

    #[test]
    fn the_error_names_the_rule_that_leaves_no_model() {
        let error = |conditions: &[&str], messages, session_rules: &[&str]| {
            let mut router = private_router(conditions, None);
            router.models.retain(|model| model.id.as_str() == "coder");
            let options = RoutingOptions {
                session_rules: session_rules.iter().map(ToString::to_string).collect(),
                ..RoutingOptions::default()
            };
            router
                .route_chat_with_options(&chat_request_with_messages(messages), false, options)
                .expect_err("no local model is left")
                .to_string()
        };
        let hello = || chat_message("user", "hello");
        let start = "no configured model can satisfy the request";

        let messages = vec![hello(), chat_message("tool", "my secret"), hello()];
        assert_eq!(
            error(&["secret"], messages, &[]),
            format!(
                "{start}; the choice is limited by rule \"private\", which matched message 1 (tool)"
            )
        );
        assert_eq!(
            error(&["secret"], vec![hello()], &["private"]),
            format!(
                "{start}; the choice is limited by rule \"private\", which matched earlier in this session"
            )
        );
        assert_eq!(
            error(&[], vec![hello()], &[]),
            format!("{start}; the choice is limited by rule \"private\"")
        );
        let router = Router::new(Vec::new(), RoutingObjective::Balanced);
        let error = router.route_chat(&chat_request("hello"), true);
        assert_eq!(error.expect_err("no model").to_string(), start);
    }

    #[test]
    fn a_local_only_rule_without_a_condition_is_a_default() {
        let router = private_router(&[], None);
        let route = |preference| {
            let options = RoutingOptions {
                preference,
                ..RoutingOptions::default()
            };
            router
                .route_chat_with_options(&chat_request("hello"), false, options)
                .expect("router should choose a model")
                .selected_model
        };

        assert_eq!(route(None), ModelId::new("general"));
        let stronger = route(Some(RoutingPreference::Stronger));
        assert_eq!(stronger, ModelId::new("coder"));
    }

    #[test]
    fn profile_hard_deny_excludes_matching_models() {
        let mut profiles = BTreeMap::new();
        profiles.insert(
            "conserve".to_string(),
            RoutingProfile {
                objective: None,
                allow: Vec::new(),
                deny: vec![CandidateDenyRule {
                    selector: CandidateSelector {
                        attributes: BTreeMap::from([(
                            "latency_class".to_string(),
                            "priority".to_string(),
                        )]),
                        ..CandidateSelector::default()
                    },
                    reason: "priority lane disabled while quota is low".to_string(),
                    hard: true,
                    penalty: None,
                }],
                context_policy: None,
            },
        );
        let router = Router::new_with_policy(
            priority_lane_models(),
            RoutingObjective::Balanced,
            ScoringWeights::default(),
            Vec::new(),
            profiles,
            ContextPolicy::default(),
        );

        let decision = router
            .route_chat_with_options(
                &chat_request("urgent please answer quickly"),
                true,
                RoutingOptions {
                    profile: Some("conserve".to_string()),
                    ..RoutingOptions::default()
                },
            )
            .expect("router should choose non-denied model");

        assert_eq!(decision.selected_model, ModelId::new("openai_max_strong"));
        assert!(decision.excluded_candidates.iter().any(|excluded| {
            excluded.model_id == ModelId::new("openai_max_strong_priority")
                && excluded.reason.contains("priority lane disabled")
        }));
    }

    #[test]
    fn session_context_floor_prevents_unsafe_downgrade() {
        let router = Router::new(context_floor_models(), RoutingObjective::Balanced);

        let decision = router
            .route_chat_with_options(
                &chat_request("short follow-up"),
                false,
                RoutingOptions {
                    session_context_tokens: Some(140_000),
                    ..RoutingOptions::default()
                },
            )
            .expect("router should preserve session context floor");

        assert_eq!(decision.selected_model, ModelId::new("long_context"));
        assert!(decision.excluded_candidates.iter().any(|excluded| {
            excluded.model_id == ModelId::new("small_context")
                && excluded.reason.contains("below required context")
        }));
    }

    #[test]
    fn selector_with_an_unknown_capability_matches_nothing() {
        for hard in [true, false] {
            let mut profile = RoutingProfile {
                deny: vec![CandidateDenyRule {
                    selector: CandidateSelector {
                        unknown_capabilities: vec!["tols".to_string()],
                        ..CandidateSelector::default()
                    },
                    reason: "typo".to_string(),
                    hard,
                    penalty: None,
                }],
                ..RoutingProfile::default()
            };
            let route = |profile: &RoutingProfile| {
                Router::new_with_policy(
                    test_models(),
                    RoutingObjective::Balanced,
                    ScoringWeights::default(),
                    Vec::new(),
                    BTreeMap::from([("typo".to_string(), profile.clone())]),
                    ContextPolicy::default(),
                )
                .route_chat_with_options(
                    &chat_request("hello"),
                    true,
                    RoutingOptions {
                        profile: Some("typo".to_string()),
                        ..RoutingOptions::default()
                    },
                )
            };
            let decision = route(&profile).expect("the deny rule matches no model");
            assert_eq!(decision.candidates.len(), 2);
            assert!(
                decision
                    .reasons
                    .iter()
                    .all(|reason| !reason.contains("typo"))
            );
            // An allowlist that names nothing real allows nothing.
            profile.allow = vec![profile.deny.remove(0).selector];
            assert!(matches!(
                route(&profile),
                Err(RouterError::NoCandidate { .. })
            ));
        }
    }

    #[test]
    fn the_estimate_uses_the_newer_output_limit() {
        let mut request = chat_request("hello");
        request.max_tokens = Some(10);
        request
            .extra
            .insert("max_completion_tokens".to_string(), 3_000.into());

        let features = analyze_chat_request(&request, true);

        assert_eq!(features.estimated_output_tokens, 3_000);
        assert!(features.required_context_tokens > 3_000);
    }

    #[test]
    fn models_over_their_cost_limit_are_no_candidates() {
        let mut models = test_models();
        for model in &mut models {
            model.output_cost_per_million = 10.0;
            // The estimate is a little more than one cent.
            model.max_estimated_cost = Some(0.01);
        }
        let route = |models: Vec<RouteableModel>| {
            Router::new(models, RoutingObjective::Balanced).route_chat(&chat_request("hello"), true)
        };
        assert!(matches!(
            route(models.clone()),
            Err(RouterError::OverBudget)
        ));
        models[0].max_estimated_cost = Some(0.02);
        let decision = route(models).expect("one model is cheap enough");
        assert_eq!(decision.candidates.len(), 1);
        assert_eq!(decision.selected_model, ModelId::new("general"));
        assert!(decision.excluded_candidates[0].reason.contains("cost"));
    }

    #[test]
    fn policy_exclusion_covers_where_a_request_may_go_but_not_ability() {
        let router = Router::new(test_models(), RoutingObjective::LocalOnly);
        let options = RoutingOptions::default();
        let decision = router
            .route_chat(&chat_request("hello"), true)
            .expect("router should choose the local model");
        let mut small = test_models().remove(0);
        small.context_window = 1;
        assert_eq!(router.policy_exclusion(&small, &decision, &options), None);
        small.capabilities.clear();
        assert!(
            router
                .policy_exclusion(&small, &decision, &options)
                .is_some()
        );
    }

    fn priority_trigger_router() -> Router {
        Router::new_with_rules(
            priority_lane_models(),
            RoutingObjective::Balanced,
            ScoringWeights::default(),
            vec![RoutingRule {
                name: "explicit-priority".to_string(),
                when_contains: vec!["urgent".to_string()],
                intent: None,
                whole_conversation: false,
                objective: None,
                prefer_capabilities: Vec::new(),
                require_capabilities: Vec::new(),
                prefer_attributes: BTreeMap::from([(
                    "latency_class".to_string(),
                    "priority".to_string(),
                )]),
                require_attributes: BTreeMap::new(),
                llm_judge: false,
            }],
        )
    }

    fn chat_request(prompt: &str) -> ChatCompletionRequest {
        chat_request_with_messages(vec![chat_message("user", prompt)])
    }

    fn chat_request_with_system(system: &str, user: &str) -> ChatCompletionRequest {
        chat_request_with_messages(vec![
            chat_message("system", system),
            chat_message("user", user),
        ])
    }

    fn chat_request_with_messages(messages: Vec<ChatMessage>) -> ChatCompletionRequest {
        ChatCompletionRequest {
            model: "auto".to_string(),
            messages,
            temperature: None,
            top_p: None,
            max_tokens: None,
            reasoning_effort: None,
            stream: None,
            tools: None,
            tool_choice: None,
            response_format: None,
            metadata: None,
            extra: std::collections::BTreeMap::new(),
        }
    }

    fn chat_message(role: &str, content: &str) -> ChatMessage {
        ChatMessage {
            role: role.to_string(),
            content: MessageContent::Text(content.to_string()),
            name: None,
            tool_calls: None,
            tool_call_id: None,
            extra: BTreeMap::new(),
        }
    }

    fn priority_lane_models() -> Vec<RouteableModel> {
        vec![
            RouteableModel {
                id: ModelId::new("openai_max_strong"),
                provider: ProviderId::new("openai_max"),
                upstream_model: "gpt-5.5".to_string(),
                context_window: 1_050_000,
                input_cost_per_million: 0.0,
                output_cost_per_million: 0.0,
                quality: 98,
                capabilities: vec![ModelCapability::Chat, ModelCapability::Reasoning],
                attributes: BTreeMap::from([("latency_class".to_string(), "standard".to_string())]),
                display_badges: vec!["standard".to_string()],
                max_estimated_cost: None,
                metadata: brouter_catalog_models::ResolvedModelMetadata::default(),
            },
            RouteableModel {
                id: ModelId::new("openai_max_strong_priority"),
                provider: ProviderId::new("openai_max"),
                upstream_model: "gpt-5.5".to_string(),
                context_window: 1_050_000,
                input_cost_per_million: 0.0,
                output_cost_per_million: 0.0,
                quality: 98,
                capabilities: vec![ModelCapability::Chat, ModelCapability::Reasoning],
                attributes: BTreeMap::from([("latency_class".to_string(), "priority".to_string())]),
                display_badges: vec!["priority".to_string()],
                max_estimated_cost: None,
                metadata: brouter_catalog_models::ResolvedModelMetadata::default(),
            },
        ]
    }

    fn context_floor_models() -> Vec<RouteableModel> {
        vec![
            RouteableModel {
                id: ModelId::new("small_context"),
                provider: ProviderId::new("cloud"),
                upstream_model: "small".to_string(),
                context_window: 100_000,
                input_cost_per_million: 0.0,
                output_cost_per_million: 0.0,
                quality: 99,
                capabilities: vec![ModelCapability::Chat],
                attributes: BTreeMap::new(),
                display_badges: Vec::new(),
                max_estimated_cost: None,
                metadata: brouter_catalog_models::ResolvedModelMetadata::default(),
            },
            RouteableModel {
                id: ModelId::new("long_context"),
                provider: ProviderId::new("cloud"),
                upstream_model: "long".to_string(),
                context_window: 200_000,
                input_cost_per_million: 0.0,
                output_cost_per_million: 0.0,
                quality: 80,
                capabilities: vec![ModelCapability::Chat],
                attributes: BTreeMap::new(),
                display_badges: Vec::new(),
                max_estimated_cost: None,
                metadata: brouter_catalog_models::ResolvedModelMetadata::default(),
            },
        ]
    }

    fn test_models() -> Vec<RouteableModel> {
        vec![
            RouteableModel {
                id: ModelId::new("general"),
                provider: ProviderId::new("local"),
                upstream_model: "general".to_string(),
                context_window: 8_192,
                input_cost_per_million: 0.0,
                output_cost_per_million: 0.0,
                quality: 60,
                capabilities: vec![ModelCapability::Chat, ModelCapability::Local],
                attributes: BTreeMap::new(),
                display_badges: Vec::new(),
                max_estimated_cost: None,
                metadata: brouter_catalog_models::ResolvedModelMetadata::default(),
            },
            RouteableModel {
                id: ModelId::new("coder"),
                provider: ProviderId::new("cloud"),
                upstream_model: "coder".to_string(),
                context_window: 128_000,
                input_cost_per_million: 0.15,
                output_cost_per_million: 0.60,
                quality: 80,
                capabilities: vec![ModelCapability::Chat, ModelCapability::Code],
                attributes: BTreeMap::new(),
                display_badges: Vec::new(),
                max_estimated_cost: None,
                metadata: brouter_catalog_models::ResolvedModelMetadata::default(),
            },
        ]
    }
}

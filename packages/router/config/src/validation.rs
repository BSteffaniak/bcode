//! Checks that a configuration means what it says.
//!
//! What cannot mean what its author wrote is a mistake and stops the start. What
//! has no effect, or only an effect that is easily missed, is a warning.

use std::collections::BTreeSet;

use brouter_catalog::FallbackCatalog;
use brouter_config_models::{
    BrouterConfig, CandidateSelectorConfig, ContextConfig, ContextReportingMode, LlmJudgeConfig,
    ModelConfig, ProviderConfig, ProviderKind, ResourcePoolConfig, non_empty_env,
};
use brouter_introspection_models::IntrospectionSnapshot;
use brouter_provider_models::{ModelCapability, RouteableModel};
use brouter_router_models::PromptIntent;

use crate::{
    ConfigError, cataloged_model, deny_selector, is_openrouter_like, live_catalog_model,
    llm_judge_config_or_default, preset_kind, routeable_models, routing_profiles,
};

/// Something wrong with one setting of a configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigProblem {
    /// Path of the setting, such as `router.default_objective`.
    pub setting: String,
    /// What is wrong, as a sentence that has the setting as its subject.
    pub problem: String,
}

impl std::fmt::Display for ConfigProblem {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{} {}", self.setting, self.problem)
    }
}

#[derive(Default)]
struct Problems(Vec<ConfigProblem>);

impl Problems {
    fn add(&mut self, setting: impl Into<String>, problem: impl Into<String>) {
        self.0.push(ConfigProblem {
            setting: setting.into(),
            problem: problem.into(),
        });
    }

    fn add_if(&mut self, is_wrong: bool, setting: impl Into<String>, problem: &str) {
        if is_wrong {
            self.add(setting, problem);
        }
    }

    fn finite(&mut self, setting: impl Into<String>, value: Option<f64>) {
        self.add_if(
            value.is_some_and(|value| !value.is_finite()),
            setting,
            "must be a finite number",
        );
    }

    fn not_negative(&mut self, setting: impl Into<String>, value: Option<f64>) {
        self.add_if(
            value.is_some_and(|value| !value.is_finite() || value < 0.0),
            setting,
            "must be a finite number of at least 0",
        );
    }

    fn capabilities(&mut self, setting: &str, capabilities: &[String]) {
        for capability in unknown_capabilities(capabilities) {
            self.add(
                setting,
                format!("names the unknown capability {capability:?}"),
            );
        }
    }

    fn objective(&mut self, setting: impl Into<String>, objective: Option<&String>) {
        if let Some(objective) = objective
            && !is_known_objective(objective)
        {
            self.add(setting, format!("is the unknown objective {objective:?}"));
        }
    }
}

/// Validates a parsed brouter configuration.
///
/// # Errors
///
/// Returns [`ConfigError::Invalid`] with every mistake found, which are:
///
/// * A name that brouter does not know: an objective, intent, preset, override mode,
///   secret store, default profile, or a capability in a rule or selector.
/// * A model of an unknown provider, or a context window of 0.
/// * A selector of a profile or of the judge's shortlist without any condition, or an
///   empty text in `when_contains`; it would match everything.
/// * A number that makes no sense, such as a negative budget.
/// * A server address that is not an IP address.
pub fn validate_config(config: &BrouterConfig) -> Result<(), ConfigError> {
    let mut mistakes = Problems::default();
    if config
        .server
        .bind_address()
        .parse::<std::net::SocketAddr>()
        .is_err()
    {
        mistakes.add(
            "server.host",
            format!(
                "must be an IP address, in brackets if it is IPv6, not {:?}",
                config.server.host
            ),
        );
    }
    router_mistakes(config, &mut mistakes);
    if let Some(judge) = &config.router.llm_judge {
        judge_mistakes(judge, &mut mistakes);
    }
    for (id, provider) in &config.providers {
        provider_mistakes(&format!("providers.{id}"), provider, &mut mistakes);
    }
    for (id, model) in &config.models {
        model_mistakes(config, &format!("models.{id}"), model, &mut mistakes);
    }
    if mistakes.0.is_empty() {
        Ok(())
    } else {
        Err(ConfigError::Invalid {
            mistakes: mistakes.0,
        })
    }
}

fn router_mistakes(config: &BrouterConfig, mistakes: &mut Problems) {
    let router = &config.router;
    mistakes.objective("router.default_objective", Some(&router.default_objective));
    if let Some(profile) = &router.default_profile
        && !routing_profiles(config).contains_key(profile)
    {
        mistakes.add(
            "router.default_profile",
            format!("names the unknown profile {profile:?}"),
        );
    }
    mistakes.not_negative("router.max_estimated_cost", router.max_estimated_cost);
    mistakes.not_negative(
        "router.max_session_estimated_cost",
        router.max_session_estimated_cost,
    );

    let scoring = &router.scoring;
    for (name, weight) in [
        ("quality_weight", scoring.quality_weight),
        ("balanced_cost_weight", scoring.balanced_cost_weight),
        ("cheapest_cost_weight", scoring.cheapest_cost_weight),
        ("local_bonus", scoring.local_bonus),
        ("strongest_quality_weight", scoring.strongest_quality_weight),
        (
            "first_message_reasoning_bonus",
            scoring.first_message_reasoning_bonus,
        ),
        ("code_bonus", scoring.code_bonus),
        ("reasoning_bonus", scoring.reasoning_bonus),
    ] {
        mistakes.finite(format!("router.scoring.{name}"), weight);
    }
    mistakes.not_negative("router.scoring.policy_penalty", scoring.policy_penalty);

    let policy = &router.dynamic_policy;
    for (name, ratio) in [
        ("low_remaining_ratio", policy.low_remaining_ratio),
        ("critical_remaining_ratio", policy.critical_remaining_ratio),
    ] {
        mistakes.add_if(
            !(0.0..=1.0).contains(&ratio),
            format!("router.dynamic_policy.{name}"),
            "must be between 0 and 1",
        );
    }
    mistakes.not_negative(
        "router.dynamic_policy.low_remaining_penalty",
        Some(policy.low_remaining_penalty),
    );
    context_mistakes("router.context", &router.context, mistakes);

    for (name, profile) in &router.profiles {
        let path = format!("router.profiles.{name}");
        mistakes.objective(format!("{path}.objective"), profile.objective.as_ref());
        if let Some(context) = &profile.context {
            context_mistakes(&format!("{path}.context"), context, mistakes);
        }
        for (index, selector) in profile.allow.iter().enumerate() {
            selector_mistakes(&format!("{path}.allow[{index}]"), selector, mistakes);
        }
        for (index, deny) in profile.deny.iter().enumerate() {
            let path = format!("{path}.deny[{index}]");
            selector_mistakes(&path, &deny_selector(deny), mistakes);
            mistakes.not_negative(format!("{path}.penalty"), deny.penalty);
        }
    }
    for rule in &router.rules {
        let path = format!("router.rules.{}", rule.name);
        mistakes.add_if(
            rule.when_contains.iter().any(String::is_empty),
            format!("{path}.when_contains"),
            "holds an empty text, which every prompt contains",
        );
        if let Some(intent) = &rule.intent
            && intent.parse::<PromptIntent>().is_err()
        {
            mistakes.add(
                format!("{path}.intent"),
                format!("is the unknown intent {intent:?}"),
            );
        }
        mistakes.objective(format!("{path}.objective"), rule.objective.as_ref());
        mistakes.capabilities(
            &format!("{path}.prefer_capabilities"),
            &rule.prefer_capabilities,
        );
        mistakes.capabilities(
            &format!("{path}.require_capabilities"),
            &rule.require_capabilities,
        );
    }
}

fn context_mistakes(path: &str, context: &ContextConfig, mistakes: &mut Problems) {
    mistakes.not_negative(
        format!("{path}.safety_margin_ratio"),
        Some(context.safety_margin_ratio),
    );
}

fn selector_mistakes(path: &str, selector: &CandidateSelectorConfig, mistakes: &mut Problems) {
    mistakes.add_if(
        *selector == CandidateSelectorConfig::default(),
        path,
        "has no condition, so it would match every model",
    );
    mistakes.capabilities(&format!("{path}.capabilities"), &selector.capabilities);
}

fn judge_mistakes(judge: &LlmJudgeConfig, mistakes: &mut Problems) {
    let path = "router.llm_judge";
    mistakes.add_if(
        judge.timeout_ms == Some(0),
        format!("{path}.timeout_ms"),
        "must be at least 1, or the judge cannot answer",
    );
    mistakes.finite(
        format!("{path}.trigger.score_gap_threshold"),
        Some(judge.trigger.score_gap_threshold),
    );
    mistakes.finite(
        format!("{path}.shortlist.min_score"),
        judge.shortlist.min_score,
    );
    for (index, selector) in judge.shortlist.deny.iter().enumerate() {
        selector_mistakes(
            &format!("{path}.shortlist.deny[{index}]"),
            selector,
            mistakes,
        );
    }
    mistakes.add_if(
        judge.output.max_tokens == 0,
        format!("{path}.output.max_tokens"),
        "must be at least 1, or the judge cannot answer",
    );
    mistakes.finite(
        format!("{path}.output.temperature"),
        Some(judge.output.temperature),
    );
    mistakes.not_negative(
        format!("{path}.budget.max_estimated_cost"),
        judge.budget.max_estimated_cost,
    );
}

fn provider_mistakes(path: &str, provider: &ProviderConfig, mistakes: &mut Problems) {
    if let Some(preset) = &provider.preset
        && preset_kind(&preset.to_lowercase()).is_none()
    {
        mistakes.add(
            format!("{path}.preset"),
            format!("is the unknown preset {preset:?}"),
        );
    }
    if let Some(backend) = &provider.auth_backend
        && backend != "sshenv"
    {
        mistakes.add(
            format!("{path}.auth_backend"),
            format!("is the unknown secret store {backend:?}; only sshenv is supported"),
        );
    }
    mistakes.add_if(
        provider.timeout_ms == Some(0),
        format!("{path}.timeout_ms"),
        "must be at least 1, or every request fails",
    );
    mistakes.not_negative(
        format!("{path}.max_estimated_cost"),
        provider.max_estimated_cost,
    );
    for pool in &provider.resource_pools {
        let path = format!("{path}.resource_pools.{}", pool.id);
        mistakes.not_negative(format!("{path}.remaining"), pool.remaining);
        mistakes.not_negative(format!("{path}.total"), pool.total);
        mistakes.not_negative(format!("{path}.used"), pool.used);
        mistakes.capabilities(
            &format!("{path}.applies_to.capabilities"),
            &pool.applies_to.capabilities,
        );
    }
}

fn model_mistakes(
    config: &BrouterConfig,
    path: &str,
    model: &ModelConfig,
    mistakes: &mut Problems,
) {
    if !config.providers.contains_key(&model.provider) {
        mistakes.add(
            format!("{path}.provider"),
            format!("names the unknown provider {:?}", model.provider),
        );
    }
    let no_window = "must be at least 1; leave it out if it is unknown";
    mistakes.add_if(
        model.context_window == Some(0),
        format!("{path}.context_window"),
        no_window,
    );
    mistakes.finite(
        format!("{path}.input_cost_per_million"),
        model.input_cost_per_million,
    );
    mistakes.finite(
        format!("{path}.output_cost_per_million"),
        model.output_cost_per_million,
    );
    mistakes.not_negative(
        format!("{path}.max_estimated_cost"),
        model.max_estimated_cost,
    );
    if let Some(overrides) = &model.metadata_overrides {
        let path = format!("{path}.metadata_overrides");
        if !matches!(overrides.mode.as_str(), "force" | "fallback" | "validate") {
            mistakes.add(
                format!("{path}.mode"),
                format!("is the unknown mode {:?}", overrides.mode),
            );
        }
        mistakes.add_if(
            overrides.context_window == Some(0),
            format!("{path}.context_window"),
            no_window,
        );
        mistakes.finite(
            format!("{path}.input_cost_per_million"),
            overrides.input_cost_per_million,
        );
        mistakes.finite(
            format!("{path}.output_cost_per_million"),
            overrides.output_cost_per_million,
        );
    }
}

/// Returns what is allowed in a configuration but probably not meant.
///
/// These are settings that have no effect, references to models and providers that are
/// not known, missing credentials, and models with incomplete metadata. The result
/// depends on the environment. Models that only a provider's live catalog lists are not
/// known here.
#[must_use]
pub fn validate_config_warnings(config: &BrouterConfig) -> Vec<ConfigProblem> {
    let known = Known::new(config);
    let mut warnings = Problems::default();
    server_warnings(config, &mut warnings);
    unused_setting_warnings(config, &mut warnings);
    for (id, provider) in &config.providers {
        provider_warnings(id, provider, &mut warnings);
        for pool in &provider.resource_pools {
            pool_warnings(id, pool, &known, &mut warnings);
        }
    }
    for (id, model) in &config.models {
        model_warnings(config, &known, id, model, &mut warnings);
    }
    alias_warnings(config, &known, &mut warnings);
    profile_warnings(config, &known, &mut warnings);
    rule_warnings(config, &known, &mut warnings);
    judge_warnings(config, &known, &mut warnings);
    warnings.0.extend(hidden_price_warnings(config, &[]));
    warnings.0
}

/// Returns a warning for each configured price of 0 that replaces a positive price.
///
/// The other price is the one in `snapshots` or else in the fallback catalog.
/// [`validate_config_warnings`] includes the result without snapshots. Forced metadata
/// overrides are taken as meant.
#[must_use]
pub fn hidden_price_warnings(
    config: &BrouterConfig,
    snapshots: &[IntrospectionSnapshot],
) -> Vec<ConfigProblem> {
    let catalog = FallbackCatalog::default();
    let mut warnings = Problems::default();
    for (id, model) in &config.models {
        let live =
            live_catalog_model(snapshots, &model.provider, &model.model).map(|model| &model.fields);
        let cataloged = cataloged_model(config, &catalog, model);
        let forced = model
            .metadata_overrides
            .as_ref()
            .filter(|overrides| overrides.mode == "force");
        for (name, configured, forced, live, cataloged) in [
            (
                "input_cost_per_million",
                model.input_cost_per_million,
                forced.and_then(|overrides| overrides.input_cost_per_million),
                live.and_then(|fields| fields.input_cost_per_million.value),
                cataloged.and_then(|model| model.input_cost_per_million),
            ),
            (
                "output_cost_per_million",
                model.output_cost_per_million,
                forced.and_then(|overrides| overrides.output_cost_per_million),
                live.and_then(|fields| fields.output_cost_per_million.value),
                cataloged.and_then(|model| model.output_cost_per_million),
            ),
        ] {
            let hidden = live
                .map(|price| (price, "its provider reports"))
                .or_else(|| cataloged.map(|price| (price, "the built-in catalog has")))
                .filter(|(price, _)| *price > 0.0);
            if configured == Some(0.0)
                && forced.is_none()
                && let Some((price, source)) = hidden
            {
                warnings.add(
                    format!("models.{id}.{name}"),
                    format!(
                        "is 0 and replaces the price of {price} that {source}, so cost limits \
                         and scores take it as free; remove it unless that is meant"
                    ),
                );
            }
        }
    }
    warnings.0
}

/// The models and providers that a configuration may refer to.
struct Known<'a> {
    config: &'a BrouterConfig,
    models: Vec<RouteableModel>,
}

impl<'a> Known<'a> {
    fn new(config: &'a BrouterConfig) -> Self {
        Self {
            config,
            models: routeable_models(config),
        }
    }

    fn model(&self, id: &str) -> Option<&RouteableModel> {
        self.models.iter().find(|model| model.id.as_str() == id)
    }

    fn has_local_model(&self) -> bool {
        self.models
            .iter()
            .any(|model| model.has_capability(ModelCapability::Local))
    }

    fn check_references(
        &self,
        path: &str,
        models: &[String],
        upstream_models: &[String],
        providers: &[String],
        warnings: &mut Problems,
    ) {
        self.check_models(&format!("{path}.models"), models, warnings);
        for name in upstream_models {
            if !self
                .models
                .iter()
                .any(|model| &model.upstream_model == name)
            {
                warnings.add(
                    format!("{path}.upstream_models"),
                    format!("names the unknown model {name:?}{ONLY_LIVE}"),
                );
            }
        }
        for id in providers {
            if !self.config.providers.contains_key(id) {
                warnings.add(
                    format!("{path}.providers"),
                    format!("names the unknown provider {id:?}"),
                );
            }
        }
    }

    fn check_models(&self, path: &str, ids: &[String], warnings: &mut Problems) {
        for id in ids {
            if self.model(id).is_none() {
                warnings.add(path, format!("names the unknown model {id:?}{ONLY_LIVE}"));
            }
        }
    }
}

const ONLY_LIVE: &str = ", which has an effect only if a provider lists it";
const NO_EFFECT: &str = "has no effect";

fn server_warnings(config: &BrouterConfig, warnings: &mut Problems) {
    if let Some(env_var) = &config.server.api_key_env {
        missing_env_warning("server.api_key_env", env_var, warnings);
    }
    for origin in &config.server.cors_allowed_origins {
        let is_origin = origin == "*"
            || origin == "null"
            || origin.split_once("://").is_some_and(|(scheme, host)| {
                !scheme.is_empty()
                    && !host.is_empty()
                    && host.chars().all(|ch| ch.is_ascii_graphic() && ch != '/')
            });
        if !is_origin {
            warnings.add(
                "server.cors_allowed_origins",
                format!(
                    "holds {origin:?}, which no browser sends; an origin looks like \
                     https://example.com, without a path or a slash at the end"
                ),
            );
        }
    }
}

fn missing_env_warning(setting: impl Into<String>, env_var: &str, warnings: &mut Problems) {
    if non_empty_env(env_var).is_none() {
        warnings.add(
            setting,
            format!("names the environment variable {env_var}, which is not set or empty"),
        );
    }
}

fn unused_setting_warnings(config: &BrouterConfig, warnings: &mut Problems) {
    let router = &config.router;
    warnings.add_if(router.debug_headers, "router.debug_headers", NO_EFFECT);
    warnings.add_if(router.classifier.is_some(), "router.classifier", NO_EFFECT);
    warnings.add_if(router.metadata.strict, "router.metadata.strict", NO_EFFECT);
    warnings.add_if(
        !router.streaming.request_usage,
        "router.streaming.request_usage",
        "has no effect; to not ask a provider for usage, add stream_options to its \
         controls.omit_request_fields",
    );
    warnings.add_if(
        matches!(
            router.context_reporting.mode,
            ContextReportingMode::Envelope | ContextReportingMode::RewriteUsage
        ),
        "router.context_reporting.mode",
        "is reserved for later and works like \"headers\"",
    );
    let policy = &router.dynamic_policy;
    warnings.add_if(
        policy.critical_remaining_ratio > policy.low_remaining_ratio,
        "router.dynamic_policy.low_remaining_ratio",
        "has no effect, as it is below critical_remaining_ratio",
    );
    let events = &config.telemetry.events;
    warnings.add_if(
        events.include_judge_prompt,
        "telemetry.events.include_judge_prompt",
        NO_EFFECT,
    );
    warnings.add_if(
        events.include_prompt && events.prompt_preview_chars == 0,
        "telemetry.events.include_prompt",
        "has no effect while prompt_preview_chars is 0",
    );
    warnings.add_if(
        !events.include_prompt && events.prompt_preview_chars > 0,
        "telemetry.events.prompt_preview_chars",
        "has no effect while include_prompt is false",
    );
}

fn provider_warnings(id: &str, provider: &ProviderConfig, warnings: &mut Problems) {
    let path = format!("providers.{id}");
    warnings.add_if(
        provider.wire_api.is_some() && provider.kind() != ProviderKind::OpenAiCompatible,
        format!("{path}.wire_api"),
        "only applies to open-ai-compatible providers",
    );
    let is_codex = provider.kind() == ProviderKind::OpenaiCodex;
    if is_codex {
        let ignored = "has no effect for openai-codex providers";
        warnings.add_if(
            provider.base_url.is_some(),
            format!("{path}.base_url"),
            ignored,
        );
        warnings.add_if(
            provider.api_key_env.is_some(),
            format!("{path}.api_key_env"),
            ignored,
        );
        warnings.add_if(provider.preset.is_some(), format!("{path}.preset"), ignored);
    } else if provider.auth_profile.is_none()
        && let Some(env_var) = &provider.api_key_env
    {
        missing_env_warning(format!("{path}.api_key_env"), env_var, warnings);
    }
    warnings.add_if(
        !is_codex && provider.auth_profile.is_some() && provider.api_key_env.is_none(),
        format!("{path}.auth_profile"),
        "has no effect without api_key_env, which names the key in the profile",
    );
    warnings.add_if(
        provider.kind() == ProviderKind::OpenAiCompatible && provider.base_url.is_none(),
        format!("{path}.base_url"),
        "is missing, so requests to this provider fail",
    );

    let introspection = &provider.introspection;
    let path_of = |name: &str| format!("{path}.introspection.{name}");
    warnings.add_if(
        introspection.account == Some(true) && !is_codex && !is_openrouter_like(id, provider),
        path_of("account"),
        "has no effect for this provider; only OpenRouter and openai-codex report usage",
    );
    let codex_only = "has no effect; only openai-codex providers use it";
    warnings.add_if(
        introspection.limits == Some(true) && !is_codex,
        path_of("limits"),
        codex_only,
    );
    warnings.add_if(
        !introspection.usage_endpoints.is_empty() && !is_codex,
        path_of("usage_endpoints"),
        codex_only,
    );
    if provider.kind() == ProviderKind::Anthropic {
        let ignored = "has no effect for anthropic providers";
        warnings.add_if(
            !provider.effective_attribute_mappings().is_empty(),
            format!("{path}.controls.attribute_mappings"),
            ignored,
        );
        warnings.add_if(
            !provider
                .effective_virtual_variants()
                .service_tiers
                .is_empty(),
            format!("{path}.controls.virtual_variants.service_tiers"),
            "only adds equal models, as no service tier is sent to anthropic providers",
        );
    }
}

fn pool_warnings(
    provider_id: &str,
    pool: &ResourcePoolConfig,
    known: &Known<'_>,
    warnings: &mut Problems,
) {
    let path = format!("providers.{provider_id}.resource_pools.{}", pool.id);
    let names: [(&str, &str, &[&str]); 3] = [
        (
            "scope",
            &pool.scope,
            &["provider", "account", "model", "attribute"],
        ),
        (
            "kind",
            &pool.kind,
            &[
                "monetary_credit",
                "subscription_allowance",
                "token_budget",
                "request_budget",
                "rate_limit",
                "priority_allowance",
            ],
        ),
        (
            "unit",
            &pool.unit,
            &[
                "usd",
                "tokens",
                "requests",
                "requests_per_minute",
                "tokens_per_minute",
                "percent",
            ],
        ),
    ];
    for (name, value, allowed) in names {
        if !value.is_empty() && !allowed.contains(&value) {
            warnings.add(
                format!("{path}.{name}"),
                format!("is {value:?}, but only knows {}", allowed.join(", ")),
            );
        }
    }
    let selector = &pool.applies_to;
    known.check_references(
        &format!("{path}.applies_to"),
        &selector.models,
        &selector.upstream_models,
        &selector.providers,
        warnings,
    );
}

fn model_warnings(
    config: &BrouterConfig,
    known: &Known<'_>,
    id: &str,
    model: &ModelConfig,
    warnings: &mut Problems,
) {
    let path = format!("models.{id}");
    for capability in unknown_capabilities(&model.capabilities) {
        warnings.add(
            format!("{path}.capabilities"),
            format!("names the unknown capability {capability:?}, which is ignored"),
        );
    }
    if let Some(resolved) = known.model(id) {
        warnings.add_if(
            !resolved.has_capability(ModelCapability::Chat)
                && !resolved.has_capability(ModelCapability::Embeddings),
            format!("{path}.capabilities"),
            "has neither chat nor embeddings, so the model is never used",
        );
        warnings.add_if(
            resolved.context_window == 0,
            format!("{path}.context_window"),
            "is unknown, so the model is not used for chat unless its provider reports it",
        );
    }

    let overrides = model.metadata_overrides.as_ref();
    let applied = overrides.filter(|overrides| overrides.mode != "validate");
    let catalog = FallbackCatalog::default();
    let cataloged = cataloged_model(config, &catalog, model);
    let prices = [
        (
            "input_cost_per_million",
            model.input_cost_per_million,
            applied.and_then(|overrides| overrides.input_cost_per_million),
            cataloged.and_then(|model| model.input_cost_per_million),
        ),
        (
            "output_cost_per_million",
            model.output_cost_per_million,
            applied.and_then(|overrides| overrides.output_cost_per_million),
            cataloged.and_then(|model| model.output_cost_per_million),
        ),
    ];
    let is_known =
        prices.map(|(_, set, overridden, cataloged)| set.or(overridden).or(cataloged).is_some());
    // Embeddings have no output to pay for.
    let has_output = known
        .model(id)
        .is_some_and(|model| model.has_capability(ModelCapability::Chat));
    for (index, (name, set, overridden, _)) in prices.into_iter().enumerate() {
        warnings.add_if(
            has_output && !is_known[index] && is_known[1 - index],
            format!("{path}.{name}"),
            "is unknown while the other price is set, so cost estimates are too low",
        );
        warnings.add_if(
            set.is_some_and(|price| price < 0.0) || overridden.is_some_and(|price| price < 0.0),
            format!("{path}.{name}"),
            "is negative and counts as free",
        );
    }

    if let Some(overrides) = overrides {
        let path = format!("{path}.metadata_overrides");
        warnings.add_if(
            overrides.mode == "validate",
            format!("{path}.mode"),
            "is \"validate\", which applies none of the values",
        );
        warnings.add_if(
            overrides.mode == "force"
                && overrides.reason.is_none()
                && overrides.source_url.is_none(),
            &path,
            "forces its values without a reason or source_url",
        );
        for capability in unknown_capabilities(&overrides.capabilities) {
            warnings.add(
                format!("{path}.capabilities"),
                format!("names the unknown capability {capability:?}, which is ignored"),
            );
        }
    }
}

fn alias_warnings(config: &BrouterConfig, known: &Known<'_>, warnings: &mut Problems) {
    for (alias, target) in &config.router.aliases {
        let path = format!("router.aliases.{alias}");
        if !config.models.contains_key(target) {
            warnings.add(
                &path,
                format!("points to {target:?}, which is not in models, so it does not exist"),
            );
        }
        warnings.add_if(
            config.models.contains_key(alias),
            path,
            "has the id of a model, which hides the alias",
        );
    }
    for (group, models) in &config.router.groups {
        known.check_models(&format!("router.groups.{group}"), models, warnings);
    }
}

fn profile_warnings(config: &BrouterConfig, known: &Known<'_>, warnings: &mut Problems) {
    for (name, profile) in &config.router.profiles {
        let path = format!("router.profiles.{name}");
        let allow = profile
            .allow
            .iter()
            .enumerate()
            .map(|(index, selector)| (format!("{path}.allow[{index}]"), selector.clone()));
        let deny = profile
            .deny
            .iter()
            .enumerate()
            .map(|(index, deny)| (format!("{path}.deny[{index}]"), deny_selector(deny)));
        for (path, selector) in allow.chain(deny) {
            check_selector(&path, &selector, known, warnings);
        }
        for (index, deny) in profile.deny.iter().enumerate() {
            warnings.add_if(
                deny.hard && deny.penalty.is_some(),
                format!("{path}.deny[{index}].penalty"),
                "has no effect unless hard is false",
            );
        }
    }
}

fn check_selector(
    path: &str,
    selector: &CandidateSelectorConfig,
    known: &Known<'_>,
    warnings: &mut Problems,
) {
    known.check_references(
        path,
        &selector.models,
        &selector.upstream_models,
        &selector.providers,
        warnings,
    );
}

fn rule_warnings(config: &BrouterConfig, known: &Known<'_>, warnings: &mut Problems) {
    let router = &config.router;
    let has_judge = router.llm_judge.is_some() || router.default_judge;
    let ignores_rules = router
        .llm_judge
        .as_ref()
        .is_some_and(|judge| !judge.trigger.rule_triggered);
    let objectives = std::iter::once((
        "router.default_objective".to_string(),
        Some(&router.default_objective),
    ))
    .chain(router.rules.iter().map(|rule| {
        (
            format!("router.rules.{}.objective", rule.name),
            rule.objective.as_ref(),
        )
    }))
    .chain(router.profiles.iter().map(|(name, profile)| {
        (
            format!("router.profiles.{name}.objective"),
            profile.objective.as_ref(),
        )
    }));
    let has_local_model = known.has_local_model();
    for (path, objective) in objectives {
        warnings.add_if(
            !has_local_model && objective.is_some_and(|objective| is_local_only(objective)),
            path,
            "allows only local models, but no known model has the local capability",
        );
    }
    for rule in &router.rules {
        warnings.add_if(
            rule.whole_conversation.is_some()
                && rule.when_contains.is_empty()
                && rule.intent.is_none(),
            format!("router.rules.{}.whole_conversation", rule.name),
            "has no effect, as the rule has no condition",
        );
        let path = format!("router.rules.{}.llm_judge", rule.name);
        warnings.add_if(
            rule.llm_judge && !has_judge,
            &path,
            "has no effect, as there is no judge",
        );
        warnings.add_if(
            rule.llm_judge && ignores_rules,
            &path,
            "has no effect while router.llm_judge.trigger.rule_triggered is false",
        );
    }
}

fn judge_warnings(config: &BrouterConfig, known: &Known<'_>, warnings: &mut Problems) {
    let Some(judge) = &config.router.llm_judge else {
        warnings.add_if(
            config.router.default_judge
                && llm_judge_config_or_default(config, &known.models).is_none(),
            "router.default_judge",
            "needs two chat models, one of them with known prices, so it has an effect only if a \
             provider lists them",
        );
        return;
    };
    let path = "router.llm_judge";
    if let Some(provider) = &judge.provider
        && !config.providers.contains_key(provider)
    {
        warnings.add(
            format!("{path}.provider"),
            format!("names the unknown provider {provider:?}"),
        );
    }
    if let Some(model) = known.model(&judge.model) {
        warnings.add_if(
            !model.has_capability(ModelCapability::Chat),
            format!("{path}.model"),
            "has no chat capability, so other models judge instead",
        );
        let answer_cost =
            f64::from(judge.output.max_tokens) * model.output_cost_per_million / 1_000_000.0;
        warnings.add_if(
            judge
                .budget
                .max_estimated_cost
                .is_some_and(|budget| answer_cost > budget),
            format!("{path}.budget.max_estimated_cost"),
            "is less than an answer of output.max_tokens costs, so router.llm_judge.model \
             never judges",
        );
    } else {
        warnings.add(
            format!("{path}.model"),
            format!(
                "names the model {:?}, which is not configured, so its price and size are unknown",
                judge.model
            ),
        );
    }
    let provider_timeout = known
        .model(&judge.model)
        .map(|model| model.provider.as_str())
        .or(judge.provider.as_deref())
        .and_then(|provider| config.providers.get(provider)?.timeout_ms);
    warnings.add_if(
        judge
            .timeout_ms
            .zip(provider_timeout)
            .is_some_and(|(judge, provider)| judge > provider),
        format!("{path}.timeout_ms"),
        "is longer than timeout_ms of the provider, which ends the attempt before",
    );
    warnings.add_if(
        judge.shortlist.size < 2,
        format!("{path}.shortlist.size"),
        "is below 2, so the judge has no choice and is never asked",
    );
    for (index, selector) in judge.shortlist.deny.iter().enumerate() {
        check_selector(
            &format!("{path}.shortlist.deny[{index}]"),
            selector,
            known,
            warnings,
        );
    }
}

fn unknown_capabilities(capabilities: &[String]) -> BTreeSet<&String> {
    capabilities
        .iter()
        .filter(|capability| capability.parse::<ModelCapability>().is_err())
        .collect()
}

fn is_known_objective(value: &str) -> bool {
    matches!(value, "cheapest" | "fastest" | "balanced" | "strongest") || is_local_only(value)
}

fn is_local_only(value: &str) -> bool {
    matches!(value, "local_only" | "local-only" | "local")
}

#[cfg(test)]
mod tests {
    use brouter_introspection_models::{
        CatalogModel, ModelCatalogSnapshot, ModelMetadataFields, SnapshotSource,
    };
    use brouter_provider_models::ProviderId;

    use super::*;
    use crate::apply_default_config;

    /// A configuration without problems, to which each test adds its own.
    const BASE: &str = r#"
        [router]
        default_judge = true
        [providers.box]
        base_url = "http://localhost:1/v1"
        [models.small]
        provider = "box"
        model = "small-1"
        context_window = 8192
        capabilities = ["chat", "local"]
        [models.big]
        provider = "box"
        model = "big-1"
        context_window = 8192
        input_cost_per_million = 1.0
        output_cost_per_million = 2.0
        capabilities = ["chat"]
    "#;

    fn config(toml: &str) -> BrouterConfig {
        let mut config: BrouterConfig = toml::from_str(toml).expect("test config should parse");
        apply_default_config(&mut config);
        // Providers from the environment of the test have no part in it.
        config
            .providers
            .retain(|id, _| toml.contains(&format!("providers.{id}")));
        config
    }

    fn base_with(toml: &str) -> BrouterConfig {
        config(&format!("{BASE}\n{toml}"))
    }

    fn mistakes(config: &BrouterConfig) -> Vec<String> {
        match validate_config(config) {
            Ok(()) => Vec::new(),
            Err(ConfigError::Invalid { mistakes }) => mistakes
                .into_iter()
                .map(|mistake| mistake.setting)
                .collect(),
            Err(error) => panic!("unexpected error {error}"),
        }
    }

    fn warnings(config: &BrouterConfig) -> Vec<String> {
        validate_config_warnings(config)
            .into_iter()
            .map(|warning| warning.setting)
            .collect()
    }

    #[test]
    fn wire_api_warns_only_for_providers_that_ignore_it() {
        for (kind, expected) in [
            ("open-ai-compatible", false),
            ("anthropic", true),
            ("openai-codex", true),
        ] {
            let provider = config(&format!(
                r#"[providers.box]
                kind = "{kind}"
                wire_api = "responses""#
            ));
            assert_eq!(
                warnings(&provider)
                    .iter()
                    .any(|key| key == "providers.box.wire_api"),
                expected,
                "{kind}"
            );
        }
    }

    #[test]
    fn a_sound_config_has_no_problems() {
        assert_eq!(mistakes(&base_with("")), Vec::<String>::new());
        assert_eq!(validate_config_warnings(&base_with("")), Vec::new());
    }

    #[test]
    fn a_zero_that_hides_a_price_is_a_warning() {
        let model = |prices: &str| {
            let config = config(&format!(
                "[providers.openrouter]\n[models.haiku]\nprovider = \"openrouter\"\n\
                 model = \"anthropic/claude-3.5-haiku\"\n{prices}"
            ));
            move |reported: Option<f64>| {
                let mut catalog = ModelCatalogSnapshot::default();
                let mut fields = ModelMetadataFields::default();
                fields.input_cost_per_million.value = reported;
                let name = "anthropic/claude-3.5-haiku".to_string();
                catalog.models.insert(
                    name.clone(),
                    CatalogModel {
                        upstream_model: name,
                        fields,
                        ..CatalogModel::default()
                    },
                );
                let snapshot = IntrospectionSnapshot {
                    provider: ProviderId::new("openrouter"),
                    fetched_at_ms: 0,
                    source: SnapshotSource::provider_api("test"),
                    catalog: Some(catalog),
                    account: None,
                    warnings: Vec::new(),
                };
                hidden_price_warnings(&config, &[snapshot]).len()
            }
        };
        let zero = "input_cost_per_million = 0.0";
        assert_eq!(model(zero)(Some(0.8)), 1);
        assert_eq!(model(zero)(Some(0.0)), 0);
        assert_eq!(model(zero)(None), 0);
        assert_eq!(model("input_cost_per_million = 0.5")(Some(0.8)), 0);
        assert_eq!(model("")(Some(0.8)), 0);
        let forced = "[models.haiku.metadata_overrides]\nmode = \"force\"\nreason = \"free\"\n\
                      input_cost_per_million = 0.0";
        assert_eq!(model(&format!("{zero}\n{forced}"))(Some(0.8)), 0);

        let cataloged = config(&format!(
            "[providers.openai]\n[models.m]\nprovider = \"openai\"\nmodel = \"gpt-6-luna\"\n{zero}"
        ));
        let expected = "models.m.input_cost_per_million".to_string();
        assert!(warnings(&cataloged).contains(&expected));
    }

    #[test]
    fn unknown_keys_are_an_error() {
        for toml in [
            "[router]\ndefault_objektive = \"cheapest\"",
            "[router.llm_judge]\nmodel = \"a\"\nbudgett = {}",
            "[[router.profiles.p.deny]]\nmodells = [\"a\"]",
            "[providers.a.introspection]\nenable = false",
        ] {
            assert!(toml::from_str::<BrouterConfig>(toml).is_err(), "{toml}");
        }
    }

    #[test]
    fn mistakes_are_found_and_listed_together() {
        for (toml, setting) in [
            ("[server]\nhost = \"localhost\"", "server.host"),
            (
                "[[router.profiles.p.deny]]\ncapabilities = [\"visoin\"]",
                "router.profiles.p.deny[0].capabilities",
            ),
            (
                "[[router.profiles.p.deny]]\nreason = \"none\"",
                "router.profiles.p.deny[0]",
            ),
            (
                "[[router.profiles.p.allow]]\ncapabilities = [\"visoin\"]",
                "router.profiles.p.allow[0].capabilities",
            ),
            (
                "[router.profiles.p]\nobjective = \"cheap\"",
                "router.profiles.p.objective",
            ),
            (
                "[[router.rules]]\nname = \"r\"\nintent = \"codeing\"",
                "router.rules.r.intent",
            ),
            (
                "[[router.rules]]\nname = \"r\"\nwhen_contains = [\"\"]",
                "router.rules.r.when_contains",
            ),
            (
                "[[router.rules]]\nname = \"r\"\nrequire_capabilities = [\"chatt\"]",
                "router.rules.r.require_capabilities",
            ),
            (
                "[router.llm_judge]\nmodel = \"small\"\noutput = { max_tokens = 0 }",
                "router.llm_judge.output.max_tokens",
            ),
            (
                "[router.llm_judge]\nmodel = \"small\"\ntimeout_ms = 0",
                "router.llm_judge.timeout_ms",
            ),
            (
                "[router.llm_judge]\nmodel = \"small\"\nbudget = { max_estimated_cost = -1.0 }",
                "router.llm_judge.budget.max_estimated_cost",
            ),
            (
                "[router.llm_judge]\nmodel = \"small\"\nshortlist = { deny = [{}] }",
                "router.llm_judge.shortlist.deny[0]",
            ),
            (
                "[router.dynamic_policy]\nlow_remaining_ratio = 25.0",
                "router.dynamic_policy.low_remaining_ratio",
            ),
            (
                "[router.context]\nsafety_margin_ratio = nan",
                "router.context.safety_margin_ratio",
            ),
            (
                "[providers.two]\npreset = \"opnai\"",
                "providers.two.preset",
            ),
            (
                "[providers.two]\nauth_backend = \"vault\"",
                "providers.two.auth_backend",
            ),
            (
                "[models.m]\nprovider = \"none\"\nmodel = \"m\"",
                "models.m.provider",
            ),
            (
                "[models.m]\nprovider = \"box\"\nmodel = \"m\"\ncontext_window = 0",
                "models.m.context_window",
            ),
            (
                "[models.m]\nprovider = \"box\"\nmodel = \"m\"\n\
                 metadata_overrides = { context_window = 0 }",
                "models.m.metadata_overrides.context_window",
            ),
            (
                "[models.m]\nprovider = \"box\"\nmodel = \"m\"\n\
                 metadata_overrides = { mode = \"forced\" }",
                "models.m.metadata_overrides.mode",
            ),
        ] {
            assert_eq!(mistakes(&base_with(toml)), [setting], "{toml}");
        }
        assert_eq!(
            mistakes(&config(
                "[router]\ndefault_objective = \"best\"\ndefault_profile = \"mine\"\n\
                 max_estimated_cost = -1.0"
            )),
            [
                "router.default_objective",
                "router.default_profile",
                "router.max_estimated_cost"
            ]
        );
    }

    #[test]
    fn a_built_in_profile_can_be_the_default() {
        assert_eq!(
            mistakes(&config("[router]\ndefault_profile = \"cheap\"")),
            Vec::<String>::new()
        );
    }

    #[test]
    fn settings_without_effect_and_unknown_references_are_warnings() {
        for (toml, setting) in [
            (
                "[server]\ncors_allowed_origins = [\"https://a.example/\"]",
                "server.cors_allowed_origins",
            ),
            (
                "[server]\napi_key_env = \"BROUTER_TEST_UNSET\"",
                "server.api_key_env",
            ),
            (
                "[router.streaming]\nrequest_usage = false",
                "router.streaming.request_usage",
            ),
            ("[router.metadata]\nstrict = true", "router.metadata.strict"),
            (
                "[router.classifier]\nprovider = \"box\"\nmodel = \"small\"",
                "router.classifier",
            ),
            (
                "[router.context_reporting]\nmode = \"envelope\"",
                "router.context_reporting.mode",
            ),
            (
                "[telemetry.events]\ninclude_judge_prompt = true",
                "telemetry.events.include_judge_prompt",
            ),
            (
                "[telemetry.events]\nprompt_preview_chars = 10",
                "telemetry.events.prompt_preview_chars",
            ),
            (
                "[[router.profiles.p.deny]]\nmodels = [\"smal\"]",
                "router.profiles.p.deny[0].models",
            ),
            (
                "[[router.profiles.p.deny]]\nproviders = [\"bax\"]",
                "router.profiles.p.deny[0].providers",
            ),
            (
                "[[router.profiles.p.deny]]\nmodels = [\"small\"]\npenalty = 2.0",
                "router.profiles.p.deny[0].penalty",
            ),
            ("[router.aliases]\na = \"smal\"", "router.aliases.a"),
            ("[router.groups]\ng = [\"smal\"]", "router.groups.g"),
            (
                "[router.llm_judge]\nmodel = \"smal\"",
                "router.llm_judge.model",
            ),
            (
                "[router.llm_judge]\nmodel = \"slow\"\ntimeout_ms = 5001\n\
                 [providers.two]\nbase_url = \"http://localhost:2/v1\"\ntimeout_ms = 5000\n\
                 [models.slow]\nprovider = \"two\"\nmodel = \"slow-1\"\n\
                 context_window = 8192\ncapabilities = [\"chat\"]",
                "router.llm_judge.timeout_ms",
            ),
            (
                "[router.llm_judge]\nmodel = \"small\"\nshortlist = { size = 1 }",
                "router.llm_judge.shortlist.size",
            ),
            (
                "[router.llm_judge]\nmodel = \"big\"\nbudget = { max_estimated_cost = 0.001 }",
                "router.llm_judge.budget.max_estimated_cost",
            ),
            (
                "[providers.box.introspection]\nlimits = true",
                "providers.box.introspection.limits",
            ),
            (
                "[providers.codex]\nkind = \"openai-codex\"\nbase_url = \"http://localhost\"",
                "providers.codex.base_url",
            ),
            (
                "[[providers.box.resource_pools]]\nid = \"p\"\nunit = \"euro\"",
                "providers.box.resource_pools.p.unit",
            ),
            (
                "[models.m]\nprovider = \"box\"\nmodel = \"m\"\ncapabilities = [\"chat\"]",
                "models.m.context_window",
            ),
            (
                "[models.m]\nprovider = \"box\"\nmodel = \"m\"\ncontext_window = 1000\n\
                 capabilities = [\"chat\", \"visoin\"]",
                "models.m.capabilities",
            ),
            (
                "[models.m]\nprovider = \"box\"\nmodel = \"m\"\ncontext_window = 1000\n\
                 capabilities = [\"chat\"]\noutput_cost_per_million = 3.0",
                "models.m.input_cost_per_million",
            ),
        ] {
            let config = base_with(toml);
            assert_eq!(mistakes(&config), Vec::<String>::new(), "{toml}");
            assert_eq!(warnings(&config), [setting], "{toml}");
        }
        assert_eq!(
            warnings(&config("[router]\ndebug_headers = true")),
            ["router.debug_headers"]
        );
    }

    #[test]
    fn provider_settings_without_effect_are_warnings() {
        for (toml, setting) in [
            (
                "[providers.codex]\nkind = \"openai-codex\"\npreset = \"openai\"",
                "providers.codex.preset",
            ),
            (
                "[providers.two]\nbase_url = \"http://localhost\"\nauth_profile = \"p\"",
                "providers.two.auth_profile",
            ),
        ] {
            assert_eq!(warnings(&base_with(toml)), [setting], "{toml}");
        }
    }

    #[test]
    fn every_provider_kind_can_omit_request_fields() {
        for kind in ["open-ai-compatible", "anthropic", "openai-codex"] {
            let mut config = base_with(&format!(
                "[providers.two]\nkind = \"{kind}\"\nomit_request_fields = [\"seed\"]\n\
                 controls = {{ omit_request_fields = [\"stop\"] }}"
            ));
            if kind == "open-ai-compatible" {
                let provider = config.providers.get_mut("two").expect("it is configured");
                provider.base_url = Some("http://localhost:2/v1".to_string());
            }
            assert_eq!(warnings(&config), Vec::<String>::new(), "{kind}");
        }
    }

    #[test]
    fn aliases_and_variants_are_known_models() {
        let config = base_with(
            r#"
            [router.aliases]
            quick = "small"
            [router.groups]
            all = ["quick", "small", "big__reasoning_effort_low"]
            [providers.box.controls.virtual_variants]
            reasoning_efforts = ["low"]
            "#,
        );

        assert_eq!(warnings(&config), Vec::<String>::new());
    }

    #[test]
    fn a_stored_credential_needs_no_environment_variable() {
        let provider = "[providers.two]\nbase_url = \"http://localhost:2/v1\"\n\
                        api_key_env = \"BROUTER_TEST_UNSET\"";

        assert_eq!(
            warnings(&base_with(provider)),
            ["providers.two.api_key_env"]
        );
        assert_eq!(
            warnings(&base_with(&format!("{provider}\nauth_profile = \"p\""))),
            Vec::<String>::new()
        );
    }

    #[test]
    fn local_only_rules_need_a_local_model() {
        let mut config = base_with("[[router.rules]]\nname = \"r\"\nobjective = \"local\"");
        assert_eq!(warnings(&config), Vec::<String>::new());

        config.models.remove("small");
        config.router.default_judge = false;
        assert_eq!(warnings(&config), ["router.rules.r.objective"]);
    }

    #[test]
    fn the_default_judge_needs_a_known_price() {
        let mut config = base_with("");
        let big = config.models.get_mut("big").expect("the model exists");
        big.input_cost_per_million = None;
        big.output_cost_per_million = None;

        assert_eq!(warnings(&config), ["router.default_judge"]);
        config.router.default_judge = false;
        assert_eq!(warnings(&config), Vec::<String>::new());
    }

    #[test]
    fn the_range_of_a_rule_without_a_condition_is_a_warning() {
        let rule = "[[router.rules]]\nname = \"r\"\nwhole_conversation = true";
        let path = "router.rules.r.whole_conversation";
        assert_eq!(warnings(&base_with(rule)), [path]);
        let rule = format!("{rule}\nintent = \"coding\"");
        assert_eq!(warnings(&base_with(&rule)), [""; 0]);
    }

    #[test]
    fn a_rule_cannot_ask_a_judge_that_does_not_exist() {
        let mut config = base_with("[[router.rules]]\nname = \"r\"\nllm_judge = true");
        assert_eq!(warnings(&config), Vec::<String>::new());

        config.router.default_judge = false;
        assert_eq!(warnings(&config), ["router.rules.r.llm_judge"]);
    }
}

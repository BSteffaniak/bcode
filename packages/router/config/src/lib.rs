#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Configuration loading, validation, and conversion helpers for brouter.

mod validation;

use std::path::{Path, PathBuf};
use std::time::Duration;

use brouter_catalog::FallbackCatalog;
use brouter_catalog_models::{
    MetadataOverrideMode, MetadataProvenance, MetadataSource, ResolvedModelMetadata,
};
use brouter_config_models::{
    BrouterConfig, CandidateSelectorConfig, DenyRuleConfig, LlmJudgeConfig, ProviderConfig,
    ProviderIntrospectionConfig, ProviderKind, non_empty_env,
};
use brouter_introspection_models::{CatalogModel, IntrospectionSnapshot, MetadataField};
use brouter_provider_models::{ModelCapability, ModelId, ProviderId, RouteableModel};
use brouter_router_models::{
    CandidateDenyRule, CandidateSelector, ContextPolicy, JudgeConfig, JudgeOutput,
    JudgeShortlistConfig, JudgeTrigger, PromptIntent, RoutingObjective, RoutingProfile,
    RoutingRule, ScoringWeights,
};
use thiserror::Error;

pub use validation::{
    ConfigProblem, hidden_price_warnings, validate_config, validate_config_warnings,
};

/// Configuration loading and validation error.
#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("failed to find configuration file, tried: {paths}")]
    ConfigPathNotFound { paths: String },
    /// The user names a file that is not there. No other file is used instead.
    #[error("configuration file {path}, named by {named_by}, does not exist")]
    NamedConfigNotFound {
        path: String,
        /// `--config` or `BROUTER_CONFIG`.
        named_by: &'static str,
    },
    #[error("failed to read configuration file {path}: {source}")]
    Read {
        path: String,
        source: std::io::Error,
    },
    #[error("failed to parse configuration file {path}: {source}")]
    Parse {
        path: String,
        source: toml::de::Error,
    },
    /// The configuration does not mean what it says; all mistakes are listed.
    #[error("{}", mistakes.iter().map(ToString::to_string).collect::<Vec<_>>().join("\n"))]
    Invalid { mistakes: Vec<ConfigProblem> },
}

/// Resolves a brouter config file path using the following priority:
///
/// 1. `cli_path` — an explicit path passed via `--config`
/// 2. `$BROUTER_CONFIG` environment variable
/// 3. XDG default: `$XDG_CONFIG_HOME/brouter/brouter.toml`,
///    falling back to `$HOME/.config/brouter/brouter.toml`
/// 4. `./brouter.toml` as a last resort
///
/// Only the last two are optional places. A path that the user names in one of the first
/// two ways is used or is an error. An empty `$BROUTER_CONFIG` counts as unset.
///
/// # Errors
///
/// Returns an error when:
///
/// * The file named by `cli_path` or `$BROUTER_CONFIG` does not exist
///   ([`ConfigError::NamedConfigNotFound`]).
/// * None is named and there is none at the default places
///   ([`ConfigError::ConfigPathNotFound`]).
pub fn resolve_config_path(cli_path: Option<&Path>) -> Result<PathBuf, ConfigError> {
    if let Some(path) = named_config_path(cli_path)? {
        return Ok(path);
    }
    let mut candidates = xdg_config_path().into_iter().collect::<Vec<_>>();
    candidates.push(PathBuf::from("brouter.toml"));
    if let Some(path) = candidates.iter().find(|path| path.exists()) {
        return Ok(path.clone());
    }
    let paths = candidates
        .iter()
        .map(|p| p.display().to_string())
        .collect::<Vec<_>>()
        .join(", ");
    Err(ConfigError::ConfigPathNotFound { paths })
}

/// Returns the config file that the user names, with `cli_path` or else with
/// `$BROUTER_CONFIG`, or `None` if they name none.
///
/// # Errors
///
/// Returns [`ConfigError::NamedConfigNotFound`] when the file does not exist.
pub fn named_config_path(cli_path: Option<&Path>) -> Result<Option<PathBuf>, ConfigError> {
    let named = cli_path.map(|path| (path.to_path_buf(), "--config"));
    let named = named.or_else(|| {
        std::env::var_os("BROUTER_CONFIG")
            .filter(|path| !path.is_empty())
            .map(|path| (PathBuf::from(path), "BROUTER_CONFIG"))
    });
    match named {
        // A file that cannot be checked is reported when it is read.
        Some((path, named_by)) if matches!(path.try_exists(), Ok(false)) => {
            Err(ConfigError::NamedConfigNotFound {
                path: path.display().to_string(),
                named_by,
            })
        }
        named => Ok(named.map(|(path, _)| path)),
    }
}

fn xdg_config_path() -> Option<PathBuf> {
    let config_home = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME").map(|h| {
                let mut p = PathBuf::from(h);
                p.push(".config");
                p
            })
        })?;
    let mut p = config_home;
    p.push("brouter");
    p.push("brouter.toml");
    Some(p)
}

/// Loads and validates a brouter TOML configuration file.
///
/// [`apply_default_config`] is applied to the parsed configuration before it is
/// validated, so the result can differ from the file contents.
///
/// # Errors
///
/// Returns an error when:
///
/// * The file cannot be read.
/// * The TOML cannot be parsed or holds an unknown key.
/// * The parsed configuration is invalid, see [`validate_config`].
pub fn load_config(path: &Path) -> Result<BrouterConfig, ConfigError> {
    let contents = std::fs::read_to_string(path).map_err(|source| ConfigError::Read {
        path: path.display().to_string(),
        source,
    })?;
    let mut config =
        toml::from_str::<BrouterConfig>(&contents).map_err(|source| ConfigError::Parse {
            path: path.display().to_string(),
            source,
        })?;
    apply_default_config(&mut config);
    validate_config(&config)?;
    Ok(config)
}

/// Expands a leading `~/` in a configured path to the home directory.
#[must_use]
pub fn expand_user_path(path: &str) -> PathBuf {
    if let Some(stripped) = path.strip_prefix("~/")
        && let Some(home) = std::env::var_os("HOME")
    {
        return PathBuf::from(home).join(stripped);
    }
    PathBuf::from(path)
}

/// Returns the telemetry database that a configuration names, or `None` if
/// telemetry is disabled or has no database.
#[must_use]
pub fn telemetry_database_path(config: &BrouterConfig) -> Option<PathBuf> {
    if config.telemetry.disabled {
        return None;
    }
    config
        .telemetry
        .database_path
        .as_deref()
        .map(expand_user_path)
}

/// Applies provider presets, environment auto-detection, and default policies.
///
/// What is configured explicitly stays as it is, but an empty list counts as unset.
pub fn apply_default_config(config: &mut BrouterConfig) {
    apply_provider_presets(config);
    apply_env_provider_autodetection(config);
    apply_default_dynamic_policy(config);
    apply_default_provider_introspection(config);
    apply_default_metadata_policy(config);
    apply_default_telemetry(config);
    // Apply auto-detected omit_request_fields after presets and manual configs
    apply_default_omit_request_fields(config);
}

fn apply_provider_presets(config: &mut BrouterConfig) {
    for (provider_id, provider) in &mut config.providers {
        let preset = provider
            .preset
            .as_deref()
            .unwrap_or(provider_id)
            .to_lowercase();
        // The provider id is only a hint, which an explicit other kind refutes. An explicit
        // preset still gives its address and key to another kind, but Codex has its own.
        let is_other_kind = provider.kind.is_some() && provider.kind != preset_kind(&preset);
        let is_codex = provider.kind == Some(ProviderKind::OpenaiCodex);
        if is_other_kind && (provider.preset.is_none() || is_codex) {
            continue;
        }
        apply_provider_preset(provider, &preset);
    }
}

/// Returns the provider kind of a preset, or `None` for an unknown preset.
fn preset_kind(preset: &str) -> Option<ProviderKind> {
    match preset {
        "openrouter" | "openai" | "ollama" | "deepseek" => Some(ProviderKind::OpenAiCompatible),
        "anthropic" => Some(ProviderKind::Anthropic),
        _ => None,
    }
}

fn apply_provider_preset(provider: &mut ProviderConfig, preset: &str) {
    let Some(kind) = preset_kind(preset) else {
        return;
    };
    provider.kind.get_or_insert(kind);
    provider.introspection.enabled.get_or_insert(true);
    match preset {
        "openrouter" => {
            provider
                .base_url
                .get_or_insert_with(|| "https://openrouter.ai/api/v1".to_string());
            provider
                .api_key_env
                .get_or_insert_with(|| "OPENROUTER_API_KEY".to_string());
            provider.introspection.account.get_or_insert(true);
        }
        "openai" => {
            provider
                .base_url
                .get_or_insert_with(|| "https://api.openai.com/v1".to_string());
            provider
                .api_key_env
                .get_or_insert_with(|| "OPENAI_API_KEY".to_string());
        }
        "anthropic" => {
            provider
                .base_url
                .get_or_insert_with(|| "https://api.anthropic.com/v1".to_string());
            provider
                .api_key_env
                .get_or_insert_with(|| "ANTHROPIC_API_KEY".to_string());
        }
        "ollama" => {
            provider.base_url.get_or_insert_with(|| {
                ollama_base_url(std::env::var("OLLAMA_HOST").ok().as_deref())
            });
        }
        "deepseek" => {
            provider
                .base_url
                .get_or_insert_with(|| "https://api.deepseek.com/v1".to_string());
            provider
                .api_key_env
                .get_or_insert_with(|| "DEEPSEEK_API_KEY".to_string());
        }
        _ => {}
    }
}

/// Returns the API root for a value of `OLLAMA_HOST`, which Ollama also reads as the
/// address to listen on. Scheme, host and port are all optional in it.
fn ollama_base_url(host: Option<&str>) -> String {
    let host = host.unwrap_or_default().trim().trim_end_matches('/');
    if host.contains("://") {
        return format!("{host}/v1");
    }
    let (host, path) = host.split_once('/').unwrap_or((host, ""));
    let path = if path.is_empty() {
        String::new()
    } else {
        format!("/{path}")
    };
    // More than one colon outside of brackets is an IPv6 address without a port.
    let (name, port) = if host.matches(':').count() > 1 && !host.starts_with('[') {
        (format!("[{host}]"), None)
    } else {
        match host.rsplit_once(':') {
            Some((name, port)) if !port.contains(']') => (name.to_string(), Some(port)),
            _ => (host.to_string(), None),
        }
    };
    let name = match name.as_str() {
        "" => "localhost",
        // To listen on every address is no address to connect to.
        "0.0.0.0" => "127.0.0.1",
        "[::]" => "[::1]",
        name => name,
    };
    let port = port.filter(|port| !port.is_empty()).unwrap_or("11434");
    format!("http://{name}:{port}{path}/v1")
}

fn apply_env_provider_autodetection(config: &mut BrouterConfig) {
    // An empty variable is no credential, so a provider would only fail with it.
    let is_set = |name| non_empty_env(name).is_some();
    if is_set("OPENROUTER_API_KEY") {
        insert_auto_provider(config, "openrouter", "openrouter");
    }
    if is_set("OPENAI_API_KEY") {
        insert_auto_provider(config, "openai", "openai");
    }
    if is_set("ANTHROPIC_API_KEY") {
        insert_auto_provider(config, "anthropic", "anthropic");
    }
    if is_set("OLLAMA_HOST") {
        insert_auto_provider(config, "ollama", "ollama");
    }
    if is_set("DEEPSEEK_API_KEY") {
        insert_auto_provider(config, "deepseek", "deepseek");
    }
}

fn insert_auto_provider(config: &mut BrouterConfig, provider_id: &str, preset: &str) {
    if config.providers.contains_key(provider_id) {
        return;
    }
    let mut provider = ProviderConfig {
        kind: None,
        preset: Some(preset.to_string()),
        base_url: None,
        wire_api: None,
        api_key_env: None,
        timeout_ms: Some(60_000),
        max_estimated_cost: None,
        auth_backend: None,
        auth_profile: None,
        auth_vault_path: None,
        introspection: ProviderIntrospectionConfig::default(),
        resource_pools: Vec::new(),
        controls: brouter_config_models::ProviderControlsConfig::default(),
        virtual_variants: brouter_config_models::VirtualVariantsConfig::default(),
        attribute_mappings: std::collections::BTreeMap::new(),
        omit_request_fields: Vec::new(),
    };
    apply_provider_preset(&mut provider, preset);
    config.providers.insert(provider_id.to_string(), provider);
}

/// Returns default `omit_request_fields` based on the provider `base_url`.
/// This is the auto-detection layer - only applied if manual config is empty.
fn default_omit_request_fields(_kind: ProviderKind, base_url: Option<&str>) -> Vec<String> {
    // DeepSeek: requires omitting reasoning_effort and thinking
    // Their API errors if these fields are sent without proper handling
    if let Some(url) = base_url {
        let url_lower = url.to_lowercase();
        if url_lower.contains("deepseek.com") || url_lower.contains("deepseekai") {
            return vec!["reasoning_effort".to_string(), "thinking".to_string()];
        }
    }
    // Add more provider-specific auto-detection here as needed
    Vec::new()
}

/// Applies auto-detected `omit_request_fields` for providers that don't have manual config.
/// Priority: Attribute-level > Provider-level Manual > Provider-level Auto-detected
fn apply_default_omit_request_fields(config: &mut BrouterConfig) {
    for provider in config.providers.values_mut() {
        // Only auto-detect if declarative and legacy manual config is empty.
        if provider.controls.omit_request_fields.is_empty()
            && provider.omit_request_fields.is_empty()
        {
            let detected =
                default_omit_request_fields(provider.kind(), provider.base_url.as_deref());
            if !detected.is_empty() {
                provider.controls.omit_request_fields = detected;
            }
        }
    }
}

fn apply_default_provider_introspection(config: &mut BrouterConfig) {
    for (provider_id, provider) in &mut config.providers {
        if provider.introspection.disabled {
            continue;
        }
        match provider.kind() {
            ProviderKind::OpenaiCodex => {
                provider.introspection.enabled.get_or_insert(true);
                provider.introspection.account.get_or_insert(true);
                provider.introspection.limits.get_or_insert(true);
                apply_openai_codex_control_defaults(provider);
            }
            ProviderKind::OpenAiCompatible => {
                if provider.base_url.is_some() {
                    provider.introspection.enabled.get_or_insert(true);
                }
                if is_openrouter_like(provider_id, provider) {
                    provider.introspection.account.get_or_insert(true);
                }
            }
            ProviderKind::Anthropic => {
                if provider.base_url.is_some() || provider.api_key_env.is_some() {
                    provider.introspection.enabled.get_or_insert(true);
                }
            }
        }
    }
}

fn apply_openai_codex_control_defaults(provider: &mut ProviderConfig) {
    if provider.controls.virtual_variants.service_tiers.is_empty()
        && provider.virtual_variants.service_tiers.is_empty()
    {
        provider.controls.virtual_variants.service_tiers =
            vec!["standard".to_string(), "priority".to_string()];
    }
    if provider
        .controls
        .virtual_variants
        .reasoning_efforts
        .is_empty()
        && provider.virtual_variants.reasoning_efforts.is_empty()
    {
        provider.controls.virtual_variants.reasoning_efforts =
            vec!["low".to_string(), "medium".to_string(), "high".to_string()];
    }
    ensure_control_mapping(
        provider,
        "latency_class",
        "priority",
        Some((
            "service_tier",
            serde_json::Value::String("priority".to_string()),
        )),
        &[],
    );
    ensure_control_mapping(
        provider,
        "latency_class",
        "standard",
        None,
        &["service_tier"],
    );
}

fn ensure_control_mapping(
    provider: &mut ProviderConfig,
    attribute: &str,
    value: &str,
    request_field: Option<(&str, serde_json::Value)>,
    omit_fields: &[&str],
) {
    let mapping = provider
        .controls
        .attribute_mappings
        .entry(attribute.to_string())
        .or_default()
        .entry(value.to_string())
        .or_default();
    if let Some((field, field_value)) = request_field {
        mapping
            .request_fields
            .entry(field.to_string())
            .or_insert(field_value);
    }
    for field in omit_fields {
        if !mapping
            .omit_request_fields
            .iter()
            .any(|existing| existing == field)
        {
            mapping.omit_request_fields.push((*field).to_string());
        }
    }
}

fn is_openrouter_like(provider_id: &str, provider: &ProviderConfig) -> bool {
    provider_id.contains("openrouter")
        || provider
            .base_url
            .as_deref()
            .is_some_and(|url| url.contains("openrouter.ai"))
}

fn apply_default_metadata_policy(config: &mut BrouterConfig) {
    if !config
        .providers
        .values()
        .any(|provider| provider.introspection.is_enabled())
    {
        return;
    }
    if config.router.metadata.cache_path.is_none() {
        config.router.metadata.cache_path = Some(default_state_file("introspection.json"));
    }
}

fn apply_default_telemetry(config: &mut BrouterConfig) {
    if config.telemetry.disabled {
        return;
    }
    if config.telemetry.database_path.is_none() {
        config.telemetry.database_path = Some(default_state_file("brouter.db"));
    }
}

fn default_state_file(file_name: &str) -> String {
    bcode_config::default_state_dir()
        .join("router")
        .join(file_name)
        .display()
        .to_string()
}

fn apply_default_dynamic_policy(config: &mut BrouterConfig) {
    config
        .router
        .dynamic_policy
        .disable_attributes_when_low
        .entry("latency_class".to_string())
        .or_insert_with(|| "priority".to_string());
    config
        .router
        .dynamic_policy
        .disable_attributes_when_low
        .entry("reasoning_effort".to_string())
        .or_insert_with(|| "high".to_string());
}

/// Converts router scoring configuration into concrete scoring weights.
#[must_use]
pub fn scoring_weights(config: &BrouterConfig) -> ScoringWeights {
    let defaults = ScoringWeights::default();
    ScoringWeights {
        quality_weight: config
            .router
            .scoring
            .quality_weight
            .unwrap_or(defaults.quality_weight),
        balanced_cost_weight: config
            .router
            .scoring
            .balanced_cost_weight
            .unwrap_or(defaults.balanced_cost_weight),
        cheapest_cost_weight: config
            .router
            .scoring
            .cheapest_cost_weight
            .unwrap_or(defaults.cheapest_cost_weight),
        local_bonus: config
            .router
            .scoring
            .local_bonus
            .unwrap_or(defaults.local_bonus),
        strongest_quality_weight: config
            .router
            .scoring
            .strongest_quality_weight
            .unwrap_or(defaults.strongest_quality_weight),
        first_message_reasoning_bonus: config
            .router
            .scoring
            .first_message_reasoning_bonus
            .unwrap_or(defaults.first_message_reasoning_bonus),
        code_bonus: config
            .router
            .scoring
            .code_bonus
            .unwrap_or(defaults.code_bonus),
        reasoning_bonus: config
            .router
            .scoring
            .reasoning_bonus
            .unwrap_or(defaults.reasoning_bonus),
        policy_penalty: config
            .router
            .scoring
            .policy_penalty
            .unwrap_or(defaults.policy_penalty),
    }
}

/// Converts the configured LLM judge into a runtime judge config.
///
/// Returns `None` when no LLM judge is configured.
#[must_use]
pub fn llm_judge_config(config: &BrouterConfig) -> Option<JudgeConfig> {
    config.router.llm_judge.as_ref().map(judge_config)
}

fn judge_config(cfg: &LlmJudgeConfig) -> JudgeConfig {
    let timeout_ms = cfg.timeout_ms.unwrap_or(LlmJudgeConfig::DEFAULT_TIMEOUT_MS);
    JudgeConfig {
        model: ModelId::new(cfg.model.clone()),
        provider: cfg.provider.as_ref().map(|p| ProviderId::new(p.clone())),
        system_prompt: cfg.system_prompt.clone(),
        timeout: Duration::from_millis(timeout_ms),
        fallback_timeout: Duration::from_millis(timeout_ms.min(LlmJudgeConfig::PICKED_TIMEOUT_MS)),
        trigger: JudgeTrigger {
            score_gap_threshold: cfg.trigger.score_gap_threshold,
            rule_triggered: cfg.trigger.rule_triggered,
        },
        shortlist: JudgeShortlistConfig {
            size: cfg.shortlist.size,
            min_score: cfg.shortlist.min_score,
            deny: cfg.shortlist.deny.iter().map(selector_config).collect(),
        },
        output: JudgeOutput {
            structured: cfg.output.structured,
            max_tokens: cfg.output.max_tokens,
            temperature: cfg.output.temperature,
        },
        max_estimated_cost: cfg.budget.max_estimated_cost,
    }
}

/// Returns the explicit LLM judge config or, if `default_judge` is on, a default judge.
///
/// The default judge has the default settings, except that its time limit is
/// [`LlmJudgeConfig::PICKED_TIMEOUT_MS`], and uses the cheapest chat-capable
/// entry in `models` whose prices are both known, comparing input cost, then output
/// cost, quality, and id. Returns `None` if there is no such entry or fewer than two
/// entries are chat-capable.
#[must_use]
pub fn llm_judge_config_or_default(
    config: &BrouterConfig,
    models: &[RouteableModel],
) -> Option<JudgeConfig> {
    if let Some(config) = llm_judge_config(config) {
        return Some(config);
    }
    if !config.router.default_judge {
        return None;
    }
    let mut chat_models = models
        .iter()
        .filter(|model| model.capabilities.contains(&ModelCapability::Chat))
        .collect::<Vec<_>>();
    if chat_models.len() < 2 {
        return None;
    }
    chat_models.retain(|model| model.metadata.has_known_price);
    chat_models.sort_by(|left, right| {
        left.input_cost_per_million
            .total_cmp(&right.input_cost_per_million)
            .then_with(|| {
                left.output_cost_per_million
                    .total_cmp(&right.output_cost_per_million)
            })
            .then_with(|| left.quality.cmp(&right.quality))
            .then_with(|| left.id.as_str().cmp(right.id.as_str()))
    });
    let model = chat_models.first()?;
    Some(judge_config(&LlmJudgeConfig {
        model: model.id.to_string(),
        provider: Some(model.provider.to_string()),
        timeout_ms: Some(LlmJudgeConfig::PICKED_TIMEOUT_MS),
        ..LlmJudgeConfig::default()
    }))
}

/// Converts context configuration into a runtime context policy.
#[must_use]
pub const fn context_policy(config: &BrouterConfig) -> ContextPolicy {
    ContextPolicy {
        safety_margin_ratio: config.router.context.safety_margin_ratio,
        preserve_session_context_floor: config.router.context.preserve_session_context_floor,
        allow_context_downgrade: config.router.context.allow_context_downgrade,
    }
}

/// Converts configured router profiles into runtime routing profiles.
///
/// The result also holds the built-in `balanced`, `cheap`, `fast`, `strong`,
/// `local`, and `conserve_quota` profiles. A configured profile with the same name
/// replaces the built-in one.
///
/// Unrecognized objective names, which [`validate_config`] rejects, become
/// `balanced`. A selector with an unrecognized capability name matches no model.
#[must_use]
pub fn routing_profiles(
    config: &BrouterConfig,
) -> std::collections::BTreeMap<String, RoutingProfile> {
    let mut profiles = default_routing_profiles();
    profiles.extend(config.router.profiles.iter().map(|(name, profile)| {
        (
            name.clone(),
            RoutingProfile {
                objective: profile
                    .objective
                    .as_deref()
                    .map(RoutingObjective::from_name),
                allow: profile.allow.iter().map(selector_config).collect(),
                deny: profile
                    .deny
                    .iter()
                    .map(|deny| CandidateDenyRule {
                        selector: selector_config(&deny_selector(deny)),
                        reason: deny.reason.clone(),
                        hard: deny.hard,
                        penalty: deny.penalty,
                    })
                    .collect(),
                context_policy: profile.context.as_ref().map(|context| ContextPolicy {
                    safety_margin_ratio: context.safety_margin_ratio,
                    preserve_session_context_floor: context.preserve_session_context_floor,
                    allow_context_downgrade: context.allow_context_downgrade,
                }),
            },
        )
    }));
    profiles
}

fn default_routing_profiles() -> std::collections::BTreeMap<String, RoutingProfile> {
    std::collections::BTreeMap::from([
        (
            "balanced".to_string(),
            RoutingProfile {
                objective: Some(RoutingObjective::Balanced),
                ..RoutingProfile::default()
            },
        ),
        (
            "cheap".to_string(),
            RoutingProfile {
                objective: Some(RoutingObjective::Cheapest),
                ..RoutingProfile::default()
            },
        ),
        (
            "fast".to_string(),
            RoutingProfile {
                objective: Some(RoutingObjective::Fastest),
                ..RoutingProfile::default()
            },
        ),
        (
            "strong".to_string(),
            RoutingProfile {
                objective: Some(RoutingObjective::Strongest),
                ..RoutingProfile::default()
            },
        ),
        (
            "local".to_string(),
            RoutingProfile {
                objective: Some(RoutingObjective::LocalOnly),
                allow: vec![CandidateSelector {
                    capabilities: vec![ModelCapability::Local],
                    ..CandidateSelector::default()
                }],
                ..RoutingProfile::default()
            },
        ),
        (
            "conserve_quota".to_string(),
            RoutingProfile {
                objective: Some(RoutingObjective::Cheapest),
                deny: vec![CandidateDenyRule {
                    selector: CandidateSelector {
                        attributes: std::collections::BTreeMap::from([(
                            "latency_class".to_string(),
                            "priority".to_string(),
                        )]),
                        ..CandidateSelector::default()
                    },
                    reason: "priority lane disabled by default conserve_quota profile".to_string(),
                    hard: true,
                    penalty: None,
                }],
                ..RoutingProfile::default()
            },
        ),
    ])
}

fn selector_config(selector: &CandidateSelectorConfig) -> CandidateSelector {
    CandidateSelector {
        models: selector.models.iter().cloned().map(ModelId::new).collect(),
        upstream_models: selector.upstream_models.clone(),
        providers: selector
            .providers
            .iter()
            .cloned()
            .map(ProviderId::new)
            .collect(),
        capabilities: parse_capabilities(&selector.capabilities),
        unknown_capabilities: selector
            .capabilities
            .iter()
            .filter(|capability| capability.parse::<ModelCapability>().is_err())
            .cloned()
            .collect(),
        attributes: selector.attributes.clone(),
    }
}

/// Returns the matching fields of a deny rule.
fn deny_selector(deny: &DenyRuleConfig) -> CandidateSelectorConfig {
    CandidateSelectorConfig {
        models: deny.models.clone(),
        upstream_models: deny.upstream_models.clone(),
        providers: deny.providers.clone(),
        capabilities: deny.capabilities.clone(),
        attributes: deny.attributes.clone(),
    }
}

/// Converts configured router rules into runtime routing rules.
///
/// A rule with an unrecognized intent is dropped, as it would match other prompts
/// than it says. Unrecognized capability names are dropped too, and unrecognized
/// objective names become `balanced`. [`validate_config`] rejects all of them.
///
/// A rule that does not say whether it checks the whole conversation does so if it
/// looks for words and requires local models, as each request carries all earlier
/// messages.
#[must_use]
pub fn routing_rules(config: &BrouterConfig) -> Vec<RoutingRule> {
    config
        .router
        .rules
        .iter()
        .filter(|rule| {
            rule.intent
                .as_ref()
                .is_none_or(|intent| intent.parse::<PromptIntent>().is_ok())
        })
        .map(|rule| {
            let objective = rule.objective.as_deref().map(RoutingObjective::from_name);
            let prefer_capabilities = parse_capabilities(&rule.prefer_capabilities);
            let require_capabilities = parse_capabilities(&rule.require_capabilities);
            let keeps_words_local = !rule.when_contains.is_empty()
                && (objective == Some(RoutingObjective::LocalOnly)
                    || require_capabilities.contains(&ModelCapability::Local));
            RoutingRule {
                name: rule.name.clone(),
                when_contains: rule
                    .when_contains
                    .iter()
                    .map(|value| value.to_lowercase())
                    .collect(),
                intent: rule
                    .intent
                    .as_deref()
                    .and_then(|intent| intent.parse().ok()),
                whole_conversation: rule.whole_conversation.unwrap_or(keeps_words_local),
                objective,
                prefer_capabilities,
                require_capabilities,
                prefer_attributes: rule.prefer_attributes.clone(),
                require_attributes: rule.require_attributes.clone(),
                llm_judge: rule.llm_judge,
            }
        })
        .collect()
}

/// Converts configured models into router candidates.
///
/// Equivalent to [`routeable_models_with_introspection`] with no snapshots, so the
/// result can include aliases, fallback catalog models, and virtual variants.
#[must_use]
pub fn routeable_models(config: &BrouterConfig) -> Vec<RouteableModel> {
    routeable_models_with_introspection(config, &[])
}

/// Converts configured models into router candidates using live provider snapshots.
///
/// Besides the configured models, the result can include:
///
/// * A candidate for each alias that targets a configured model.
/// * Models discovered in `snapshots` that report a context window.
/// * Fallback catalog models with a context window for configured providers, when
///   `allow_fallback_catalog` is enabled.
/// * Virtual service tier and reasoning effort variants of the above.
///
/// A configured model whose context window cannot be resolved gets `0`. For any model,
/// a price that cannot be resolved is `0` too, and `metadata.has_known_price` is false.
#[must_use]
pub fn routeable_models_with_introspection(
    config: &BrouterConfig,
    snapshots: &[IntrospectionSnapshot],
) -> Vec<RouteableModel> {
    let catalog = FallbackCatalog::default();
    let mut models = config
        .models
        .iter()
        .map(|(id, model)| model_config_to_routeable(config, &catalog, snapshots, id, model))
        .collect::<Vec<_>>();
    for (alias, target) in &config.router.aliases {
        if let Some(model) = config.models.get(target) {
            models.push(model_config_to_routeable(
                config, &catalog, snapshots, alias, model,
            ));
        }
    }
    append_discovered_models(config, snapshots, &mut models);
    if config.router.metadata.allow_fallback_catalog {
        append_fallback_catalog_models(config, &catalog, &mut models);
    }
    append_virtual_variants(config, &mut models);
    for model in &mut models {
        let provider = config.providers.get(model.provider.as_str());
        model.max_estimated_cost = lowest_limit([
            model.max_estimated_cost,
            provider.and_then(|provider| provider.max_estimated_cost),
            config.router.max_estimated_cost,
        ]);
    }
    models
}

/// Returns the lowest limit that is set.
fn lowest_limit(limits: [Option<f64>; 3]) -> Option<f64> {
    limits.into_iter().flatten().reduce(f64::min)
}

fn append_virtual_variants(config: &BrouterConfig, models: &mut Vec<RouteableModel>) {
    let base_models = models.clone();
    for model in base_models {
        let Some(provider) = config.providers.get(model.provider.as_str()) else {
            continue;
        };
        let virtual_variants = provider.effective_virtual_variants();
        let mut service_tiers = virtual_variants.service_tiers;
        if model.attributes.contains_key("latency_class")
            || model.attributes.contains_key("service_tier")
        {
            service_tiers.clear();
        }
        let reasoning_efforts = virtual_variants.reasoning_efforts;
        if service_tiers.is_empty() && reasoning_efforts.is_empty() {
            continue;
        }
        let service_values = if service_tiers.is_empty() {
            vec![None]
        } else {
            service_tiers.into_iter().map(Some).collect()
        };
        let reasoning_values = if reasoning_efforts.is_empty() {
            vec![None]
        } else {
            reasoning_efforts.into_iter().map(Some).collect()
        };
        for service_tier in &service_values {
            for reasoning_effort in &reasoning_values {
                if service_tier.is_none() && reasoning_effort.is_none() {
                    continue;
                }
                let mut variant = model.clone();
                let mut suffix = String::new();
                if let Some(service_tier) = service_tier {
                    variant
                        .attributes
                        .insert("service_tier".to_string(), service_tier.clone());
                    variant
                        .attributes
                        .insert("latency_class".to_string(), service_tier.clone());
                    append_badge(&mut variant.display_badges, service_tier);
                    suffix.push_str("__service_tier_");
                    suffix.push_str(&sanitize_variant_value(service_tier));
                }
                if let Some(reasoning_effort) = reasoning_effort {
                    variant
                        .attributes
                        .insert("reasoning_effort".to_string(), reasoning_effort.clone());
                    append_badge(&mut variant.display_badges, reasoning_effort);
                    suffix.push_str("__reasoning_effort_");
                    suffix.push_str(&sanitize_variant_value(reasoning_effort));
                }
                variant.id = ModelId::new(format!("{}{suffix}", model.id));
                if !models.iter().any(|existing| existing.id == variant.id) {
                    models.push(variant);
                }
            }
        }
    }
}

fn append_badge(badges: &mut Vec<String>, badge: &str) {
    if !badges.iter().any(|existing| existing == badge) {
        badges.push(badge.to_string());
    }
}

fn sanitize_variant_value(value: &str) -> String {
    value
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() {
                ch.to_ascii_lowercase()
            } else {
                '_'
            }
        })
        .collect::<String>()
        .trim_matches('_')
        .to_string()
}

fn append_fallback_catalog_models(
    config: &BrouterConfig,
    catalog: &FallbackCatalog,
    models: &mut Vec<RouteableModel>,
) {
    for (provider_id, provider) in &config.providers {
        let provider_id = ProviderId::new(provider_id.clone());
        let family = provider_family(
            provider_id.as_str(),
            provider.kind(),
            provider.base_url.as_deref(),
        );
        for catalog_model in catalog.models().iter().filter(|model| {
            model.provider_kind == brouter_catalog::provider_kind_name(provider.kind())
                && model.provider_family == family
        }) {
            if models.iter().any(|model| {
                model.provider == provider_id
                    && model.upstream_model == catalog_model.upstream_model
            }) {
                continue;
            }
            if let Some(model) = fallback_catalog_model_to_routeable(&provider_id, catalog_model) {
                models.push(model);
            }
        }
    }
}

fn fallback_catalog_model_to_routeable(
    provider_id: &ProviderId,
    catalog_model: &brouter_catalog_models::CatalogModelMetadata,
) -> Option<RouteableModel> {
    let context_window = catalog_model.context_window?;
    let capabilities = parse_capabilities(&catalog_model.capabilities);
    Some(RouteableModel {
        id: ModelId::new(discovered_model_id(
            provider_id,
            &catalog_model.upstream_model,
        )),
        provider: provider_id.clone(),
        upstream_model: catalog_model.upstream_model.clone(),
        context_window,
        input_cost_per_million: sanitized_cost(
            catalog_model.input_cost_per_million.unwrap_or_default(),
        ),
        output_cost_per_million: sanitized_cost(
            catalog_model.output_cost_per_million.unwrap_or_default(),
        ),
        quality: discovered_quality(&capabilities, &catalog_model.upstream_model),
        capabilities,
        attributes: std::collections::BTreeMap::from([(
            "discovered".to_string(),
            "true".to_string(),
        )]),
        display_badges: Vec::new(),
        max_estimated_cost: None,
        metadata: ResolvedModelMetadata {
            context_window: catalog_provenance(catalog_model),
            max_output_tokens: catalog_model.max_output_tokens,
            max_output_tokens_source: catalog_provenance(catalog_model),
            cost: catalog_provenance(catalog_model),
            has_known_price: are_prices(
                catalog_model.input_cost_per_million,
                catalog_model.output_cost_per_million,
            ),
            capabilities: catalog_provenance(catalog_model),
        },
    })
}

fn append_discovered_models(
    config: &BrouterConfig,
    snapshots: &[IntrospectionSnapshot],
    models: &mut Vec<RouteableModel>,
) {
    for snapshot in snapshots {
        let Some(catalog) = &snapshot.catalog else {
            continue;
        };
        for catalog_model in catalog.models.values() {
            if models.iter().any(|model| {
                model.provider == snapshot.provider
                    && model.upstream_model == catalog_model.upstream_model
            }) {
                continue;
            }
            if let Some(model) = catalog_model_to_routeable(config, snapshot, catalog_model) {
                models.push(model);
            }
        }
    }
}

fn catalog_model_to_routeable(
    config: &BrouterConfig,
    snapshot: &IntrospectionSnapshot,
    catalog_model: &CatalogModel,
) -> Option<RouteableModel> {
    let context_window = catalog_model.fields.context_window.value.filter(is_known)?;
    let mut capabilities = catalog_model
        .fields
        .capabilities
        .value
        .clone()
        .unwrap_or_else(|| vec![ModelCapability::Chat]);
    if snapshot.provider.as_str() == "ollama" && !capabilities.contains(&ModelCapability::Local) {
        capabilities.push(ModelCapability::Local);
    }
    let mut attributes = discovered_attributes(config, snapshot, catalog_model);
    // No provider says whether a model can write code. Models that call tools are made for
    // agents, so they likely can. The router uses them for code if no other model can.
    if capabilities.contains(&ModelCapability::Tools)
        && !capabilities.contains(&ModelCapability::Code)
    {
        capabilities.push(ModelCapability::Code);
        attributes.insert("guessed_code".to_string(), "true".to_string());
    }
    let model_id = discovered_model_id(&snapshot.provider, &catalog_model.upstream_model);
    Some(RouteableModel {
        id: ModelId::new(model_id),
        provider: snapshot.provider.clone(),
        upstream_model: catalog_model.upstream_model.clone(),
        context_window,
        input_cost_per_million: sanitized_cost(
            catalog_model
                .fields
                .input_cost_per_million
                .value
                .unwrap_or_default(),
        ),
        output_cost_per_million: sanitized_cost(
            catalog_model
                .fields
                .output_cost_per_million
                .value
                .unwrap_or_default(),
        ),
        quality: discovered_quality(&capabilities, &catalog_model.upstream_model),
        capabilities,
        attributes,
        display_badges: Vec::new(),
        max_estimated_cost: None,
        metadata: ResolvedModelMetadata {
            context_window: catalog_model.fields.context_window.provenance.clone(),
            max_output_tokens: catalog_model.fields.max_output_tokens.value,
            max_output_tokens_source: catalog_model.fields.max_output_tokens.provenance.clone(),
            cost: catalog_model
                .fields
                .input_cost_per_million
                .provenance
                .clone(),
            has_known_price: are_prices(
                catalog_model.fields.input_cost_per_million.value,
                catalog_model.fields.output_cost_per_million.value,
            ),
            capabilities: catalog_model.fields.capabilities.provenance.clone(),
        },
    })
}

fn model_config_to_routeable(
    config: &BrouterConfig,
    catalog: &FallbackCatalog,
    snapshots: &[IntrospectionSnapshot],
    id: &str,
    model: &brouter_config_models::ModelConfig,
) -> RouteableModel {
    let catalog_model = cataloged_model(config, catalog, model);
    let live_model = live_catalog_model(snapshots, &model.provider, &model.model);
    let resolved = resolve_model_metadata(model, live_model, catalog_model);
    RouteableModel {
        id: ModelId::new(id.to_string()),
        provider: ProviderId::new(model.provider.clone()),
        upstream_model: model.model.clone(),
        context_window: resolved.context_window,
        input_cost_per_million: resolved.input_cost_per_million,
        output_cost_per_million: resolved.output_cost_per_million,
        quality: model
            .quality
            .unwrap_or_else(|| inferred_quality(&model.capabilities)),
        capabilities: resolved.capabilities,
        attributes: model.attributes.clone(),
        display_badges: model.display_badges.clone(),
        max_estimated_cost: model.max_estimated_cost,
        metadata: resolved.metadata,
    }
}

/// Finds a configured model in the fallback catalog.
fn cataloged_model<'a>(
    config: &BrouterConfig,
    catalog: &'a FallbackCatalog,
    model: &brouter_config_models::ModelConfig,
) -> Option<&'a brouter_catalog_models::CatalogModelMetadata> {
    let provider = config.providers.get(&model.provider)?;
    let family = provider_family(
        &model.provider,
        provider.kind(),
        provider.base_url.as_deref(),
    );
    catalog.find(provider.kind(), &family, &model.model)
}

#[derive(Debug, Clone)]
struct ResolvedMetadataValues {
    context_window: u32,
    input_cost_per_million: f64,
    output_cost_per_million: f64,
    capabilities: Vec<ModelCapability>,
    metadata: ResolvedModelMetadata,
}

fn resolve_model_metadata(
    model: &brouter_config_models::ModelConfig,
    live_model: Option<&CatalogModel>,
    catalog_model: Option<&brouter_catalog_models::CatalogModelMetadata>,
) -> ResolvedMetadataValues {
    let override_config = model.metadata_overrides.as_ref();
    let override_mode = override_config
        .map_or_default(|overrides| MetadataOverrideMode::from_name(&overrides.mode));
    let context_resolution = resolve_context_window(
        model,
        live_model,
        catalog_model,
        override_config,
        override_mode,
    );
    let cost_resolution = resolve_cost(
        model,
        live_model,
        catalog_model,
        override_config,
        override_mode,
    );
    let capabilities_resolution = resolve_capabilities(
        model,
        live_model,
        catalog_model,
        override_config,
        override_mode,
    );
    let max_output_resolution =
        resolve_max_output_tokens(live_model, catalog_model, override_config, override_mode);

    ResolvedMetadataValues {
        context_window: context_resolution.0,
        input_cost_per_million: cost_resolution.0,
        output_cost_per_million: cost_resolution.1,
        capabilities: capabilities_resolution.0,
        metadata: ResolvedModelMetadata {
            context_window: context_resolution.1,
            max_output_tokens: max_output_resolution.0,
            max_output_tokens_source: max_output_resolution.1,
            cost: cost_resolution.2,
            has_known_price: cost_resolution.3,
            capabilities: capabilities_resolution.1,
        },
    }
}

/// Returns whether a reported context window is one. Some providers report 0 for
/// a size they do not know.
#[allow(clippy::trivially_copy_pass_by_ref)]
const fn is_known(context_window: &u32) -> bool {
    *context_window > 0
}

fn resolve_context_window(
    model: &brouter_config_models::ModelConfig,
    live_model: Option<&CatalogModel>,
    catalog_model: Option<&brouter_catalog_models::CatalogModelMetadata>,
    override_config: Option<&brouter_config_models::ModelMetadataOverridesConfig>,
    override_mode: MetadataOverrideMode,
) -> (u32, MetadataProvenance) {
    if override_mode == MetadataOverrideMode::Force
        && let Some(value) = override_config.and_then(|overrides| overrides.context_window)
    {
        return (
            value,
            override_provenance(override_config, MetadataSource::UserForcedOverride),
        );
    }
    if let Some(field) = live_model.map(|model| &model.fields.context_window)
        && let Some(value) = field.value.filter(is_known)
    {
        return (value, field.provenance.clone());
    }
    if let Some(value) = model.context_window {
        return (value, MetadataProvenance::new(MetadataSource::UserConfig));
    }
    if override_mode == MetadataOverrideMode::Fallback
        && let Some(value) = override_config.and_then(|overrides| overrides.context_window)
    {
        return (
            value,
            override_provenance(override_config, MetadataSource::UserVerifiedFallback),
        );
    }
    if let Some(catalog_model) = catalog_model
        && let Some(value) = catalog_model.context_window
    {
        return (value, catalog_provenance(catalog_model));
    }
    (0, MetadataProvenance::new(MetadataSource::Unknown))
}

/// Resolves the input and the output price, each from its best source, and whether
/// both are known.
///
/// The provenance is that of the input price, or of the output price if the
/// input price is unknown.
fn resolve_cost(
    model: &brouter_config_models::ModelConfig,
    live_model: Option<&CatalogModel>,
    catalog_model: Option<&brouter_catalog_models::CatalogModelMetadata>,
    override_config: Option<&brouter_config_models::ModelMetadataOverridesConfig>,
    override_mode: MetadataOverrideMode,
) -> (f64, f64, MetadataProvenance, bool) {
    let live = live_model.map(|model| &model.fields);
    let input = resolve_price(
        override_config.and_then(|overrides| overrides.input_cost_per_million),
        live.map(|fields| &fields.input_cost_per_million),
        model.input_cost_per_million,
        catalog_model.and_then(|model| model.input_cost_per_million),
        (override_config, override_mode, catalog_model),
    );
    let output = resolve_price(
        override_config.and_then(|overrides| overrides.output_cost_per_million),
        live.map(|fields| &fields.output_cost_per_million),
        model.output_cost_per_million,
        catalog_model.and_then(|model| model.output_cost_per_million),
        (override_config, override_mode, catalog_model),
    );
    let price =
        |resolved: &Option<(f64, MetadataProvenance)>| resolved.as_ref().map(|(price, _)| *price);
    let has_known_price = are_prices(price(&input), price(&output));
    (
        sanitized_cost(price(&input).unwrap_or_default()),
        sanitized_cost(price(&output).unwrap_or_default()),
        input
            .or(output)
            .map_or_else(MetadataProvenance::default, |(_, provenance)| provenance),
        has_known_price,
    )
}

/// Resolves one price from its override, configured, live and catalog values. A
/// configured price of 0 is a price like any other.
fn resolve_price(
    overridden: Option<f64>,
    live: Option<&MetadataField<f64>>,
    configured: Option<f64>,
    cataloged: Option<f64>,
    (override_config, override_mode, catalog_model): (
        Option<&brouter_config_models::ModelMetadataOverridesConfig>,
        MetadataOverrideMode,
        Option<&brouter_catalog_models::CatalogModelMetadata>,
    ),
) -> Option<(f64, MetadataProvenance)> {
    let overridden = |mode, source| {
        overridden
            .filter(|_| override_mode == mode)
            .map(|price| (price, override_provenance(override_config, source)))
    };
    overridden(
        MetadataOverrideMode::Force,
        MetadataSource::UserForcedOverride,
    )
    .or_else(|| {
        configured.map(|price| (price, MetadataProvenance::new(MetadataSource::UserConfig)))
    })
    .or_else(|| live.and_then(|field| Some((field.value?, field.provenance.clone()))))
    .or_else(|| {
        overridden(
            MetadataOverrideMode::Fallback,
            MetadataSource::UserVerifiedFallback,
        )
    })
    .or_else(|| cataloged.zip(catalog_model.map(catalog_provenance)))
}

/// Returns whether both prices are known. Some providers report a negative price for
/// one that varies.
fn are_prices(input: Option<f64>, output: Option<f64>) -> bool {
    [input, output]
        .iter()
        .all(|price| price.is_some_and(|price| price.is_finite() && price >= 0.0))
}

const fn sanitized_cost(cost: f64) -> f64 {
    if cost < 0.0 { 0.0 } else { cost }
}

fn resolve_capabilities(
    model: &brouter_config_models::ModelConfig,
    live_model: Option<&CatalogModel>,
    catalog_model: Option<&brouter_catalog_models::CatalogModelMetadata>,
    override_config: Option<&brouter_config_models::ModelMetadataOverridesConfig>,
    override_mode: MetadataOverrideMode,
) -> (Vec<ModelCapability>, MetadataProvenance) {
    if override_mode == MetadataOverrideMode::Force
        && let Some(overrides) = override_config
        && !overrides.capabilities.is_empty()
    {
        return (
            parse_capabilities(&overrides.capabilities),
            override_provenance(override_config, MetadataSource::UserForcedOverride),
        );
    }
    // Providers report few capabilities or none, so what the user knows counts more.
    let configured = parse_capabilities(&model.capabilities);
    if !configured.is_empty() {
        return (
            configured,
            MetadataProvenance::new(MetadataSource::UserConfig),
        );
    }
    if let Some(field) = live_model.map(|model| &model.fields.capabilities)
        && let Some(value) = field.value.clone()
        && !value.is_empty()
    {
        return (value, field.provenance.clone());
    }
    if override_mode == MetadataOverrideMode::Fallback
        && let Some(overrides) = override_config
        && !overrides.capabilities.is_empty()
    {
        return (
            parse_capabilities(&overrides.capabilities),
            override_provenance(override_config, MetadataSource::UserVerifiedFallback),
        );
    }
    if let Some(catalog_model) = catalog_model
        && !catalog_model.capabilities.is_empty()
    {
        return (
            parse_capabilities(&catalog_model.capabilities),
            catalog_provenance(catalog_model),
        );
    }
    (Vec::new(), MetadataProvenance::new(MetadataSource::Unknown))
}

fn resolve_max_output_tokens(
    live_model: Option<&CatalogModel>,
    catalog_model: Option<&brouter_catalog_models::CatalogModelMetadata>,
    override_config: Option<&brouter_config_models::ModelMetadataOverridesConfig>,
    override_mode: MetadataOverrideMode,
) -> (Option<u32>, MetadataProvenance) {
    if override_mode == MetadataOverrideMode::Force
        && let Some(value) = override_config.and_then(|overrides| overrides.max_output_tokens)
    {
        return (
            Some(value),
            override_provenance(override_config, MetadataSource::UserForcedOverride),
        );
    }
    if let Some(field) = live_model.map(|model| &model.fields.max_output_tokens)
        && let Some(value) = field.value
    {
        return (Some(value), field.provenance.clone());
    }
    if override_mode == MetadataOverrideMode::Fallback
        && let Some(value) = override_config.and_then(|overrides| overrides.max_output_tokens)
    {
        return (
            Some(value),
            override_provenance(override_config, MetadataSource::UserVerifiedFallback),
        );
    }
    if let Some(catalog_model) = catalog_model
        && let Some(value) = catalog_model.max_output_tokens
    {
        return (Some(value), catalog_provenance(catalog_model));
    }
    (None, MetadataProvenance::new(MetadataSource::Unknown))
}

fn discovered_model_id(provider: &ProviderId, upstream_model: &str) -> String {
    format!("{provider}/{upstream_model}")
}

fn discovered_quality(capabilities: &[ModelCapability], upstream_model: &str) -> u8 {
    let lower_model = upstream_model.to_lowercase();
    if ["opus", "fable", "gpt-4.1", "gpt-5", "gpt-6"]
        .iter()
        .any(|family| lower_model.contains(family))
    {
        92
    } else if capabilities.contains(&ModelCapability::Reasoning)
        || lower_model.contains("sonnet")
        || lower_model.contains("reason")
    {
        88
    } else if capabilities.contains(&ModelCapability::Code) || lower_model.contains("coder") {
        78
    } else {
        70
    }
}

fn discovered_attributes(
    _config: &BrouterConfig,
    snapshot: &IntrospectionSnapshot,
    catalog_model: &CatalogModel,
) -> std::collections::BTreeMap<String, String> {
    let mut attributes = std::collections::BTreeMap::new();
    attributes.insert("discovered".to_string(), "true".to_string());
    let is_free = |price: &MetadataField<f64>| price.value == Some(0.0);
    if is_free(&catalog_model.fields.input_cost_per_million)
        && is_free(&catalog_model.fields.output_cost_per_million)
    {
        attributes.insert("billing_class".to_string(), "free".to_string());
    }
    if snapshot.provider.as_str() == "ollama" {
        attributes.insert("location".to_string(), "local".to_string());
    }
    attributes
}

fn live_catalog_model<'a>(
    snapshots: &'a [IntrospectionSnapshot],
    provider_id: &str,
    upstream_model: &str,
) -> Option<&'a CatalogModel> {
    snapshots
        .iter()
        .find(|snapshot| snapshot.provider.as_str() == provider_id)
        .and_then(|snapshot| snapshot.catalog.as_ref())
        .and_then(|catalog| catalog.models.get(upstream_model))
}

fn parse_capabilities(capabilities: &[String]) -> Vec<ModelCapability> {
    capabilities
        .iter()
        .filter_map(|capability| capability.parse().ok())
        .collect()
}

fn override_provenance(
    override_config: Option<&brouter_config_models::ModelMetadataOverridesConfig>,
    source: MetadataSource,
) -> MetadataProvenance {
    let mut provenance = MetadataProvenance::new(source);
    if let Some(overrides) = override_config {
        provenance.reason.clone_from(&overrides.reason);
        provenance.source_url.clone_from(&overrides.source_url);
        provenance.verified_at_ms = overrides.verified_at_ms;
    }
    provenance
}

fn catalog_provenance(
    catalog_model: &brouter_catalog_models::CatalogModelMetadata,
) -> MetadataProvenance {
    MetadataProvenance {
        source: MetadataSource::BrouterFallbackCatalog,
        source_label: Some(catalog_model.source_label.clone()),
        source_url: catalog_model.source_url.clone(),
        reason: None,
        verified_at_ms: catalog_model.verified_at_ms,
    }
}

fn provider_family(
    provider_id: &str,
    provider_kind: ProviderKind,
    base_url: Option<&str>,
) -> String {
    match provider_kind {
        ProviderKind::Anthropic => "anthropic".to_string(),
        ProviderKind::OpenaiCodex => "openai".to_string(),
        ProviderKind::OpenAiCompatible
            if base_url.is_some_and(|url| url.contains("openai.com")) =>
        {
            "openai".to_string()
        }
        ProviderKind::OpenAiCompatible => provider_id.to_string(),
    }
}

fn inferred_quality(capabilities: &[String]) -> u8 {
    if capabilities
        .iter()
        .any(|capability| capability == "reasoning")
    {
        90
    } else if capabilities.iter().any(|capability| capability == "code") {
        75
    } else {
        60
    }
}

#[cfg(test)]
mod tests {
    use brouter_config_models::{ModelConfig, ProviderConfig, ProviderKind};

    use super::*;

    #[test]
    fn validates_known_provider() {
        let mut config = BrouterConfig::default();
        config.providers.insert(
            "local".to_string(),
            ProviderConfig {
                kind: Some(ProviderKind::OpenAiCompatible),
                preset: None,
                base_url: Some("http://localhost:11434/v1".to_string()),
                wire_api: None,
                api_key_env: None,
                timeout_ms: None,
                max_estimated_cost: None,
                auth_backend: None,
                auth_profile: None,
                auth_vault_path: None,
                introspection: brouter_config_models::ProviderIntrospectionConfig::default(),
                resource_pools: Vec::new(),
                controls: brouter_config_models::ProviderControlsConfig::default(),
                virtual_variants: brouter_config_models::VirtualVariantsConfig::default(),
                attribute_mappings: std::collections::BTreeMap::new(),
                omit_request_fields: Vec::new(),
            },
        );
        config.models.insert(
            "fast".to_string(),
            ModelConfig {
                provider: "local".to_string(),
                model: "llama".to_string(),
                context_window: Some(8_192),
                input_cost_per_million: None,
                output_cost_per_million: None,
                quality: None,
                capabilities: vec!["chat".to_string()],
                attributes: std::collections::BTreeMap::new(),
                display_badges: Vec::new(),
                max_estimated_cost: None,
                metadata_overrides: None,
            },
        );

        validate_config(&config).expect("config should be valid");
    }

    #[test]
    fn virtual_variants_expand_provider_controls() {
        let mut config = BrouterConfig::default();
        config.providers.insert(
            "codex".to_string(),
            ProviderConfig {
                kind: Some(ProviderKind::OpenaiCodex),
                preset: None,
                base_url: None,
                wire_api: None,
                api_key_env: None,
                timeout_ms: None,
                max_estimated_cost: None,
                auth_backend: None,
                auth_profile: None,
                auth_vault_path: None,
                introspection: brouter_config_models::ProviderIntrospectionConfig::default(),
                resource_pools: Vec::new(),
                controls: brouter_config_models::ProviderControlsConfig {
                    virtual_variants: brouter_config_models::VirtualVariantsConfig {
                        service_tiers: vec!["priority".to_string()],
                        reasoning_efforts: vec!["high".to_string()],
                    },
                    ..brouter_config_models::ProviderControlsConfig::default()
                },
                virtual_variants: brouter_config_models::VirtualVariantsConfig::default(),
                attribute_mappings: std::collections::BTreeMap::new(),
                omit_request_fields: Vec::new(),
            },
        );
        config.models.insert(
            "strong".to_string(),
            ModelConfig {
                provider: "codex".to_string(),
                model: "gpt-5.5".to_string(),
                context_window: Some(1_000_000),
                input_cost_per_million: None,
                output_cost_per_million: None,
                quality: Some(98),
                capabilities: vec!["chat".to_string(), "reasoning".to_string()],
                attributes: std::collections::BTreeMap::new(),
                display_badges: Vec::new(),
                max_estimated_cost: None,
                metadata_overrides: None,
            },
        );

        let models = routeable_models(&config);
        let variant = models
            .iter()
            .find(|model| {
                model.id.as_str() == "strong__service_tier_priority__reasoning_effort_high"
            })
            .expect("virtual variant should be generated");

        assert_eq!(variant.upstream_model, "gpt-5.5");
        assert_eq!(
            variant.attributes.get("latency_class").map(String::as_str),
            Some("priority")
        );
        assert_eq!(
            variant
                .attributes
                .get("reasoning_effort")
                .map(String::as_str),
            Some("high")
        );
    }

    #[test]
    fn fallback_catalog_fills_missing_model_metadata() {
        let mut config = BrouterConfig::default();
        config.providers.insert(
            "openai".to_string(),
            ProviderConfig {
                kind: Some(ProviderKind::OpenAiCompatible),
                preset: None,
                base_url: Some("https://api.openai.com/v1".to_string()),
                wire_api: None,
                api_key_env: None,
                timeout_ms: None,
                max_estimated_cost: None,
                auth_backend: None,
                auth_profile: None,
                auth_vault_path: None,
                introspection: brouter_config_models::ProviderIntrospectionConfig::default(),
                resource_pools: Vec::new(),
                controls: brouter_config_models::ProviderControlsConfig::default(),
                virtual_variants: brouter_config_models::VirtualVariantsConfig::default(),
                attribute_mappings: std::collections::BTreeMap::new(),
                omit_request_fields: Vec::new(),
            },
        );
        config.models.insert(
            "strong".to_string(),
            ModelConfig {
                provider: "openai".to_string(),
                model: "gpt-6-luna".to_string(),
                context_window: None,
                input_cost_per_million: None,
                output_cost_per_million: None,
                quality: None,
                capabilities: Vec::new(),
                attributes: std::collections::BTreeMap::new(),
                display_badges: Vec::new(),
                max_estimated_cost: None,
                metadata_overrides: None,
            },
        );

        let models = routeable_models(&config);

        assert_eq!(models[0].context_window, 1_050_000);
        assert_eq!(
            models[0].metadata.context_window.source,
            MetadataSource::BrouterFallbackCatalog
        );
        assert!(models[0].has_capability(ModelCapability::Tools));
        assert!(models[0].has_capability(ModelCapability::Reasoning));
    }

    #[test]
    fn forced_metadata_override_wins_over_fallback_catalog() {
        let mut config = BrouterConfig::default();
        config.providers.insert(
            "openai".to_string(),
            ProviderConfig {
                kind: Some(ProviderKind::OpenAiCompatible),
                preset: None,
                base_url: Some("https://api.openai.com/v1".to_string()),
                wire_api: None,
                api_key_env: None,
                timeout_ms: None,
                max_estimated_cost: None,
                auth_backend: None,
                auth_profile: None,
                auth_vault_path: None,
                introspection: brouter_config_models::ProviderIntrospectionConfig::default(),
                resource_pools: Vec::new(),
                controls: brouter_config_models::ProviderControlsConfig::default(),
                virtual_variants: brouter_config_models::VirtualVariantsConfig::default(),
                attribute_mappings: std::collections::BTreeMap::new(),
                omit_request_fields: Vec::new(),
            },
        );
        config.models.insert(
            "strong".to_string(),
            ModelConfig {
                provider: "openai".to_string(),
                model: "gpt-6-luna".to_string(),
                context_window: None,
                input_cost_per_million: None,
                output_cost_per_million: None,
                quality: None,
                capabilities: Vec::new(),
                attributes: std::collections::BTreeMap::new(),
                display_badges: Vec::new(),
                max_estimated_cost: None,
                metadata_overrides: Some(brouter_config_models::ModelMetadataOverridesConfig {
                    mode: "force".to_string(),
                    reason: Some("manual test override".to_string()),
                    source_url: None,
                    verified_at_ms: None,
                    context_window: Some(42_000),
                    max_output_tokens: None,
                    input_cost_per_million: None,
                    output_cost_per_million: None,
                    capabilities: Vec::new(),
                }),
            },
        );

        let models = routeable_models(&config);

        assert_eq!(models[0].context_window, 42_000);
        assert_eq!(
            models[0].metadata.context_window.source,
            MetadataSource::UserForcedOverride
        );
    }

    fn parsed(toml: &str) -> BrouterConfig {
        let mut config = toml::from_str(toml).expect("test config should parse");
        apply_default_config(&mut config);
        config
    }

    #[test]
    fn explicit_false_is_kept() {
        let config = parsed(
            r#"
            [router.metadata]
            refresh_on_startup = false
            [providers.openai.introspection]
            enabled = false
            [providers.openrouter.introspection]
            account = false
            catalog = false
            [providers.codex]
            kind = "openai-codex"
            introspection = { enabled = false, limits = false }
            "#,
        );

        assert!(!config.router.metadata.refresh_on_startup);
        assert!(!config.providers["openai"].introspection.is_enabled());
        assert!(!config.providers["codex"].introspection.is_enabled());
        assert!(!config.providers["codex"].introspection.wants_limits());
        let openrouter = &config.providers["openrouter"].introspection;
        assert!(openrouter.is_enabled());
        assert!(!openrouter.wants_account() && !openrouter.wants_catalog());
    }

    #[test]
    fn unset_introspection_is_enabled_by_presets() {
        let config = parsed("[providers.openrouter]\n[providers.openai]");

        let openrouter = &config.providers["openrouter"].introspection;
        assert!(openrouter.is_enabled() && openrouter.wants_account());
        let openai = &config.providers["openai"].introspection;
        assert!(openai.is_enabled() && openai.wants_catalog() && !openai.wants_account());
    }

    #[test]
    fn a_provider_id_does_not_change_an_explicit_kind() {
        let config = parsed("[providers.openai]\nkind = \"openai-codex\"");

        assert_eq!(config.providers["openai"].kind(), ProviderKind::OpenaiCodex);
        assert_eq!(config.providers["openai"].base_url, None);

        let config = parsed(
            r#"
            [providers.anthropic]
            kind = "open-ai-compatible"
            [providers.ollama]
            [providers.named]
            preset = "openrouter"
            kind = "anthropic"
            [providers.codex]
            preset = "openai"
            kind = "openai-codex"
            [providers.plain]
            preset = "anthropic"
            "#,
        );
        let provider = |id: &str| {
            let provider = &config.providers[id];
            (provider.kind(), provider.base_url.as_deref())
        };
        assert_eq!(
            provider("anthropic"),
            (ProviderKind::OpenAiCompatible, None)
        );
        assert!(provider("ollama").1.is_some());
        assert_eq!(
            provider("named"),
            (
                ProviderKind::Anthropic,
                Some("https://openrouter.ai/api/v1")
            )
        );
        assert_eq!(provider("codex"), (ProviderKind::OpenaiCodex, None));
        assert_eq!(
            provider("plain"),
            (
                ProviderKind::Anthropic,
                Some("https://api.anthropic.com/v1")
            )
        );
    }

    #[test]
    fn rules_that_keep_words_local_check_the_whole_conversation_by_default() {
        for (settings, expected) in [
            ("objective = \"local_only\"", true),
            ("objective = \"local_only\"\nintent = \"planning\"", true),
            ("require_capabilities = [\"local\"]", true),
            ("prefer_capabilities = [\"local\"]", false),
            (
                "prefer_capabilities = [\"local\"]\nwhole_conversation = true",
                true,
            ),
            (
                "objective = \"local_only\"\nwhole_conversation = false",
                false,
            ),
            ("objective = \"cheapest\"", false),
            ("prefer_capabilities = [\"reasoning\"]", false),
            ("objective = \"strongest\"\nwhole_conversation = true", true),
        ] {
            let config = parsed(&format!(
                "[[router.rules]]\nname = \"r\"\nwhen_contains = [\"x\"]\n{settings}"
            ));
            let rules = routing_rules(&config);
            assert_eq!(rules[0].whole_conversation, expected, "{settings}");
        }
        for condition in ["", "intent = \"planning\""] {
            let config = parsed(&format!(
                "[[router.rules]]\nname = \"r\"\nobjective = \"local_only\"\n{condition}"
            ));
            let rules = routing_rules(&config);
            assert!(!rules[0].whole_conversation, "{condition}");
        }
    }

    #[test]
    fn ollama_host_becomes_a_url() {
        for (host, url) in [
            (None, "http://localhost:11434/v1"),
            (Some(""), "http://localhost:11434/v1"),
            (Some("127.0.0.1:11434"), "http://127.0.0.1:11434/v1"),
            (Some("box"), "http://box:11434/v1"),
            (Some(":8000"), "http://localhost:8000/v1"),
            (Some("0.0.0.0"), "http://127.0.0.1:11434/v1"),
            (Some("[::1]:8000"), "http://[::1]:8000/v1"),
            (Some("[::1]"), "http://[::1]:11434/v1"),
            (Some("::1"), "http://[::1]:11434/v1"),
            (Some("box:8000/ollama/"), "http://box:8000/ollama/v1"),
            (Some("https://box.example/"), "https://box.example/v1"),
        ] {
            assert_eq!(ollama_base_url(host), url, "{host:?}");
        }
    }

    /// A snapshot of the provider `box` that lists `listed` models with their prices.
    fn snapshot(listed: &[(&str, Option<f64>)]) -> IntrospectionSnapshot {
        let source = || MetadataProvenance::new(MetadataSource::ProviderApi);
        let mut catalog = brouter_introspection_models::ModelCatalogSnapshot::default();
        for (name, price) in listed {
            let mut model = CatalogModel {
                upstream_model: (*name).to_string(),
                ..CatalogModel::default()
            };
            model.fields.context_window = MetadataField::new(1_000, source());
            model.fields.capabilities = MetadataField::new(vec![ModelCapability::Chat], source());
            if let Some(price) = price {
                model.fields.input_cost_per_million = MetadataField::new(*price, source());
                model.fields.output_cost_per_million = MetadataField::new(*price, source());
            }
            catalog.models.insert((*name).to_string(), model);
        }
        IntrospectionSnapshot {
            provider: ProviderId::new("box"),
            fetched_at_ms: 0,
            source: brouter_introspection_models::SnapshotSource::provider_api("test"),
            catalog: Some(catalog),
            account: None,
            warnings: Vec::new(),
        }
    }

    #[test]
    #[allow(clippy::float_cmp)]
    fn configured_capabilities_and_prices_win_over_discovered_ones() {
        let config = parsed(
            r#"
            [providers.box]
            base_url = "http://localhost:1/v1"
            [models.set]
            provider = "box"
            model = "a"
            capabilities = ["embeddings", "code", "reasoning"]
            input_cost_per_million = 0.0
            output_cost_per_million = 0.0
            [models.unset]
            provider = "box"
            model = "b"
            [models.misspelt]
            provider = "box"
            model = "c"
            capabilities = ["visoin"]
            "#,
        );
        let snapshot = snapshot(&[("a", Some(5.0)), ("b", Some(5.0)), ("c", None)]);
        let models = routeable_models_with_introspection(&config, &[snapshot]);

        let set = model(&models, "set");
        assert_eq!(
            set.capabilities,
            [
                ModelCapability::Embeddings,
                ModelCapability::Code,
                ModelCapability::Reasoning
            ]
        );
        assert_eq!(set.metadata.capabilities.source, MetadataSource::UserConfig);
        assert_eq!(set.input_cost_per_million, 0.0);
        assert_eq!(set.output_cost_per_million, 0.0);
        assert!(set.metadata.has_known_price);
        assert_eq!(set.metadata.cost.source, MetadataSource::UserConfig);

        let unset = model(&models, "unset");
        assert_eq!(unset.capabilities, [ModelCapability::Chat]);
        assert_eq!(unset.input_cost_per_million, 5.0);
        let misspelt = model(&models, "misspelt");
        assert_eq!(misspelt.capabilities, [ModelCapability::Chat]);
        assert!(!misspelt.metadata.has_known_price);
    }

    #[test]
    fn only_a_known_price_of_zero_is_free() {
        let config = parsed("[providers.box]\nbase_url = \"http://localhost:1/v1\"");
        let snapshot = snapshot(&[("free", Some(0.0)), ("paid", Some(1.0)), ("unknown", None)]);
        let models = routeable_models_with_introspection(&config, &[snapshot]);
        let billing = |id| model(&models, id).attributes.get("billing_class");

        assert_eq!(billing("box/free").map(String::as_str), Some("free"));
        assert_eq!(billing("box/paid"), None);
        assert_eq!(billing("box/unknown"), None);
        assert!(!model(&models, "box/unknown").metadata.has_known_price);
    }

    #[test]
    fn excluded_candidates_are_recorded_unless_turned_off() {
        let is_included = |toml: &str| parsed(toml).telemetry.events.include_excluded_candidates;

        assert!(is_included(""));
        assert!(is_included("[telemetry.events]\ncandidate_limit = 3"));
        assert!(!is_included(
            "[telemetry.events]\ninclude_excluded_candidates = false"
        ));
    }

    #[test]
    fn the_toml_examples_of_the_docs_are_valid() {
        for (file, text) in [
            ("docs/config.md", include_str!("../../docs/config.md")),
            ("README.md", include_str!("../../README.md")),
        ] {
            let examples = text
                .split("```toml\n")
                .skip(1)
                .map(|rest| rest.split("```").next().unwrap_or_default())
                .collect::<Vec<_>>();
            assert!(!examples.is_empty(), "{file}");
            for example in examples {
                let mut config = toml::from_str::<BrouterConfig>(example)
                    .unwrap_or_else(|error| panic!("{file}: {error}\n{example}"));
                apply_default_config(&mut config);
                // An excerpt may use a provider that another one describes.
                for model in config.models.values() {
                    config
                        .providers
                        .entry(model.provider.clone())
                        .or_insert_with(|| toml::from_str("").expect("all settings are optional"));
                }
                validate_config(&config)
                    .unwrap_or_else(|error| panic!("{file}: {error}\n{example}"));
            }
        }
    }

    fn model<'a>(models: &'a [RouteableModel], id: &str) -> &'a RouteableModel {
        models
            .iter()
            .find(|model| model.id.as_str() == id)
            .expect("model should be routeable")
    }

    #[test]
    #[allow(clippy::float_cmp)]
    fn each_price_has_its_own_source() {
        let config = parsed(
            r#"
            [providers.box]
            base_url = "http://localhost:1/v1"
            [providers.openai]
            [models.output_only]
            provider = "box"
            model = "a"
            output_cost_per_million = 3.0
            [models.free]
            provider = "openai"
            model = "gpt-6-luna"
            input_cost_per_million = 0.0
            [models.forced]
            provider = "box"
            model = "b"
            input_cost_per_million = 1.0
            output_cost_per_million = 2.0
            metadata_overrides = { mode = "force", output_cost_per_million = 9.0 }
            "#,
        );
        let models = routeable_models(&config);
        let prices = |id| {
            let model = model(&models, id);
            (model.input_cost_per_million, model.output_cost_per_million)
        };

        assert_eq!(prices("output_only"), (0.0, 3.0));
        assert_eq!(
            model(&models, "output_only").metadata.cost.source,
            MetadataSource::UserConfig
        );
        assert_eq!(prices("forced"), (1.0, 9.0));
        let (input, output) = prices("free");
        assert_eq!(input, 0.0);
        assert!(output > 0.0, "the catalog knows the output price");
    }

    #[test]
    fn the_lowest_budget_applies_to_aliases_and_variants_too() {
        let config = parsed(
            r#"
            [router]
            max_estimated_cost = 5.0
            [router.aliases]
            nick = "cheap"
            [providers.box]
            base_url = "http://localhost:1/v1"
            max_estimated_cost = 3.0
            [providers.box.controls.virtual_variants]
            reasoning_efforts = ["low"]
            [models.cheap]
            provider = "box"
            model = "a"
            max_estimated_cost = 1.0
            [models.other]
            provider = "box"
            model = "b"
            [models.elsewhere]
            provider = "free"
            model = "c"
            [providers.free]
            base_url = "http://localhost:2/v1"
            "#,
        );
        let models = routeable_models(&config);
        let budget = |id| model(&models, id).max_estimated_cost;

        for id in ["cheap", "nick", "nick__reasoning_effort_low"] {
            assert_eq!(budget(id), Some(1.0), "{id}");
        }
        assert_eq!(budget("other"), Some(3.0));
        assert_eq!(budget("elsewhere"), Some(5.0));
    }

    #[test]
    fn unknown_names_never_widen_what_a_selector_or_rule_matches() {
        let config = parsed(
            r#"
            [providers.box]
            base_url = "http://localhost:1/v1"
            [models.a]
            provider = "box"
            model = "a"
            capabilities = ["chat"]
            [[router.profiles.p.deny]]
            capabilities = ["visoin"]
            [[router.rules]]
            name = "typo"
            intent = "codeing"
            [router.llm_judge]
            model = "a"
            shortlist = { deny = [{ capabilities = ["visoin"] }] }
            "#,
        );
        let deny = &routing_profiles(&config)["p"].deny[0].selector;
        let judge = llm_judge_config(&config).expect("judge is configured");

        assert_eq!(deny.unknown_capabilities, ["visoin"]);
        assert_eq!(judge.shortlist.deny[0].unknown_capabilities, ["visoin"]);
        assert_eq!(routing_rules(&config), Vec::new());
    }

    #[test]
    #[allow(clippy::float_cmp)]
    fn a_judge_works_with_its_defaults() {
        let config = parsed(
            r#"
            [providers.box]
            base_url = "http://localhost:1/v1"
            [router]
            default_judge = true
            [models.a]
            provider = "box"
            model = "a"
            capabilities = ["chat"]
            [models.b]
            provider = "box"
            model = "b"
            input_cost_per_million = 1.0
            output_cost_per_million = 1.0
            capabilities = ["chat"]
            "#,
        );
        let mut explicit = config.clone();
        explicit.router.llm_judge =
            Some(toml::from_str("model = \"a\"").expect("a model is enough"));
        let models = routeable_models(&config);

        for config in [&config, &explicit] {
            let judge = llm_judge_config_or_default(config, &models).expect("there is a judge");
            assert_eq!(judge.trigger.score_gap_threshold, 5.0);
            assert!(judge.trigger.rule_triggered && judge.output.structured);
            assert_eq!(judge.output.max_tokens, 4096);
            assert_eq!(judge.shortlist.size, 5);
            assert_eq!(judge.max_estimated_cost, None);
        }
    }

    #[test]
    fn a_configured_judge_is_given_more_time_than_a_picked_one() {
        let timeouts = |settings: &str| {
            let config = parsed(&format!(
                r#"
                [providers.box]
                base_url = "http://localhost:1/v1"
                [models.a]
                provider = "box"
                model = "a"
                input_cost_per_million = 0.0
                output_cost_per_million = 0.0
                capabilities = ["chat"]
                [models.b]
                provider = "box"
                model = "b"
                capabilities = ["chat"]
                [router]
                {settings}
                "#
            ));
            let judge = llm_judge_config_or_default(&config, &routeable_models(&config))
                .expect("there is a judge");
            (
                judge.timeout.as_millis(),
                judge.fallback_timeout.as_millis(),
            )
        };

        assert_eq!(timeouts("default_judge = true"), (10_000, 10_000));
        for (settings, expected) in [
            ("", (120_000, 10_000)),
            ("timeout_ms = 300000", (300_000, 10_000)),
            ("timeout_ms = 2000", (2_000, 2_000)),
        ] {
            let settings = format!("[router.llm_judge]\nmodel = \"a\"\n{settings}");
            assert_eq!(timeouts(&settings), expected, "{settings}");
        }
    }

    #[test]
    fn the_default_judge_is_opt_in_and_has_a_known_price() {
        let judge = |settings: &str, price: &str| {
            let config = parsed(&format!(
                r#"
                [router]
                {settings}
                [models.priced]
                provider = "box"
                model = "priced-1"
                input_cost_per_million = 3.0
                output_cost_per_million = 3.0
                capabilities = ["chat"]
                [models.other]
                provider = "box"
                model = "other-1"
                {price}
                capabilities = ["chat"]
                "#
            ));
            llm_judge_config_or_default(&config, &routeable_models(&config))
                .map(|judge| judge.model.to_string())
        };
        let on = "default_judge = true";
        let free = "input_cost_per_million = 0.0\noutput_cost_per_million = 0.0";

        assert_eq!(judge("", free), None);
        assert_eq!(judge(on, free).as_deref(), Some("other"));
        for price in [
            "",
            "input_cost_per_million = 0.0",
            "output_cost_per_million = 0.0",
            "input_cost_per_million = -1.0\noutput_cost_per_million = -1.0",
        ] {
            assert_eq!(judge(on, price).as_deref(), Some("priced"), "{price}");
        }
    }

    #[test]
    fn the_example_config_is_valid() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../brouter.example.toml");
        let config = load_config(&path).expect("the example should load");
        let warnings = validate_config_warnings(&config)
            .into_iter()
            .filter(|warning| !warning.setting.ends_with("api_key_env"))
            .collect::<Vec<_>>();

        assert_eq!(warnings, Vec::new());
    }

    #[test]
    fn telemetry_path_is_expanded() {
        let config = parsed("[telemetry]\ndatabase_path = \"~/logs/b.db\"");
        let path = telemetry_database_path(&config).expect("telemetry has a database");

        assert!(path.ends_with("logs/b.db"));
        assert!(!path.starts_with("~"));
        let disabled = parsed("[telemetry]\ndisabled = true\ndatabase_path = \"b.db\"");
        assert_eq!(telemetry_database_path(&disabled), None);
    }
}

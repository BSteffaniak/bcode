#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Configuration loading for Bcode.

use bcode_plugin_models::PluginSelection;
use bcode_plugin_sdk::path::display_from_current_dir;
use bcode_skill_models::SkillId;
pub use hyperchad_docs_config::{ConfigDocSchema, FieldDoc, NestedFieldDoc};
use hyperchad_docs_config_derive::{ConfigDoc, ConfigDocEnum};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::{env, fs};
use thiserror::Error;

pub use bcode_config_layers::{
    BCODE_CONFIG_ENV, BCODE_CONFIG_TOML_ENV, BCODE_MODEL_PROFILE_ENV, CompositionResolution,
    ConfigEnvironment, ConfigLoadOverrides, DEFAULT_CONFIG_FILE_NAME, ProcessConfigEnvironment,
    default_config_paths, default_config_paths_from, default_config_paths_from_with_environment,
    default_config_paths_with_environment, merge_config_values, model_profile_override_toml,
    user_state::SavedTuiAppearance,
};
pub mod shell_presentation;
pub use shell_presentation::{
    SHELL_OUTPUT_PRESENTATION_POLICY_VERSION, ShellOutputPresentationPolicy,
};
pub mod contexts;
pub mod edit;
/// Explicit execution defaults, independent of provider authentication configuration.
pub mod execution;
pub mod external_notices;
pub mod harness;
pub mod host_environment;
mod invocation_selection;
pub mod model_choices;
pub use execution::{ExecutionConfig, ExecutionPreference};
pub use harness::{
    DEFAULT_HARNESS_CONTEXT_MAX_CHARS, EffectiveHarnessContext, EffectiveHarnessToolExposure,
    HarnessConfig, HarnessContextConfig, HarnessContextMode, HarnessContextOverride,
    HarnessContextSections, HarnessToolExposureOverride, HarnessToolsConfig,
    ManagedToolExposureMode,
};
pub mod bypass_confirmation;
pub mod judgement;
pub mod milestones;
pub mod notifications;
pub mod page;
pub mod permissions;
/// Verified declarative configuration restart recovery.
pub mod recovery;
pub mod shared_pools;
pub use milestones::MilestonesConfig;
pub use notifications::NotificationsConfig;
pub use page::PageConfig;
pub use permissions::PermissionsConfig;
pub mod preferences;
pub mod startup;
pub use judgement::{JudgementConfig, JudgementMode};

/// Environment variable selecting the active auth profile for this client.
pub const BCODE_AUTH_PROFILE_ENV: &str = "BCODE_AUTH_PROFILE";

/// Owned config environment useful for deterministic callers and tests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigEnvironmentSnapshot {
    vars: BTreeMap<String, OsString>,
    current_dir: PathBuf,
}

impl ConfigEnvironmentSnapshot {
    /// Create a snapshot from explicit variables and current directory.
    #[must_use]
    pub const fn new(vars: BTreeMap<String, OsString>, current_dir: PathBuf) -> Self {
        Self { vars, current_dir }
    }

    /// Create a snapshot of the current process environment.
    #[must_use]
    pub fn from_process() -> Self {
        Self {
            vars: env::vars_os()
                .map(|(name, value)| (name.to_string_lossy().into_owned(), value))
                .collect(),
            current_dir: env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
        }
    }

    /// Create an isolated snapshot rooted at `root`.
    ///
    /// Its inline configuration sets `tools.shell.env.mode` to `inherit`.
    #[must_use]
    pub fn isolated(root: impl Into<PathBuf>) -> Self {
        let root = root.into();
        let config_home = root.join("config");
        let state_home = root.join("state");
        let mut vars = BTreeMap::new();
        vars.insert("HOME".to_string(), root.join("home").into_os_string());
        vars.insert("XDG_CONFIG_HOME".to_string(), config_home.into_os_string());
        vars.insert("XDG_STATE_HOME".to_string(), state_home.into_os_string());
        vars.insert(
            BCODE_CONFIG_TOML_ENV.to_string(),
            "[tools.shell.env]\nmode = \"inherit\"\n".into(),
        );
        Self {
            vars,
            current_dir: root,
        }
    }

    /// Set or replace an environment variable in this snapshot.
    pub fn set_var(&mut self, name: impl Into<String>, value: impl Into<OsString>) {
        self.vars.insert(name.into(), value.into());
    }

    /// Remove an environment variable from this snapshot.
    pub fn remove_var(&mut self, name: &str) {
        self.vars.remove(name);
    }

    /// Set the current directory used by default config discovery.
    pub fn set_current_dir(&mut self, current_dir: impl Into<PathBuf>) {
        self.current_dir = current_dir.into();
    }
}

impl ConfigEnvironment for ConfigEnvironmentSnapshot {
    fn var(&self, name: &str) -> Option<String> {
        self.vars
            .get(name)
            .and_then(|value| value.clone().into_string().ok())
    }

    fn var_os(&self, name: &str) -> Option<OsString> {
        self.vars.get(name).cloned()
    }

    fn current_dir(&self) -> PathBuf {
        self.current_dir.clone()
    }
}

const DEFAULT_MODEL_PROVIDER_PLUGIN_ID: &str = "bcode.openai-compatible";
const DEFAULT_MODEL_PROVIDER_PLUGIN_IDS: &[&str] = &["bcode.openai-compatible", "bcode.bedrock"];

struct ProviderEnvironmentSpec {
    plugin_id: &'static str,
    aliases: &'static [&'static str],
    signal_env_vars: &'static [&'static str],
    model_env_vars: &'static [&'static str],
    config_auth_is_configured: fn(&BcodeConfig) -> bool,
}

const PROVIDER_ENVIRONMENT_SPECS: &[ProviderEnvironmentSpec] = &[
    ProviderEnvironmentSpec {
        plugin_id: "bcode.bedrock",
        aliases: &["bedrock", "aws-bedrock", "aws_bedrock", "bcode.bedrock"],
        signal_env_vars: &[
            "AWS_BEARER_TOKEN_BEDROCK",
            "BCODE_BEDROCK_MODEL",
            "BCODE_BEDROCK_MODELS",
            "BCODE_BEDROCK_REGION",
            "BCODE_BEDROCK_AWS_PROFILE",
            "BCODE_BEDROCK_ENDPOINT_URL",
            "BEDROCK_MODEL",
            "BEDROCK_MODELS",
            "BEDROCK_ENDPOINT_URL",
        ],
        model_env_vars: &["BCODE_BEDROCK_MODEL", "BEDROCK_MODEL"],
        config_auth_is_configured: no_config_auth_signal,
    },
    ProviderEnvironmentSpec {
        plugin_id: "bcode.openai-compatible",
        aliases: &[
            "openai",
            "openai-compatible",
            "openai_compatible",
            "xai",
            "grok",
            "bcode.openai-compatible",
        ],
        signal_env_vars: &[
            "BCODE_XAI_API_KEY",
            "XAI_API_KEY",
            "BCODE_XAI_MODEL",
            "XAI_MODEL",
            "BCODE_XAI_MODELS",
            "XAI_MODELS",
            "BCODE_XAI_BASE_URL",
            "XAI_BASE_URL",
            "BCODE_OPENAI_API_KEY",
            "OPENAI_API_KEY",
            "BCODE_OPENAI_MODEL",
            "OPENAI_MODEL",
            "BCODE_OPENAI_MODELS",
            "OPENAI_MODELS",
            "BCODE_OPENAI_BASE_URL",
            "OPENAI_BASE_URL",
            "BCODE_OPENAI_CODEX_ACCESS_TOKEN",
            "BCODE_OPENAI_CODEX_REFRESH_TOKEN",
            "BCODE_OPENAI_CODEX_ID_TOKEN",
        ],
        model_env_vars: &[
            "BCODE_XAI_MODEL",
            "XAI_MODEL",
            "BCODE_OPENAI_MODEL",
            "OPENAI_MODEL",
        ],
        config_auth_is_configured: openai_config_auth_is_configured,
    },
];

/// Top-level Bcode configuration.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BcodeConfig {
    /// Request-local provenance: a remembered startup choice supplied the fallback.
    /// Clones retain this marker; serialization and effective-config transport omit it.
    #[serde(skip)]
    pub startup_selection_applied: bool,
    /// Request-local policy outcome. Never accepted from declarative or wire input.
    #[serde(skip)]
    pub startup_source: preferences::StartupSource,
    /// Exact local source for change detection; never transported or deserialized.
    #[serde(skip)]
    pub startup_snapshot: Option<Box<startup::StartupSelection>>,
    /// Stable identity of the resolved context, retained across client/server transport.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_context: Option<String>,
    /// Declarative context definitions and explicit selection.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub contexts: Option<Box<contexts::ContextConfig>>,
    #[serde(default, skip_serializing)]
    pub composition: CompositionConfig,
    #[serde(default)]
    pub plugins: PluginConfig,
    /// Global and per-feature optional judgement policy.
    #[serde(default)]
    pub judgement: JudgementConfig,
    /// Explicit paid session milestone generation policy.
    #[serde(default)]
    pub milestones: MilestonesConfig,
    #[serde(default)]
    pub model: ModelConfig,
    /// Explicit execution override; absent selection preserves ordinary provider defaults.
    #[serde(default)]
    pub execution: ExecutionConfig,
    /// Managed execution harness configuration (including bridged tool exposure).
    #[serde(default)]
    pub harness: HarnessConfig,
    /// Per-agent permission and tool configuration.
    ///
    /// Keys are agent IDs (for example `build`, `plan`). When a key is absent,
    /// the built-in defaults from `bcode_agent_policy::default_config` apply.
    #[serde(default)]
    pub agent: BTreeMap<String, bcode_agent_policy_models::AgentConfig>,
    /// Stepping sessions into and out of permission bypass at runtime.
    #[serde(default)]
    pub permissions: PermissionsConfig,
    #[serde(default)]
    pub auth: AuthConfig,
    /// First-run setup and automatic credential discovery preferences.
    #[serde(default)]
    pub onboarding: OnboardingConfig,
    #[serde(default)]
    pub observability: ObservabilityConfig,
    #[serde(default)]
    pub metrics: MetricsConfig,
    #[serde(default)]
    pub skills: SkillsConfig,
    #[serde(default)]
    pub invariants: InvariantsConfig,
    #[serde(default)]
    pub config_recovery: ConfigRecoveryConfig,
    #[serde(default)]
    pub system_prompt: SystemPromptConfig,
    /// Model-scoped prompt and tool-description profile configuration.
    #[serde(default)]
    pub prompt_profile: PromptProfileConfig,
    /// Renderer-neutral presentation configuration.
    #[serde(default)]
    pub presentation: PresentationConfig,
    #[serde(default)]
    pub tui: TuiConfig,
    /// Agent-authored HTML pages.
    #[serde(default)]
    pub page: PageConfig,
    /// How pending permissions, questions and workflow gates are announced.
    #[serde(default)]
    pub notifications: NotificationsConfig,
    #[serde(default)]
    pub session_import: SessionImportConfig,
    #[serde(default)]
    pub session_search: SessionSearchConfig,
    /// Lossless storage tiering policy for daemon-owned background maintenance.
    #[serde(default)]
    pub session_storage: SessionStorageConfig,
    /// Durable state location selection.
    #[serde(default)]
    pub state: StateConfig,
    #[serde(default)]
    pub client: ClientConfig,
    #[serde(default)]
    pub daemon: DaemonConfig,
    #[serde(default)]
    pub worktree: WorktreeConfig,
    #[serde(default)]
    pub tools: ToolsConfig,
    #[serde(default = "empty_toml_table")]
    pub web_search: toml::Value,
}

impl Default for BcodeConfig {
    fn default() -> Self {
        Self {
            startup_selection_applied: false,
            startup_source: preferences::StartupSource::Unset,
            startup_snapshot: None,
            active_context: None,
            contexts: None,
            composition: CompositionConfig::default(),
            plugins: PluginConfig::default(),
            page: PageConfig::default(),
            notifications: NotificationsConfig::default(),
            model: ModelConfig::default(),
            execution: ExecutionConfig::default(),
            harness: HarnessConfig::default(),
            judgement: JudgementConfig::default(),
            milestones: MilestonesConfig::default(),
            agent: BTreeMap::new(),
            permissions: PermissionsConfig::default(),
            auth: AuthConfig::default(),
            onboarding: OnboardingConfig::default(),
            observability: ObservabilityConfig::default(),
            metrics: MetricsConfig::default(),
            skills: SkillsConfig::default(),
            invariants: InvariantsConfig::default(),
            config_recovery: ConfigRecoveryConfig::default(),
            system_prompt: SystemPromptConfig::default(),
            prompt_profile: PromptProfileConfig::default(),
            presentation: PresentationConfig::default(),
            tui: TuiConfig::default(),
            session_import: SessionImportConfig::default(),
            session_search: SessionSearchConfig::default(),
            session_storage: SessionStorageConfig::default(),
            state: StateConfig::default(),
            client: ClientConfig::default(),
            daemon: DaemonConfig::default(),
            worktree: WorktreeConfig::default(),
            tools: ToolsConfig::default(),
            web_search: empty_toml_table(),
        }
    }
}

impl ConfigDocSchema for BcodeConfig {
    fn section_name() -> &'static str {
        "bcode"
    }

    fn section_description() -> &'static str {
        "Top-level Bcode configuration."
    }

    fn field_docs() -> Vec<FieldDoc> {
        let [execution, harness] = execution_section_docs();
        let [agent, permissions] = permission_section_docs();
        let [tui, page] = presentation_section_docs();
        vec![
            schema_section_doc::<contexts::ContextConfig>(
                "contexts",
                "User-defined configuration contexts and selection.",
            ),
            schema_section_doc::<CompositionConfig>(
                "composition",
                "Config composition metadata and profile selection.",
            ),
            schema_section_doc::<PluginConfig>("plugins", "Bundled and external plugin selection."),
            schema_section_doc::<MilestonesConfig>(
                "milestones",
                "Explicit opt-in paid session milestone generation.",
            ),
            execution,
            harness,
            schema_section_doc::<ModelConfig>(
                "model",
                "Model provider, profile, alias, metadata, retry, and compaction settings.",
            ),
            agent,
            permissions,
            schema_section_doc::<AuthConfig>(
                "auth",
                "Provider authentication profiles, pools, and runtime subscription behavior.",
            ),
            schema_section_doc::<OnboardingConfig>(
                "onboarding",
                "First-run setup and automatic external credential discovery preferences.",
            ),
            schema_section_doc::<ObservabilityConfig>(
                "observability",
                "Logging, tracing, and telemetry controls.",
            ),
            schema_section_doc::<SkillsConfig>(
                "skills",
                "Skill discovery, activation, source, disabled-skill, and prompt catalog settings.",
            ),
            schema_section_doc::<InvariantsConfig>(
                "invariants",
                "Repository invariant guidance mode and selector settings.",
            ),
            schema_section_doc::<SystemPromptConfig>(
                "system_prompt",
                "System prompt mode and section controls.",
            ),
            schema_section_doc::<PromptProfileConfig>(
                "prompt_profile",
                "Model-scoped system prompt and tool-description profiles.",
            ),
            schema_section_doc::<PresentationConfig>(
                "presentation",
                "Renderer-neutral presentation behavior.",
            ),
            tui,
            page,
            schema_section_doc::<NotificationsConfig>(
                "notifications",
                "Status-line indicator, transcript notices and desktop notifications for pending \
                 permissions, questions and workflow gates.",
            ),
            schema_section_doc::<SessionImportConfig>(
                "session_import",
                "External session import plugin settings.",
            ),
            schema_section_doc::<SessionSearchConfig>(
                "session_search",
                "Global derived session-search enablement.",
            ),
            schema_section_doc::<SessionStorageConfig>(
                "session_storage",
                "Lossless storage tiering policy for daemon-owned background maintenance.",
            ),
            schema_section_doc::<StateConfig>(
                "state",
                "Durable state location roots, named profiles, and aggregated discovery selection.",
            ),
            schema_section_doc::<ClientConfig>("client", "Client connection and request settings."),
            schema_section_doc::<DaemonConfig>(
                "daemon",
                "Daemon lifecycle and connection settings.",
            ),
            schema_section_doc::<WorktreeConfig>(
                "worktree",
                "Worktree creation and naming defaults.",
            ),
            schema_section_doc::<ToolsConfig>(
                "tools",
                "Built-in tool behavior and environment controls.",
            ),
            section_doc(
                "web_search",
                "Provider-specific web search plugin configuration.",
                web_search_field_docs(),
            ),
        ]
    }

    fn default_values() -> BTreeMap<String, String> {
        BTreeMap::new()
    }
}

/// The top-level execution and managed-harness sections.
fn execution_section_docs() -> [FieldDoc; 2] {
    [
        schema_section_doc::<ExecutionConfig>(
            "execution",
            "Explicit model, route, and nonsecret account execution preference.",
        ),
        schema_section_doc::<HarnessConfig>(
            "harness",
            "Managed execution harness settings and bridged tool exposure.",
        ),
    ]
}

/// The top-level presentation sections: the terminal UI and agent-authored pages.
fn presentation_section_docs() -> [FieldDoc; 2] {
    [
        schema_section_doc::<TuiConfig>("tui", "Terminal UI behavior and appearance."),
        schema_section_doc::<PageConfig>(
            "page",
            "Agent-authored HTML pages: inline rendering, scripts, network, browser view.",
        ),
    ]
}

/// The top-level sections deciding tool permissions: per-agent policy and runtime bypass.
fn permission_section_docs() -> [FieldDoc; 2] {
    [
        dynamic_map_section_doc::<bcode_agent_policy_models::AgentConfig>(
            "agent",
            "Per-agent permission and tool policy configuration.",
            "<agent-id>",
        ),
        schema_section_doc::<PermissionsConfig>(
            "permissions",
            "Stepping sessions into and out of permission bypass at runtime.",
        ),
    ]
}

const fn section_doc(
    toml_key: &'static str,
    description: &'static str,
    fields: Vec<FieldDoc>,
) -> FieldDoc {
    section_doc_with_defaults(toml_key, description, fields, BTreeMap::new())
}

const fn section_doc_with_defaults(
    toml_key: &'static str,
    description: &'static str,
    fields: Vec<FieldDoc>,
    defaults: BTreeMap<String, String>,
) -> FieldDoc {
    FieldDoc {
        toml_key,
        type_display: "table",
        description,
        enum_values: None,
        nested: Some(NestedFieldDoc::Inline { fields, defaults }),
    }
}

fn schema_section_doc<T: ConfigDocSchema>(
    toml_key: &'static str,
    description: &'static str,
) -> FieldDoc {
    section_doc_with_defaults(toml_key, description, T::field_docs(), T::default_values())
}

fn dynamic_map_section_doc<T: ConfigDocSchema>(
    toml_key: &'static str,
    description: &'static str,
    key_placeholder: &'static str,
) -> FieldDoc {
    section_doc(
        toml_key,
        description,
        vec![FieldDoc {
            toml_key: "",
            type_display: "map",
            description,
            enum_values: None,
            nested: Some(NestedFieldDoc::Map {
                key_placeholder,
                value_fields: T::field_docs(),
                value_defaults: T::default_values(),
            }),
        }],
    )
}

const fn config_field(
    toml_key: &'static str,
    type_display: &'static str,
    description: &'static str,
) -> FieldDoc {
    FieldDoc {
        toml_key,
        type_display,
        description,
        enum_values: None,
        nested: None,
    }
}

fn web_search_field_docs() -> Vec<FieldDoc> {
    vec![config_field(
        "<provider-key>",
        "value",
        "Provider-specific web search plugin option. Supported keys depend on the enabled web-search plugin.",
    )]
}

fn empty_toml_table() -> toml::Value {
    toml::Value::Table(toml::Table::new())
}

impl BcodeConfig {
    /// Resolve the active model profile to a concrete provider/model selection.
    ///
    /// Environment variables override the configuration; even a credential such as
    /// `OPENAI_API_KEY` selects its provider unless `BCODE_MODEL_PROVIDER` or `BCODE_PROVIDER`
    /// names one. A `model.profile` naming no declared profile yields only `model_profile`.
    #[must_use]
    pub fn resolved_model_selection(&self) -> ResolvedModelSelection {
        self.resolved_model_selection_with_environment(&ProcessConfigEnvironment)
    }

    /// Resolve a named model profile without applying environment profile overrides.
    #[must_use]
    pub fn resolved_model_profile(&self, profile_name: &str) -> Option<ResolvedModelSelection> {
        self.model.profiles.get(profile_name)?;
        let mut scoped = self.clone();
        scoped.model.profile = Some(profile_name.to_string());
        scoped.model.provider_plugin_id = None;
        scoped.model.model_id = None;
        Some(
            scoped.resolved_model_selection_with_environment(&ConfigEnvironmentSnapshot::new(
                BTreeMap::new(),
                PathBuf::from("."),
            )),
        )
    }

    fn apply_model_profile(
        selection: &mut ResolvedModelSelection,
        profile_name: &str,
        profile: &ModelProfileConfig,
        reasoning: &ReasoningConfig,
    ) {
        if profile.auth_profile.is_some() || profile.auth_pool.is_some() {
            // A profile with its own authentication does not inherit the default connection.
            selection.external_auth_binding = None;
        }
        selection.provider_plugin_id = Some(profile.provider_plugin_id.clone());
        selection.provider_source = Some(ModelSelectionSource::Profile {
            name: profile_name.to_owned(),
        });
        if profile.model_id.is_some() {
            selection.model_id.clone_from(&profile.model_id);
            selection.model_source = Some(ModelSelectionSource::Profile {
                name: profile_name.to_owned(),
            });
        }
        if profile.auth_profile.is_some() {
            selection.auth_profile.clone_from(&profile.auth_profile);
        }
        if profile.auth_pool.is_some() {
            selection.auth_pool.clone_from(&profile.auth_pool);
        }
        selection
            .settings
            .extend(profile.settings.iter().map(|(k, v)| (k.clone(), v.clone())));
        selection.request = provider_request_values_from_json(&profile.request);
        selection.reasoning = merge_reasoning_config(reasoning, &profile.reasoning);
    }

    /// Resolve effective model/provider selection using an explicit environment.
    #[must_use]
    pub fn resolved_model_selection_with_environment(
        &self,
        environment: &impl ConfigEnvironment,
    ) -> ResolvedModelSelection {
        if let Some(profile_name) = &self.model.profile
            && !self.model.profiles.contains_key(profile_name)
        {
            // An explicit unresolved selection is not permission to use another account's
            // top-level configuration or environment defaults. Keep the requested identity
            // for diagnosis, but do not materialize a dispatchable target.
            return ResolvedModelSelection {
                model_profile: Some(profile_name.clone()),
                ..ResolvedModelSelection::default()
            };
        }
        let mut selection = ResolvedModelSelection {
            provider_plugin_id: self.model.provider_plugin_id.clone(),
            provider_source: self
                .model
                .provider_plugin_id
                .as_ref()
                .map(|_| ModelSelectionSource::Config),
            model_id: self.model.model_id.clone(),
            model_source: self
                .model
                .model_id
                .as_ref()
                .map(|_| ModelSelectionSource::Config),
            selected_model_id: self.model.model_id.clone(),
            model_profile: self.model.profile.clone(),
            auth_profile: self.model.auth_profile.clone(),
            auth_pool: self.model.auth_pool.clone(),
            settings: self.model.settings.clone(),
            request: BTreeMap::new(),
            reasoning: self.model.reasoning.clone(),
            external_auth_binding: self.model.external_auth_binding.clone(),
        };
        if let Some(profile_name) = &self.model.profile
            && let Some(profile) = self.model.profiles.get(profile_name)
        {
            Self::apply_model_profile(&mut selection, profile_name, profile, &self.model.reasoning);
        }
        self.apply_model_alias(&mut selection);
        if selection.provider_plugin_id.is_none()
            && let Some(config_provider) = self.provider_plugin_id_from_config_auth()
        {
            selection.provider_plugin_id = Some(config_provider);
            selection.provider_source = Some(ModelSelectionSource::AuthConfig);
        }
        if let Some((env_provider, provider_source)) =
            provider_plugin_id_and_source_from_config_environment(environment)
        {
            let provider_changed =
                selection.provider_plugin_id.as_deref() != Some(env_provider.as_str());
            selection.provider_plugin_id = Some(env_provider.clone());
            selection.provider_source = Some(provider_source);
            if let Some((model_id, model_source)) =
                model_id_and_source_from_config_environment(environment, &env_provider)
            {
                selection.model_id = Some(model_id);
                selection.model_source = Some(model_source);
            } else if provider_changed {
                // Do not pass a persisted model ID for a different provider. Let the selected
                // provider use its own default model when no provider-specific env model exists.
                selection.model_id = None;
                selection.model_source = None;
            }
            if provider_changed {
                selection.model_profile = None;
                selection.auth_profile = None;
                selection.auth_pool = None;
                selection.settings.clear();
                selection.external_auth_binding = None;
            }
        }
        if let Some(provider_plugin_id) = &selection.provider_plugin_id
            && let Some((model_id, model_source)) =
                model_id_and_source_from_config_environment(environment, provider_plugin_id)
        {
            selection.model_id = Some(model_id);
            selection.model_source = Some(model_source);
        }
        if let Some(profile) = environment.var(BCODE_AUTH_PROFILE_ENV)
            && !profile.trim().is_empty()
        {
            selection.auth_profile = self.qualify_auth_override(profile);
        }
        self.apply_model_metadata_override(&mut selection);
        selection
    }

    fn qualify_auth_override(&self, profile: String) -> Option<String> {
        match &self.active_context {
            Some(context) => contexts::qualify(context, &profile).ok(),
            None => Some(profile),
        }
    }

    fn apply_model_metadata_override(&self, selection: &mut ResolvedModelSelection) {
        let Some(model_id) = selection.model_id.as_deref() else {
            return;
        };
        let Some(metadata) = self.model.metadata.get(model_id) else {
            return;
        };
        if let Some(provider_plugin_id) = metadata.provider_plugin_id.as_deref()
            && selection.provider_plugin_id.as_deref() != Some(provider_plugin_id)
        {
            return;
        }
        if let Some(context_window) = metadata.context_window {
            selection.settings.insert(
                format!("model_metadata.{model_id}.context_window"),
                context_window.to_string(),
            );
        }
        if let Some(max_output_tokens) = metadata.max_output_tokens {
            selection.settings.insert(
                format!("model_metadata.{model_id}.max_output_tokens"),
                max_output_tokens.to_string(),
            );
        }
        if let Some(reasoning) = reasoning_capabilities_from_config(&metadata.reasoning) {
            insert_model_reasoning_settings(&mut selection.settings, model_id, &reasoning);
        }
    }

    /// Resolve a presentation-only label for the active model selection.
    ///
    /// Only the active profile participates; unrelated profiles for the same model do not.
    /// Explicit aliases take precedence unless they are the active profile's selected model.
    #[must_use]
    pub fn model_selection_display_name(
        &self,
        provider: Option<&str>,
        model: Option<&str>,
        requested_model: Option<&str>,
    ) -> Option<String> {
        let active = self.resolved_model_selection();
        let matches_active = active.provider_plugin_id.as_deref() == provider
            && active.model_id.as_deref() == model
            && requested_model
                .is_none_or(|requested| Some(requested) == active.selected_model_id.as_deref());
        if matches_active
            && let Some(profile) = self
                .model
                .profile
                .as_ref()
                .and_then(|name| self.model.profiles.get(name))
            && let Some(label) = profile
                .display_name
                .as_ref()
                .filter(|name| !name.trim().is_empty())
        {
            return Some(label.clone());
        }
        let selected = requested_model.or_else(|| {
            matches_active
                .then_some(active.selected_model_id.as_deref())
                .flatten()
        })?;
        let alias = self.model.aliases.get(selected)?;
        if Some(alias.model_id.as_str()) != model
            || alias
                .provider_plugin_id
                .as_deref()
                .is_some_and(|id| Some(id) != provider)
        {
            return None;
        }
        alias
            .display_name
            .as_ref()
            .filter(|name| !name.trim().is_empty())
            .cloned()
    }

    fn apply_model_alias(&self, selection: &mut ResolvedModelSelection) {
        let Some(selected_model_id) = selection.model_id.clone() else {
            return;
        };
        let Some(alias) = self.model.aliases.get(&selected_model_id) else {
            selection.selected_model_id = Some(selected_model_id);
            return;
        };
        selection.selected_model_id = Some(selected_model_id.clone());
        if let Some(provider_plugin_id) = &alias.provider_plugin_id {
            selection.provider_plugin_id = Some(provider_plugin_id.clone());
            selection.provider_source = Some(ModelSelectionSource::Alias {
                name: selected_model_id.clone(),
            });
        }
        selection.model_id = Some(alias.model_id.clone());
        selection.model_source = Some(ModelSelectionSource::Alias {
            name: selected_model_id.clone(),
        });
        let mut request = provider_request_values_from_json(&alias.request);
        request.extend(selection.request.clone());
        selection.request = request;
    }

    fn provider_plugin_id_from_config_auth(&self) -> Option<String> {
        PROVIDER_ENVIRONMENT_SPECS
            .iter()
            .find(|spec| (spec.config_auth_is_configured)(self))
            .map(|spec| spec.plugin_id.to_string())
    }
}

const fn no_config_auth_signal(_config: &BcodeConfig) -> bool {
    false
}

fn openai_config_auth_is_configured(config: &BcodeConfig) -> bool {
    config
        .auth
        .openai
        .as_ref()
        .is_some_and(|auth| auth.backend == "sshenv")
}

fn provider_request_values_from_json(
    values: &BTreeMap<String, serde_json::Value>,
) -> BTreeMap<String, bcode_model::ProviderRequestValue> {
    values
        .iter()
        .map(|(key, value)| {
            (
                key.clone(),
                bcode_model::ProviderRequestValue::from(value.clone()),
            )
        })
        .collect()
}

/// Return a provider plugin ID explicitly or implicitly selected by environment variables.
///
/// A `BCODE_MODEL_PROVIDER` or `BCODE_PROVIDER` value naming no known provider is ignored.
#[must_use]
pub fn provider_plugin_id_from_environment() -> Option<String> {
    provider_plugin_id_from_config_environment(&ProcessConfigEnvironment)
}

/// Return a provider plugin ID selected by an explicit config environment.
///
/// A `BCODE_MODEL_PROVIDER` or `BCODE_PROVIDER` value naming no known provider is ignored.
#[must_use]
pub fn provider_plugin_id_from_config_environment(
    environment: &impl ConfigEnvironment,
) -> Option<String> {
    first_env_value(environment, ["BCODE_MODEL_PROVIDER", "BCODE_PROVIDER"])
        .and_then(|value| normalize_provider_plugin_id(&value))
        .or_else(|| implicit_provider_plugin_id_from_environment(environment))
}

fn provider_plugin_id_and_source_from_config_environment(
    environment: &impl ConfigEnvironment,
) -> Option<(String, ModelSelectionSource)> {
    for variable in ["BCODE_MODEL_PROVIDER", "BCODE_PROVIDER"] {
        if let Some(value) = environment
            .var(variable)
            .filter(|value| !value.trim().is_empty())
            && let Some(provider) = normalize_provider_plugin_id(&value)
        {
            return Some((
                provider,
                ModelSelectionSource::Environment {
                    variable: variable.to_string(),
                },
            ));
        }
    }
    PROVIDER_ENVIRONMENT_SPECS.iter().find_map(|spec| {
        spec.signal_env_vars.iter().find_map(|variable| {
            environment
                .var(variable)
                .filter(|value| !value.trim().is_empty())
                .map(|_| {
                    (
                        spec.plugin_id.to_string(),
                        ModelSelectionSource::Environment {
                            variable: (*variable).to_string(),
                        },
                    )
                })
        })
    })
}

fn model_id_and_source_from_config_environment(
    environment: &impl ConfigEnvironment,
    provider_plugin_id: &str,
) -> Option<(String, ModelSelectionSource)> {
    PROVIDER_ENVIRONMENT_SPECS
        .iter()
        .find(|spec| spec.plugin_id == provider_plugin_id)
        .and_then(|spec| {
            spec.model_env_vars.iter().find_map(|variable| {
                environment
                    .var(variable)
                    .filter(|value| !value.trim().is_empty())
                    .map(|value| {
                        (
                            value,
                            ModelSelectionSource::Environment {
                                variable: (*variable).to_string(),
                            },
                        )
                    })
            })
        })
}

fn implicit_provider_plugin_id_from_environment(
    environment: &impl ConfigEnvironment,
) -> Option<String> {
    PROVIDER_ENVIRONMENT_SPECS.iter().find_map(|spec| {
        first_env_value_from_slice(environment, spec.signal_env_vars)
            .map(|_| spec.plugin_id.to_string())
    })
}

fn normalize_provider_plugin_id(value: &str) -> Option<String> {
    let value = value.trim().to_ascii_lowercase();
    PROVIDER_ENVIRONMENT_SPECS
        .iter()
        .find(|spec| spec.aliases.contains(&value.as_str()))
        .map(|spec| spec.plugin_id.to_string())
}

fn first_env_value<const N: usize>(
    environment: &impl ConfigEnvironment,
    names: [&str; N],
) -> Option<String> {
    first_env_value_from_slice(environment, &names)
}

fn first_env_value_from_slice(
    environment: &impl ConfigEnvironment,
    names: &[&str],
) -> Option<String> {
    names.iter().find_map(|name| match environment.var(name) {
        Some(value) if !value.trim().is_empty() => Some(value),
        _ => None,
    })
}

/// Config composition metadata and profile selection.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, ConfigDoc)]
#[config_doc(section = "composition")]
#[serde(default)]
pub struct CompositionConfig {
    /// Active profile id to apply when `profile:active` appears in the layer order.
    pub active_profile: Option<String>,
    /// Explicit layer precedence order. Supported values are `defaults`, `config`,
    /// `profile:active`, and `profile:<id>`.
    pub layer_order: Vec<String>,
    /// User-defined composition profiles keyed by profile id.
    #[config_doc(nested, map_key = "<profile>")]
    pub profiles: BTreeMap<String, CompositionProfile>,
}

/// Reusable config profile patch.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, ConfigDoc)]
#[config_doc(section = "composition_profile")]
#[serde(default)]
pub struct CompositionProfile {
    /// Parent profiles applied left-to-right before this profile patch.
    pub extends: Vec<String>,
    /// Raw partial `BcodeConfig` TOML patch.
    #[config_doc(value_type = "table")]
    pub patch: toml::Table,
}

/// Non-secret configuration launch provenance. This contains no config contents or environment dump.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigLaunchContext {
    /// Explicit file layers, in application order; paths are absolute when captured.
    pub config_files: Vec<PathBuf>,
    /// Whether inline overrides prevent faithful file-only reproduction.
    pub inline_overrides: bool,
    /// Directory containing optional user-managed provider config files.
    pub provider_config_directory: PathBuf,
    /// Complete load-time sources for verified restart recovery. Absent legacy
    /// provenance is explicitly unavailable, never inferred by the daemon.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recovery_sources: Option<recovery::ConfigRecoverySources>,
}

/// Capture the initiating process's config sources without exposing their contents.
#[must_use]
pub fn config_launch_context(cwd: &Path) -> ConfigLaunchContext {
    let overrides = effective_config_overrides(&ProcessConfigEnvironment);
    let recovery_sources = recovery::sources_from_overrides(
        cwd,
        &default_config_paths_with_environment(&ProcessConfigEnvironment),
        &overrides,
    );
    ConfigLaunchContext {
        recovery_sources: Some(recovery_sources),
        config_files: [
            overrides.base_config_path,
            overrides.env_config_path,
            overrides.cli_config_path,
        ]
        .into_iter()
        .flatten()
        .map(|path| {
            if path.is_absolute() {
                path
            } else {
                cwd.join(path)
            }
        })
        .collect(),
        inline_overrides: overrides.env_config_toml.is_some()
            || overrides.cli_config_toml.is_some(),
        provider_config_directory: default_config_dir().join("providers"),
    }
}

/// Build a TOML override for worktree base ref.
#[must_use]
pub fn worktree_base_ref_override_toml(base_ref: WorktreeBaseRefConfig) -> String {
    let value = match base_ref {
        WorktreeBaseRefConfig::Auto => "auto",
        WorktreeBaseRefConfig::DefaultBranch => "default_branch",
        WorktreeBaseRefConfig::Head => "head",
    };
    format!("[worktree]\nbase_ref = {}\n", toml_string(value))
}

fn process_config_overrides() -> &'static std::sync::RwLock<Option<ConfigLoadOverrides>> {
    static OVERRIDES: std::sync::OnceLock<std::sync::RwLock<Option<ConfigLoadOverrides>>> =
        std::sync::OnceLock::new();
    OVERRIDES.get_or_init(|| std::sync::RwLock::new(None))
}

/// Guard that restores prior process-scoped config load overrides when dropped.
#[derive(Debug)]
pub struct ConfigOverrideGuard {
    previous: Option<ConfigLoadOverrides>,
}

impl Drop for ConfigOverrideGuard {
    fn drop(&mut self) {
        let mut guard = process_config_overrides()
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        (*guard).clone_from(&self.previous);
    }
}

/// Apply process-scoped config load overrides until the returned guard is dropped.
#[must_use]
pub fn push_process_config_overrides(overrides: ConfigLoadOverrides) -> ConfigOverrideGuard {
    let mut guard = process_config_overrides()
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let previous = guard.clone();
    *guard = Some(overrides);
    drop(guard);
    ConfigOverrideGuard { previous }
}

/// Add request-scoped inline configuration above the current launch selection.
///
/// Retains file paths, profile selection and existing inline layers. Dropping the
/// guard restores the exact previous selection; no configuration file is written.
///
/// # Errors
///
/// Returns an error when the existing inline selection or overlay is invalid TOML.
pub fn push_process_inline_config_overlay(
    overlay: &str,
) -> Result<ConfigOverrideGuard, ConfigError> {
    let mut overrides = effective_config_overrides(&ProcessConfigEnvironment);
    let mut value = overrides.cli_config_toml.as_deref().map_or_else(
        || Ok(toml::Value::Table(toml::Table::new())),
        |raw| parse_raw_toml_config(raw, "current inline selection"),
    )?;
    merge_toml_value(
        &mut value,
        parse_raw_toml_config(overlay, "request overlay")?,
    );
    overrides.cli_config_toml =
        Some(
            toml::to_string(&value).map_err(|error| ConfigError::Composition {
                message: format!("request overlay serialization failed: {error}"),
            })?,
        );
    Ok(push_process_config_overrides(overrides))
}

/// Return the required exclusive configuration file selected for this process.
///
/// Launchers must explicitly forward this selection to child Bcode processes;
/// process-scoped overrides are not inherited across process boundaries.
pub fn process_exclusive_config_path() -> Option<PathBuf> {
    process_config_overrides()
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .as_ref()
        .and_then(|overrides| overrides.exclusive_config_path.clone())
}

/// Merge TOML documents using the shared format-neutral composition engine.
fn merge_toml_value(base: &mut toml::Value, overlay: toml::Value) {
    merge_config_values(base, overlay);
}

/// Write `[presentation.streaming] enabled` as `smooth`, the field it is an alias of.
///
/// Composition lays configuration over the serialized typed defaults, which name the field
/// `smooth`; the alias alongside it would then be a duplicate field. Both written explicitly
/// are left as written, so deserialization still rejects them as duplicates.
fn rename_legacy_streaming_smooth(raw: &mut toml::Value) {
    let Some(streaming) = raw
        .get_mut("presentation")
        .and_then(|presentation| presentation.get_mut("streaming"))
        .and_then(toml::Value::as_table_mut)
    else {
        return;
    };
    if !streaming.contains_key("smooth")
        && let Some(enabled) = streaming.remove("enabled")
    {
        streaming.insert("smooth".to_owned(), enabled);
    }
}

/// Apply `[composition]` over typed defaults, then resolve contexts.
fn resolve_composed_config_value(
    raw: &toml::Value,
) -> Result<(toml::Value, CompositionResolution), ConfigError> {
    let defaults = match toml::Value::try_from(BcodeConfig::default()) {
        Ok(toml::Value::Table(defaults)) => defaults,
        Ok(_) => {
            return Err(ConfigError::Composition {
                message: "default config must serialize to a table".to_owned(),
            });
        }
        Err(source) => {
            return Err(ConfigError::Composition {
                message: format!("failed to serialize default config: {source}"),
            });
        }
    };
    let mut raw = raw.clone();
    rename_legacy_streaming_smooth(&mut raw);
    let (resolved, resolution) = bcode_config_layers::resolve_composition(&raw, defaults)?;
    let mut resolved = toml::Value::Table(resolved);
    contexts::resolve(&mut resolved)?;
    Ok((resolved, resolution))
}

/// Return true when environment variables imply Bedrock should be selected.
#[must_use]
pub fn bedrock_environment_is_configured() -> bool {
    bedrock_environment_is_configured_with_environment(&ProcessConfigEnvironment)
}

/// Return true when explicit environment variables imply Bedrock should be selected.
#[must_use]
pub fn bedrock_environment_is_configured_with_environment(
    environment: &impl ConfigEnvironment,
) -> bool {
    PROVIDER_ENVIRONMENT_SPECS
        .iter()
        .find(|spec| spec.plugin_id == "bcode.bedrock")
        .is_some_and(|spec| first_env_value_from_slice(environment, spec.signal_env_vars).is_some())
}

/// Whether this process likely has no browser the user can see.
///
/// True for SSH sessions without a forwarded display, and on Linux/BSD for sessions with
/// neither X11 nor Wayland. macOS and Windows local sessions always have a desktop.
#[must_use]
pub fn headless_session(environment: &impl ConfigEnvironment) -> bool {
    headless_session_for(
        environment,
        cfg!(all(unix, not(target_os = "macos"), not(target_os = "ios"))),
    )
}

fn headless_session_for(environment: &impl ConfigEnvironment, desktop_needs_display: bool) -> bool {
    let present = |key: &str| {
        environment
            .var_os(key)
            .is_some_and(|value| !value.is_empty())
    };
    let display = present("DISPLAY") || present("WAYLAND_DISPLAY");
    let remote = present("SSH_CONNECTION") || present("SSH_CLIENT") || present("SSH_TTY");
    !display && (remote || desktop_needs_display)
}

/// First-run setup preferences, also respected when reopening Settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ConfigDoc)]
#[config_doc(section = "onboarding")]
pub struct OnboardingConfig {
    /// Discover external credentials automatically. Does not disable configured authentication.
    #[serde(default = "default_true")]
    pub credential_discovery: bool,
    /// Open authentication URLs automatically. Disable to copy URLs manually.
    ///
    /// Sessions without a local browser (SSH without a forwarded display, or a Linux/BSD
    /// console without X11/Wayland) never open one; set `BCODE_NO_BROWSER=0` to override.
    #[serde(default = "default_true")]
    pub open_browser: bool,
}

impl Default for OnboardingConfig {
    fn default() -> Self {
        Self {
            credential_discovery: true,
            open_browser: true,
        }
    }
}

impl OnboardingConfig {
    /// Resolve browser launch policy.
    ///
    /// Configuration opt-out always wins. `BCODE_NO_BROWSER` set to anything other than
    /// `0`/`false` disables opening; set to `0`/`false` it forces opening even in a session
    /// detected as headless. Otherwise a headless session (see [`headless_session`]) never
    /// opens a browser, so the URL is shown for use on another device instead.
    #[must_use]
    pub fn browser_opening_enabled(&self, environment: &impl ConfigEnvironment) -> bool {
        if !self.open_browser {
            return false;
        }
        environment.var_os("BCODE_NO_BROWSER").map_or_else(
            || !headless_session(environment),
            |value| value == "0" || value == "false",
        )
    }

    /// Resolve automatic discovery before accessing any credential source.
    ///
    /// Any explicit opt-out wins. Environment presence is interpreted conservatively:
    /// only `0` and `false` are false; unknown values disable discovery.
    #[must_use]
    pub fn credential_discovery_enabled(
        &self,
        cli_disabled: bool,
        environment: &impl ConfigEnvironment,
    ) -> bool {
        self.credential_discovery
            && !cli_disabled
            && environment
                .var_os("BCODE_NO_CREDENTIAL_DISCOVERY")
                .is_none_or(|value| value == "0" || value == "false")
    }
}

/// Which configuration files Bcode may read again to restore a launch's model selection, such
/// as for a workflow run's agent turns or a queued turn after a daemon restart.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, ConfigDoc)]
#[config_doc(section = "config_recovery")]
pub struct ConfigRecoveryConfig {
    /// `any` reads every file the launch loaded, wherever it lives or a symlink to it points;
    /// `confined` reads only the working directory, the configuration directory and
    /// `allowed_roots`. Either way, replay is refused when a file appeared or disappeared since
    /// launch, or an edit changed the configuration that affects execution.
    #[serde(default)]
    pub reads: ConfigRecoveryReads,
    /// Further absolute directories `confined` reads may use.
    #[serde(default)]
    pub allowed_roots: Vec<PathBuf>,
}

/// How far restoring a launch's configuration may read; see [`ConfigRecoveryConfig::reads`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, ConfigDocEnum)]
#[serde(rename_all = "snake_case")]
pub enum ConfigRecoveryReads {
    /// Any file the launch loaded.
    #[default]
    Any,
    /// Only the working directory, the configuration directory and the allowed roots.
    Confined,
}

/// Repository invariant guidance configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ConfigDoc)]
#[config_doc(section = "invariants")]
pub struct InvariantsConfig {
    /// Master switch for all invariant prompt and selector behavior.
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Invariant guidance mode.
    #[serde(default)]
    pub mode: InvariantGuidanceMode,
    /// Maximum invariants included by relevant mode.
    #[serde(default = "default_invariant_max_selected")]
    pub max_selected: std::num::NonZeroUsize,
    /// Include the selector's compact task summary in reminders.
    #[serde(default = "default_true")]
    pub include_task_summary: bool,
    /// Relevant-invariant selector behavior.
    #[config_doc(nested)]
    #[serde(default)]
    pub selector: InvariantSelectorConfig,
}

impl Default for InvariantsConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            mode: InvariantGuidanceMode::Full,
            max_selected: default_invariant_max_selected(),
            include_task_summary: true,
            selector: InvariantSelectorConfig::default(),
        }
    }
}

/// Repository invariant guidance mode.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, ConfigDocEnum)]
#[serde(rename_all = "snake_case")]
pub enum InvariantGuidanceMode {
    /// Include the complete invariant catalog and perform no selector calls.
    #[default]
    Full,
    /// Include only invariants selected for the current task.
    Relevant,
}

/// Relevant-invariant selector configuration.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, ConfigDoc)]
#[config_doc(section = "selector")]
pub struct InvariantSelectorConfig {
    /// Optional model profile used by selector requests. The active model is used when omitted.
    #[serde(default)]
    pub model_profile: Option<String>,
    /// Optional initial selector deadline. Omitted values wait for completion.
    #[serde(default)]
    pub initial_timeout_ms: Option<std::num::NonZeroU64>,
    /// Optional background selector deadline. Omitted values wait for completion.
    #[serde(default)]
    pub background_timeout_ms: Option<std::num::NonZeroU64>,
    /// If a background selector is still running when a new user prompt arrives, wait for it
    /// before using the previous selection.
    #[serde(default)]
    pub wait_for_background_on_next_prompt: bool,
    /// Request provider cancellation when a configured deadline expires.
    #[serde(default)]
    pub cancel_on_timeout: bool,
    /// Request cancellation for work superseded by newer guidance.
    #[serde(default)]
    pub cancel_stale: bool,
    /// Behavior when a configured selector deadline expires.
    #[serde(default)]
    pub on_timeout: InvariantSelectorTimeoutPolicy,
}

/// Relevant-invariant behavior after an explicitly configured selector deadline.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, ConfigDocEnum)]
#[serde(rename_all = "snake_case")]
pub enum InvariantSelectorTimeoutPolicy {
    /// Include the complete catalog for this request.
    #[default]
    Full,
    /// Reuse prior focused guidance, falling back to the complete catalog.
    Previous,
    /// Use deterministic local relevance matching.
    Deterministic,
    /// Explicitly omit guidance for this request.
    None,
}

const fn default_invariant_max_selected() -> std::num::NonZeroUsize {
    std::num::NonZeroUsize::new(6).expect("invariant selection count is non-zero")
}

/// Model-scoped prompt profile configuration.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, ConfigDoc)]
#[config_doc(section = "prompt_profile")]
pub struct PromptProfileConfig {
    /// Selection controls for profiles shipped with Bcode.
    #[config_doc(nested)]
    #[serde(default)]
    pub bundled: BundledPromptProfileConfig,
    /// Base layer applied to every model.
    #[config_doc(nested)]
    #[serde(default)]
    pub default: PromptProfileLayerConfig,
    /// Layers keyed by exact model-provider plugin ID.
    #[serde(default)]
    pub provider: BTreeMap<String, PromptProfileLayerConfig>,
    /// Layers keyed by exact catalog family.
    #[serde(default)]
    pub family: BTreeMap<String, PromptProfileLayerConfig>,
    /// Layers keyed by exact stable catalog entry ID.
    #[serde(default)]
    pub catalog_entry: BTreeMap<String, PromptProfileLayerConfig>,
    /// Layers keyed by exact effective model ID.
    #[serde(default)]
    pub model: BTreeMap<String, PromptProfileLayerConfig>,
}

/// Selection controls for prompt profiles shipped with Bcode.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, ConfigDoc)]
#[config_doc(section = "bundled")]
pub struct BundledPromptProfileConfig {
    /// Bundled profile IDs that must not contribute to resolved prompts.
    #[serde(default)]
    pub disabled: BTreeSet<String>,
}

/// One prompt-profile precedence layer.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, ConfigDoc)]
#[config_doc(section = "profile_layer")]
pub struct PromptProfileLayerConfig {
    /// System-prompt composition behavior.
    #[serde(default)]
    pub system_prompt_mode: PromptProfileTextMode,
    /// Text composed into the stable system prompt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system_prompt: Option<String>,
    /// Tool-description overrides keyed by exact tool name.
    #[serde(default)]
    pub tool_description: BTreeMap<String, ToolDescriptionOverrideConfig>,
}

/// Text composition mode used by prompt profiles.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, ConfigDocEnum)]
#[serde(rename_all = "snake_case")]
pub enum PromptProfileTextMode {
    /// Add text after the current value.
    #[default]
    Append,
    /// Add text before the current value.
    Prepend,
    /// Replace the current value.
    Replace,
}

/// Declarative tool-description override.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, ConfigDoc)]
#[config_doc(section = "tool_description")]
pub struct ToolDescriptionOverrideConfig {
    /// Description composition behavior.
    #[serde(default)]
    pub mode: PromptProfileTextMode,
    /// Text composed with the original description.
    pub text: String,
}

/// System prompt assembly configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ConfigDoc)]
#[config_doc(section = "system_prompt")]
pub struct SystemPromptConfig {
    /// Base system prompt mode.
    #[serde(default)]
    pub mode: SystemPromptMode,
    /// Replacement system prompt text when replacement mode is active.
    #[serde(default)]
    pub text: Option<String>,
    /// Optional maximum characters loaded from repository agent instructions.
    /// Omitted values load the complete file.
    #[serde(default)]
    pub repository_instructions_max_chars: Option<std::num::NonZeroUsize>,
    /// Optional maximum characters loaded from a repository invariant catalog.
    /// Omitted values load the complete file.
    #[serde(default)]
    pub repository_invariants_max_chars: Option<std::num::NonZeroUsize>,
    /// Optional maximum characters loaded from the user instructions file (`AGENTS.md` in the
    /// Bcode configuration directory). Omitted values load the complete file.
    #[serde(default)]
    pub user_instructions_max_chars: Option<std::num::NonZeroUsize>,
    /// Maximum characters of Git status included in dynamic repository context.
    #[serde(default = "default_git_status_max_chars")]
    pub git_status_max_chars: std::num::NonZeroUsize,
    /// Toggleable built-in system prompt sections.
    #[config_doc(nested)]
    #[serde(default)]
    pub sections: SystemPromptSectionsConfig,
}

impl Default for SystemPromptConfig {
    fn default() -> Self {
        Self {
            mode: SystemPromptMode::Default,
            text: None,
            repository_instructions_max_chars: None,
            repository_invariants_max_chars: None,
            user_instructions_max_chars: None,
            git_status_max_chars: default_git_status_max_chars(),
            sections: SystemPromptSectionsConfig::default(),
        }
    }
}

const fn default_git_status_max_chars() -> std::num::NonZeroUsize {
    std::num::NonZeroUsize::new(4_000).expect("Git status limit is non-zero")
}

/// Base system prompt mode.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, ConfigDocEnum)]
#[serde(rename_all = "snake_case")]
pub enum SystemPromptMode {
    #[default]
    Default,
    Replace,
}

/// Toggleable system prompt sections.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ConfigDoc)]
#[allow(clippy::struct_excessive_bools)]
#[config_doc(section = "sections")]
pub struct SystemPromptSectionsConfig {
    /// Include the current local date, time, and UTC offset in request-only context.
    #[serde(default = "default_true")]
    pub current_datetime: bool,
    /// Include non-identifying operating-system, architecture, and shell context.
    #[serde(default = "default_true")]
    pub execution_environment: bool,
    /// Include non-secret local/container/remote execution classification.
    #[serde(default = "default_true")]
    pub hosting_environment: bool,
    /// Include locale and preferred-language context.
    #[serde(default = "default_true")]
    pub locale: bool,
    /// Include bounded Git revision and upstream context.
    #[serde(default = "default_true")]
    pub git_revision: bool,
    /// Include the active agent profile and generic operating mode.
    #[serde(default = "default_true")]
    pub runtime_mode: bool,
    /// Include bounded toolchain versions discovered by invoking known version commands.
    #[serde(default)]
    pub toolchain_context: bool,
    /// Include whether the current checkout is a linked Git worktree.
    #[serde(default = "default_true")]
    pub worktree_context: bool,
    /// Include the active declarative configuration profile name when one is selected.
    #[serde(default = "default_true")]
    pub config_profile: bool,
    /// Include request-only, non-secret configuration discovery and execution selection guidance.
    #[serde(default = "default_true")]
    pub config_selection: bool,
    /// Include repository invariants independently of ordinary repository context.
    #[serde(default = "default_true")]
    pub repository_invariants: bool,
    /// Include static repository context.
    #[serde(default = "default_true")]
    pub repository_context: bool,
    /// Include the user instructions file (`AGENTS.md` in the Bcode configuration directory),
    /// which describes the user's environment across every repository.
    #[serde(default = "default_true")]
    pub user_instructions: bool,
    /// Include dynamic repository context.
    #[serde(default = "default_true")]
    pub dynamic_repository_context: bool,
    /// Include agent-specific suffix text.
    #[serde(default = "default_true")]
    pub agent_suffix: bool,
    /// Allow explicit user overrides of contextual workflow guidance, without bypassing permissions.
    #[serde(default = "default_true")]
    pub user_authority: bool,
    /// Include the skill catalog.
    #[serde(default = "default_true")]
    pub skill_catalog: bool,
    /// Apply model-scoped prompt-profile text.
    #[serde(default = "default_true")]
    pub model_profile: bool,
    /// Include sections contributed by enabled plugins, such as guidance for their tools.
    #[serde(default = "default_true")]
    pub plugin_contributions: bool,
}

impl Default for SystemPromptSectionsConfig {
    fn default() -> Self {
        Self {
            current_datetime: true,
            execution_environment: true,
            hosting_environment: true,
            locale: true,
            git_revision: true,
            runtime_mode: true,
            toolchain_context: false,
            worktree_context: true,
            config_profile: true,
            config_selection: true,
            repository_invariants: true,
            repository_context: true,
            user_instructions: true,
            dynamic_repository_context: true,
            agent_suffix: true,
            user_authority: true,
            skill_catalog: true,
            model_profile: true,
            plugin_contributions: true,
        }
    }
}

/// Skill discovery and activation configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ConfigDoc)]
#[allow(clippy::struct_excessive_bools)]
#[config_doc(section = "skills")]
pub struct SkillsConfig {
    /// Whether skill discovery and activation are enabled.
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Intended skill auto-activation behavior. Currently has no effect.
    #[serde(default)]
    pub auto_activate: SkillAutoActivateMode,
    /// Whether repository-local skills are discovered.
    #[serde(default = "default_true")]
    pub include_repo_skills: bool,
    /// Whether generic repository skills are discovered.
    #[serde(default = "default_true")]
    pub include_generic_repo_skills: bool,
    /// Whether skills from user configuration roots are discovered.
    #[serde(default = "default_true")]
    pub include_user_skills: bool,
    /// Whether Claude-compatible skill layouts are discovered.
    #[serde(default = "default_true")]
    pub include_compat_claude_skills: bool,
    /// Optional maximum bytes of skill context included in prompts.
    /// Omitted values include complete skill instructions.
    #[serde(default)]
    pub max_context_bytes: Option<std::num::NonZeroUsize>,
    /// Maximum bytes read from a single skill definition file.
    #[serde(default = "default_skill_file_bytes")]
    pub max_skill_file_bytes: std::num::NonZeroU64,
    /// Maximum characters stored in a skill context transcript preview.
    #[serde(default = "default_skill_preview_chars")]
    pub preview_max_chars: std::num::NonZeroUsize,
    /// Whether symlinks are followed while discovering skill files.
    #[serde(default)]
    pub follow_symlinks: bool,
    /// Additional skill source paths.
    #[config_doc(nested)]
    #[serde(default)]
    pub sources: SkillSourceConfig,
    /// Disabled skill IDs.
    #[config_doc(nested)]
    #[serde(default)]
    pub disabled: DisabledSkillsConfig,
    /// Skill prompt catalog configuration.
    #[config_doc(nested)]
    #[serde(default)]
    pub prompt: SkillPromptConfig,
    /// Skill model policy enforcement configuration.
    #[config_doc(nested)]
    #[serde(default)]
    pub model_policy: SkillModelPolicyConfig,
}

impl Default for SkillsConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            auto_activate: SkillAutoActivateMode::Suggest,
            include_repo_skills: true,
            include_generic_repo_skills: true,
            include_user_skills: true,
            include_compat_claude_skills: true,
            max_context_bytes: None,
            max_skill_file_bytes: default_skill_file_bytes(),
            preview_max_chars: default_skill_preview_chars(),
            follow_symlinks: true,
            sources: SkillSourceConfig::default(),
            disabled: DisabledSkillsConfig::default(),
            prompt: SkillPromptConfig::default(),
            model_policy: SkillModelPolicyConfig::default(),
        }
    }
}

impl SkillsConfig {
    /// Return disabled skill IDs in registry form.
    #[must_use]
    pub fn disabled_skill_ids(&self) -> BTreeSet<SkillId> {
        self.disabled
            .ids
            .iter()
            .cloned()
            .map(SkillId::new)
            .collect()
    }
}

/// Skill auto-activation behavior.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, ConfigDocEnum)]
#[serde(rename_all = "snake_case")]
pub enum SkillAutoActivateMode {
    Off,
    #[default]
    Suggest,
    On,
}

/// Skill model policy enforcement configuration.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, ConfigDoc)]
#[config_doc(section = "model_policy")]
pub struct SkillModelPolicyConfig {
    /// Whether manual model changes may override active required-skill models.
    #[serde(default)]
    pub required_override: SkillRequiredModelOverride,
    /// Behavior when a required skill model cannot be resolved.
    #[serde(default)]
    pub required_unresolved: SkillUnresolvedModelBehavior,
    /// Behavior when a preferred skill model cannot be resolved.
    #[serde(default = "default_preferred_unresolved_model_behavior")]
    pub preferred_unresolved: SkillUnresolvedModelBehavior,
    /// Provider fallback order used when a skill model omits provider.
    #[serde(default)]
    pub provider_fallback: Vec<String>,
    /// Per-skill model policy overrides by skill ID.
    #[serde(default)]
    pub skill: BTreeMap<String, SkillModelPolicyOverrideConfig>,
}

/// Per-skill model policy override configuration.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, ConfigDoc)]
#[config_doc(section = "skill")]
pub struct SkillModelPolicyOverrideConfig {
    /// Whether manual model changes may override this skill's required model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub required_override: Option<SkillRequiredModelOverride>,
    /// Behavior when this skill's required model cannot be resolved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub required_unresolved: Option<SkillUnresolvedModelBehavior>,
    /// Behavior when this skill's preferred model cannot be resolved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preferred_unresolved: Option<SkillUnresolvedModelBehavior>,
    /// Provider fallback order used when this skill model omits provider.
    #[serde(default)]
    pub provider_fallback: Vec<String>,
}

/// Required skill model manual override behavior.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, ConfigDocEnum)]
#[serde(rename_all = "snake_case")]
pub enum SkillRequiredModelOverride {
    /// Deny manual model changes while the required-model skill is active.
    #[default]
    Deny,
    /// Allow manual model changes even while the required-model skill is active.
    Allow,
}

/// Behavior for unresolved skill-declared models.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, ConfigDocEnum)]
#[serde(rename_all = "snake_case")]
pub enum SkillUnresolvedModelBehavior {
    /// Fail the operation.
    #[default]
    Deny,
    /// Log a warning and continue without applying the skill model.
    Warn,
    /// Continue without applying the skill model.
    Ignore,
}

const fn default_preferred_unresolved_model_behavior() -> SkillUnresolvedModelBehavior {
    SkillUnresolvedModelBehavior::Warn
}

/// Source-specific advertisement mode; does not affect manual invocation.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, ConfigDocEnum)]
#[serde(rename_all = "snake_case")]
pub enum SkillAdvertiseMode {
    /// Advertise every eligible skill.
    #[default]
    All,
    /// Advertise only listed IDs.
    Allowlist,
}

/// Advertisement policy for the user configuration source.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, ConfigDoc)]
#[config_doc(section = "user_config")]
pub struct SkillAdvertisementConfig {
    /// Advertise all eligible skills or use an exact-ID allowlist.
    #[serde(default)]
    pub advertise: SkillAdvertiseMode,
    /// Exact skill IDs eligible in allowlist mode.
    #[serde(default)]
    pub ids: BTreeSet<String>,
}

/// Prompt policies by skill discovery source.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, ConfigDoc)]
#[config_doc(section = "sources")]
pub struct SkillPromptSourcesConfig {
    /// Skills discovered under the user configuration directory.
    #[config_doc(nested)]
    #[serde(default)]
    pub user_config: SkillAdvertisementConfig,
}

/// Skill prompt catalog configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ConfigDoc)]
#[config_doc(section = "prompt")]
pub struct SkillPromptConfig {
    /// Source-specific model advertisement policies.
    #[config_doc(nested)]
    #[serde(default)]
    pub sources: SkillPromptSourcesConfig,
    /// Catalog rendering mode.
    #[serde(default)]
    pub catalog: SkillPromptCatalogMode,
    /// Optional maximum skill catalog bytes included in prompts.
    /// Omitted values include the complete catalog.
    #[serde(default)]
    pub max_bytes: Option<std::num::NonZeroUsize>,
    /// Optional maximum skill description characters included in prompts.
    /// Omitted values include complete descriptions.
    #[serde(default)]
    pub max_description_chars: Option<std::num::NonZeroUsize>,
    /// Whether skill source paths are included in the prompt catalog.
    #[serde(default = "default_true")]
    pub include_sources: bool,
    /// Whether skill keywords are included in the prompt catalog.
    #[serde(default)]
    pub include_keywords: bool,
}

impl Default for SkillPromptConfig {
    fn default() -> Self {
        Self {
            sources: SkillPromptSourcesConfig::default(),
            catalog: SkillPromptCatalogMode::Summary,
            max_bytes: None,
            max_description_chars: None,
            include_sources: true,
            include_keywords: false,
        }
    }
}

/// Skill prompt catalog rendering mode.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, ConfigDocEnum)]
#[serde(rename_all = "snake_case")]
pub enum SkillPromptCatalogMode {
    Off,
    NamesOnly,
    #[default]
    Summary,
}

/// Additional skill source paths.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, ConfigDoc)]
#[config_doc(section = "sources")]
pub struct SkillSourceConfig {
    /// Additional filesystem roots scanned for skills.
    #[serde(default)]
    pub paths: Vec<PathBuf>,
}

/// Disabled skill IDs.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, ConfigDoc)]
#[config_doc(section = "disabled")]
pub struct DisabledSkillsConfig {
    /// Skill IDs disabled by configuration.
    #[serde(default)]
    pub ids: BTreeSet<String>,
}

const fn default_skill_file_bytes() -> std::num::NonZeroU64 {
    std::num::NonZeroU64::new(256 * 1024).expect("skill file limit is non-zero")
}

const fn default_skill_preview_chars() -> std::num::NonZeroUsize {
    std::num::NonZeroUsize::new(2_000).expect("skill preview limit is non-zero")
}

const fn default_true() -> bool {
    true
}

/// Session observability configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ConfigDoc)]
#[config_doc(section = "observability")]
pub struct ObservabilityConfig {
    /// Trace detail level.
    #[serde(default)]
    pub level: ObservabilityLevel,
    /// Persist full provider-neutral model requests as trace blobs.
    #[serde(default)]
    pub persist_model_requests: bool,
    /// Persist tool arguments and outputs as trace blobs.
    #[serde(default = "default_true")]
    pub persist_tool_io: bool,
    /// Maximum bytes to keep for a single trace blob.
    #[serde(default = "default_max_trace_blob_bytes")]
    pub max_blob_bytes: usize,
}

impl Default for ObservabilityConfig {
    fn default() -> Self {
        Self {
            level: ObservabilityLevel::Standard,
            persist_model_requests: false,
            persist_tool_io: true,
            max_blob_bytes: default_max_trace_blob_bytes(),
        }
    }
}

impl ObservabilityConfig {
    /// Return true when diagnostic trace events should be persisted.
    #[must_use]
    pub const fn enabled(&self) -> bool {
        !matches!(self.level, ObservabilityLevel::Off)
    }

    /// Return true when debug-level details should be persisted.
    #[must_use]
    pub const fn debug_enabled(&self) -> bool {
        matches!(
            self.level,
            ObservabilityLevel::Debug | ObservabilityLevel::Raw
        )
    }
}

/// Session observability detail level.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, ConfigDocEnum)]
#[serde(rename_all = "snake_case")]
pub enum ObservabilityLevel {
    Off,
    #[default]
    Standard,
    Debug,
    Raw,
}

const fn default_max_trace_blob_bytes() -> usize {
    10 * 1024 * 1024
}

const fn default_metrics_segment_max_bytes() -> u64 {
    8 * 1024 * 1024
}

const fn default_metrics_total_max_bytes() -> u64 {
    128 * 1024 * 1024
}

const fn default_metrics_recent_read_max_bytes() -> u64 {
    16 * 1024 * 1024
}

const fn default_metrics_max_recent_events() -> usize {
    10_000
}

/// Runtime metrics configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ConfigDoc)]
#[config_doc(section = "metrics")]
pub struct MetricsConfig {
    /// Collect bounded startup phase reports separately from the runtime metrics timeline.
    #[serde(default)]
    pub startup_reports: bool,
    /// Whether runtime metrics collection is enabled.
    #[serde(default)]
    pub enabled: bool,
    /// Whether metric timeline events are persisted to segmented JSONL files.
    #[serde(default)]
    pub persist_events: bool,
    /// Maximum bytes per metrics event segment before rotation.
    #[serde(default = "default_metrics_segment_max_bytes")]
    pub segment_max_bytes: u64,
    /// Maximum total bytes retained across metrics event segments.
    #[serde(default = "default_metrics_total_max_bytes")]
    pub total_max_bytes: u64,
    /// Maximum bytes read while building recent metrics reports.
    #[serde(default = "default_metrics_recent_read_max_bytes")]
    pub recent_read_max_bytes: u64,
    /// Maximum recent metric events returned in reports.
    #[serde(default = "default_metrics_max_recent_events")]
    pub max_recent_events: usize,
}

impl Default for MetricsConfig {
    fn default() -> Self {
        Self {
            startup_reports: false,
            enabled: false,
            persist_events: false,
            segment_max_bytes: default_metrics_segment_max_bytes(),
            total_max_bytes: default_metrics_total_max_bytes(),
            recent_read_max_bytes: default_metrics_recent_read_max_bytes(),
            max_recent_events: default_metrics_max_recent_events(),
        }
    }
}

#[cfg(test)]
mod startup_config_tests {
    #[test]
    fn startup_reports_are_explicit_and_round_trip() {
        let default: super::MetricsConfig = toml::from_str("").unwrap();
        assert!(!default.startup_reports);
        let enabled: super::MetricsConfig = toml::from_str("startup_reports = true").unwrap();
        assert!(enabled.startup_reports);
        assert!(!enabled.enabled);
        let serialized = toml::to_string(&enabled).unwrap();
        assert_eq!(
            toml::from_str::<super::MetricsConfig>(&serialized).unwrap(),
            enabled
        );
    }
}

/// Session import configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ConfigDoc)]
#[config_doc(section = "session_import")]
pub struct SessionImportConfig {
    /// Whether session import plugins are enabled.
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Intended to discover import sources when the server starts. Currently has no effect.
    #[serde(default = "default_true")]
    pub auto_discover_on_startup: bool,
    /// Whether already-imported external sessions are hidden from import candidates.
    #[serde(default = "default_true")]
    pub hide_already_imported: bool,
    /// PI session import configuration.
    #[config_doc(nested)]
    #[serde(default)]
    pub pi: PiSessionImportConfig,
    /// `OpenCode` session import configuration.
    #[config_doc(nested)]
    #[serde(default)]
    pub opencode: OpenCodeSessionImportConfig,
    /// Default-on `ChatGPT` history synchronization policy.
    #[config_doc(nested)]
    #[serde(default)]
    pub chatgpt: ChatGptSessionImportConfig,
}

impl Default for SessionImportConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            auto_discover_on_startup: true,
            hide_already_imported: true,
            pi: PiSessionImportConfig::default(),
            opencode: OpenCodeSessionImportConfig::default(),
            chatgpt: ChatGptSessionImportConfig::default(),
        }
    }
}

impl SessionImportConfig {
    /// Whether a compatible profile is authorized by configuration to synchronize history.
    ///
    /// Callers must additionally verify provider compatibility and remote ownership. This
    /// policy does not authorize arbitrary profiles, resolve credentials, or perform I/O.
    /// Manual synchronization uses the same exclusion policy. Disabling never requests deletion
    /// of existing imports.
    #[must_use]
    pub fn chatgpt_sync_enabled(&self, profile: &str) -> bool {
        self.enabled
            && self.chatgpt.enabled
            && self
                .chatgpt
                .profiles
                .get(profile)
                .is_none_or(|policy| policy.enabled)
    }
}

/// Controls automatic import of history using compatible subscription auth profiles.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ConfigDoc)]
#[config_doc(section = "chatgpt")]
#[serde(default, deny_unknown_fields)]
pub struct ChatGptSessionImportConfig {
    /// Import and periodically synchronize `ChatGPT` conversations by default.
    /// Set false to stop retrieval for every profile without deleting imported history.
    pub enabled: bool,
    /// Exact auth-profile overrides. Unlisted compatible profiles, including newly added
    /// profiles, inherit enabled synchronization. No model auth-pool fallback is implied.
    pub profiles: BTreeMap<String, ChatGptSessionImportProfileConfig>,
}

impl Default for ChatGptSessionImportConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            profiles: BTreeMap::new(),
        }
    }
}

/// Per-auth-profile history synchronization exclusion.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ConfigDoc)]
#[config_doc(section = "chatgpt_profile")]
#[serde(default, deny_unknown_fields)]
pub struct ChatGptSessionImportProfileConfig {
    /// Whether this profile participates. Global import disables always take precedence.
    pub enabled: bool,
}

impl Default for ChatGptSessionImportProfileConfig {
    fn default() -> Self {
        Self { enabled: true }
    }
}

#[cfg(test)]
mod chatgpt_import_policy_tests {
    use super::SessionImportConfig;

    #[test]
    fn default_on_includes_new_profiles_and_round_trips() {
        let policy: SessionImportConfig = toml::from_str("").unwrap();
        assert_eq!(policy, SessionImportConfig::default());
        for profile in ["openai", "openai-2", "new-profile"] {
            assert!(policy.chatgpt_sync_enabled(profile));
        }
        assert_eq!(
            toml::from_str::<SessionImportConfig>(&toml::to_string(&policy).unwrap()).unwrap(),
            policy
        );
    }

    #[test]
    fn exclusions_are_exact_and_global_disables_win() {
        let mut policy: SessionImportConfig = toml::from_str(
            "[chatgpt.profiles.openai-2]\nenabled = false\n[chatgpt.profiles.openai]\nenabled = true"
        ).unwrap();
        assert!(policy.chatgpt_sync_enabled("openai"));
        assert!(!policy.chatgpt_sync_enabled("openai-2"));
        assert!(policy.chatgpt_sync_enabled("openai-20"));
        policy.chatgpt.enabled = false;
        assert!(!policy.chatgpt_sync_enabled("openai"));
        policy.chatgpt.enabled = true;
        policy.enabled = false;
        assert!(!policy.chatgpt_sync_enabled("openai"));
    }

    #[test]
    fn discovery_timing_is_not_an_authorization_override() {
        let policy: SessionImportConfig =
            toml::from_str("auto_discover_on_startup = false").unwrap();
        assert!(policy.chatgpt_sync_enabled("openai"));
    }

    #[test]
    fn invalid_privacy_settings_fail_instead_of_silently_enabling() {
        for input in [
            "[chatgpt]\nenabeld = false",
            "[chatgpt]\nenabled = 'false'",
            "[chatgpt.profiles.openai]\nenabeld = false",
        ] {
            assert!(toml::from_str::<SessionImportConfig>(input).is_err());
        }
    }
}

/// Global derived session-search configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ConfigDoc)]
#[config_doc(section = "session_search")]
pub struct SessionSearchConfig {
    /// Whether optional derived session-search discovery, querying, and ingestion are enabled.
    /// Canonical session investigation remains available when disabled.
    #[serde(default = "default_true")]
    pub enabled: bool,
}

impl Default for SessionSearchConfig {
    fn default() -> Self {
        Self { enabled: true }
    }
}

/// Declarative lossless session-storage policy.
///
/// Automatic maintenance uses this policy after verifying storage tracking readiness.
/// Disabling scheduling must never disable decoding
/// existing compressed storage. Days are fixed 24-hour durations, not calendar boundaries.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ConfigDoc)]
#[config_doc(section = "session_storage")]
#[serde(default, deny_unknown_fields)]
pub struct SessionStorageConfig {
    /// Allow automatic lossless storage transitions once the maintenance implementation is ready.
    /// Does not disable access tracking or decoding existing compressed data.
    pub enabled: bool,
    /// Inactivity before light compression; must be positive and less than `deep_after_days`.
    pub light_after_days: u32,
    /// Inactivity before deep compression; must exceed `light_after_days`.
    pub deep_after_days: u32,
    /// Seconds between bounded automatic candidate passes; must be positive.
    pub maintenance_interval_secs: u32,
    /// Cooperative time allowance per artifact conversion, in seconds; must be positive.
    /// Expiry cancels between codec chunks and waits for completion before releasing ownership.
    pub artifact_timeout_secs: u32,
    /// Minimum additional file-byte saving required before publishing a replacement.
    pub minimum_saved_bytes: u64,
}

impl Default for SessionStorageConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            light_after_days: 5,
            deep_after_days: 30,
            maintenance_interval_secs: 60,
            artifact_timeout_secs: 30,
            minimum_saved_bytes: 4096,
        }
    }
}

/// Durable state location configuration.
///
/// Declares where Bcode keeps durable state. Exactly one location is the primary
/// write location; additional named profiles may be listed as readable locations
/// for aggregated session discovery. Selection precedence is documented on
/// [`resolve_state_location_set_with_environment`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, ConfigDoc)]
#[config_doc(section = "state")]
#[serde(default)]
pub struct StateConfig {
    /// Absolute primary state root. When unset, the XDG-derived default applies.
    pub root: Option<PathBuf>,
    /// Absolute canonical session store root, used when the primary state root is `root` or the
    /// XDG-derived default. When unset, `<root>/sessions` applies.
    pub sessions_root: Option<PathBuf>,
    /// Named state locations keyed by profile name.
    #[config_doc(nested, map_key = "<profile>")]
    pub profile: BTreeMap<String, StateProfileConfig>,
    /// Profile name selected when no explicit CLI or environment selection is present.
    pub default_profile: Option<String>,
    /// Profile names whose sessions participate in aggregated discovery.
    ///
    /// Aggregated discovery never confers canonical authority: a session's mutations,
    /// ownership, and repair apply only to the location that owns its canonical storage.
    pub readable_profiles: Vec<String>,
}

/// One named durable state location.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, ConfigDoc)]
#[config_doc(section = "state_profile")]
#[serde(default)]
pub struct StateProfileConfig {
    /// Absolute state root for this profile.
    pub root: Option<PathBuf>,
    /// Absolute canonical session store root for this profile.
    pub sessions_root: Option<PathBuf>,
}

/// Client connection configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ConfigDoc)]
#[config_doc(section = "client")]
pub struct ClientConfig {
    /// Maximum time to wait for a local client/daemon IPC request, in seconds.
    #[serde(default = "default_client_request_timeout_secs")]
    pub request_timeout_secs: u64,
}

impl Default for ClientConfig {
    fn default() -> Self {
        Self {
            request_timeout_secs: default_client_request_timeout_secs(),
        }
    }
}

const fn default_client_request_timeout_secs() -> u64 {
    15
}

/// Daemon lifecycle configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ConfigDoc)]
#[config_doc(section = "daemon")]
pub struct DaemonConfig {
    /// Shut down background daemon processes after they have been idle.
    #[serde(default = "default_true")]
    pub idle_shutdown: bool,
    /// Idle grace period in seconds before a background daemon exits.
    #[serde(default = "default_daemon_idle_shutdown_after_secs")]
    pub idle_shutdown_after_secs: u64,
}

impl Default for DaemonConfig {
    fn default() -> Self {
        Self {
            idle_shutdown: true,
            idle_shutdown_after_secs: default_daemon_idle_shutdown_after_secs(),
        }
    }
}

const fn default_daemon_idle_shutdown_after_secs() -> u64 {
    15 * 60
}

/// Pi session import configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ConfigDoc)]
#[config_doc(section = "pi")]
pub struct PiSessionImportConfig {
    /// Whether PI session import is enabled.
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Additional PI session roots to scan.
    #[serde(default)]
    pub paths: Vec<PathBuf>,
    /// Path selection mode for PI session import.
    #[serde(default)]
    pub path_mode: SessionImportPathMode,
}

impl Default for PiSessionImportConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            paths: Vec::new(),
            path_mode: SessionImportPathMode::DefaultsAndCustom,
        }
    }
}

/// `OpenCode` session import configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ConfigDoc)]
#[config_doc(section = "opencode")]
pub struct OpenCodeSessionImportConfig {
    /// Whether `OpenCode` session import is enabled.
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Additional `OpenCode` session roots to scan.
    #[serde(default)]
    pub paths: Vec<PathBuf>,
    /// Path selection mode for `OpenCode` session import.
    #[serde(default)]
    pub path_mode: SessionImportPathMode,
}

impl Default for OpenCodeSessionImportConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            paths: Vec::new(),
            path_mode: SessionImportPathMode::DefaultsAndCustom,
        }
    }
}

/// Path selection mode for a session import source.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, ConfigDocEnum)]
#[serde(rename_all = "snake_case")]
pub enum SessionImportPathMode {
    DefaultsOnly,
    CustomOnly,
    #[default]
    DefaultsAndCustom,
}

/// Worktree configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ConfigDoc)]
#[config_doc(section = "worktree")]
pub struct WorktreeConfig {
    /// Root directory for Bcode-created worktrees. Relative paths resolve from the repository's
    /// main worktree root.
    #[serde(default = "default_worktree_root")]
    pub root: PathBuf,
    /// Prefix used when deriving new branch names.
    #[serde(default = "default_worktree_branch_prefix")]
    pub branch_prefix: String,
    /// Default base ref strategy for new worktrees.
    #[serde(default)]
    pub base_ref: WorktreeBaseRefConfig,
    /// Automatic worktree setup configuration.
    #[config_doc(nested)]
    #[serde(default)]
    pub setup: WorktreeSetupConfig,
}

impl Default for WorktreeConfig {
    fn default() -> Self {
        Self {
            root: default_worktree_root(),
            branch_prefix: default_worktree_branch_prefix(),
            base_ref: WorktreeBaseRefConfig::default(),
            setup: WorktreeSetupConfig::default(),
        }
    }
}

/// Configured strategy for choosing the base ref for newly-created worktrees.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, ConfigDocEnum)]
#[serde(rename_all = "snake_case")]
pub enum WorktreeBaseRefConfig {
    /// Use context-sensitive defaults.
    #[default]
    Auto,
    /// Use the repository default branch when possible.
    DefaultBranch,
    /// Use the current checkout's `HEAD`.
    Head,
}

/// Automatic worktree setup configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ConfigDoc)]
#[config_doc(section = "setup")]
pub struct WorktreeSetupConfig {
    /// Whether setup should run automatically after creating a worktree.
    #[serde(default = "default_worktree_setup_enabled")]
    pub enabled: bool,
    /// Profile of the repository's worktree setup configuration to apply. When omitted, every
    /// discovered configuration applies.
    #[serde(default)]
    pub profile: Option<String>,
    /// Whether Bcode-created worktrees should automatically trust detected `.envrc` files.
    #[serde(default)]
    pub direnv_allow: bool,
}

impl Default for WorktreeSetupConfig {
    fn default() -> Self {
        Self {
            enabled: default_worktree_setup_enabled(),
            profile: None,
            direnv_allow: false,
        }
    }
}

fn default_worktree_root() -> PathBuf {
    PathBuf::from(".bcode").join("worktrees")
}

fn default_worktree_branch_prefix() -> String {
    "bcode/".to_string()
}

const fn default_worktree_setup_enabled() -> bool {
    true
}

/// Renderer-neutral presentation configuration.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, ConfigDoc)]
#[config_doc(section = "presentation")]
pub struct PresentationConfig {
    /// Live text stream presentation configuration.
    #[config_doc(nested)]
    #[serde(default)]
    pub streaming: PresentationStreamingConfig,
    /// Renderer-neutral command completion matching and ordering.
    #[config_doc(nested)]
    #[serde(default)]
    pub completion: CompletionConfig,
    /// Structural presentation rules (`[[presentation.rules]]`): disclosure,
    /// detail, preview budgets, part visibility, and grouping. Applied after
    /// theme rules. Presentation only; never affects execution.
    #[config_doc(value_type = "array")]
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rules: Vec<bcode_presentation_policy_models::PresentationRule>,
}

/// Command completion matching and ordering preferences.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, ConfigDoc)]
#[config_doc(section = "completion")]
pub struct CompletionConfig {
    /// Matching algorithm used for command names and descriptions.
    #[serde(default)]
    pub match_mode: CompletionMatchMode,
    /// Ordering when the search query is empty.
    #[serde(default)]
    pub sort_order: CompletionSortOrder,
    /// Ordering for nonempty searches; relevance prioritizes command names.
    #[serde(default)]
    pub filtered_sort_order: CompletionFilteredSortOrder,
}

/// Supported completion matching algorithms.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, ConfigDocEnum)]
#[serde(rename_all = "snake_case")]
pub enum CompletionMatchMode {
    /// Match ordered subsequences, ranking contiguous and boundary matches higher.
    #[default]
    Fuzzy,
    /// Match only prefixes.
    Prefix,
    /// Match contiguous substrings.
    Substring,
}

/// Ordering for an empty completion query.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, ConfigDocEnum)]
#[serde(rename_all = "snake_case")]
pub enum CompletionSortOrder {
    /// Order by normalized command name, independent of discovery source.
    #[default]
    Alphabetical,
}

/// Ordering for a nonempty completion query.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, ConfigDocEnum)]
#[serde(rename_all = "snake_case")]
pub enum CompletionFilteredSortOrder {
    /// Rank command-name matches before description-only matches.
    #[default]
    Relevance,
    /// Order matching commands alphabetically.
    Alphabetical,
    /// Use the configured empty-query order.
    Inherit,
}

/// Renderer-neutral presentation of content that is still arriving: what each kind shows while
/// it streams, and live text smoothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ConfigDoc)]
#[config_doc(section = "streaming")]
pub struct PresentationStreamingConfig {
    /// What streaming content shows while it arrives: `render` (progressively), `source` (the
    /// unformatted source) or `hidden` (a one-line progress note). Kinds may override it.
    #[serde(default)]
    pub live: StreamingLiveModeConfig,
    /// Smooth accepted live text into progressive visible prefixes (`enabled` is accepted as
    /// an alias). Kinds may override it.
    #[serde(default = "default_streaming_presentation_smooth", alias = "enabled")]
    pub smooth: bool,
    /// Curve used to shape catch-up when the accepted-text backlog exceeds the nominal rate.
    #[serde(default)]
    pub curve: StreamingInterpolationCurveConfig,
    /// Nominal number of grapheme clusters exposed per second, at most 10,000.
    #[serde(default = "default_streaming_presentation_graphemes_per_second")]
    pub graphemes_per_second: u32,
    /// Maximum age of the accepted-text presentation backlog in milliseconds, at most 1,000.
    #[serde(default = "default_streaming_presentation_max_lag_ms")]
    pub max_lag_ms: u64,
    /// Assistant reply text.
    #[config_doc(nested)]
    #[serde(default)]
    pub markdown: StreamingTextKindConfig,
    /// Reasoning (thinking) text.
    #[config_doc(nested)]
    #[serde(default)]
    pub reasoning: StreamingTextKindConfig,
    /// Pages: `page` fences (smoothed with assistant text), page tool arguments and the review
    /// guide panel.
    #[config_doc(nested)]
    #[serde(default)]
    pub pages: StreamingPagesConfig,
    /// Live previews built from streaming tool arguments (never smoothed).
    #[config_doc(nested)]
    #[serde(default)]
    pub tool_previews: StreamingToolPreviewsConfig,
}

impl PresentationStreamingConfig {
    /// Convert configuration into the bounded renderer-neutral policy.
    #[must_use]
    pub const fn policy(self) -> bcode_session_view_models::StreamingPresentationPolicy {
        bcode_session_view_models::StreamingPresentationPolicy {
            enabled: self.smooth,
            curve: self.curve.policy(),
            graphemes_per_second: self.graphemes_per_second,
            max_lag_ms: self.max_lag_ms,
            live: self.live.policy(),
            markdown: bcode_session_view_models::StreamingKindSettings {
                live: self.markdown.live.policy(),
                smooth: self.markdown.smooth.policy(),
            },
            reasoning: bcode_session_view_models::StreamingKindSettings {
                live: self.reasoning.live.policy(),
                smooth: self.reasoning.smooth.policy(),
            },
            pages: bcode_session_view_models::StreamingKindSettings {
                live: self.pages.live.policy(),
                smooth: None,
            },
            tool_previews: bcode_session_view_models::StreamingKindSettings {
                live: self.tool_previews.live.policy(),
                smooth: None,
            },
            page_interval_ms: self.pages.interval_ms,
        }
        .normalized()
    }

    /// The live mode configured for one kind (`inherit` when it follows the global mode).
    #[must_use]
    pub const fn kind_live(
        &self,
        kind: bcode_session_view_models::StreamingKind,
    ) -> StreamingKindLiveConfig {
        match kind {
            bcode_session_view_models::StreamingKind::Markdown => self.markdown.live,
            bcode_session_view_models::StreamingKind::Reasoning => self.reasoning.live,
            bcode_session_view_models::StreamingKind::Pages => self.pages.live,
            bcode_session_view_models::StreamingKind::ToolPreviews => self.tool_previews.live,
        }
    }

    /// Set the live mode of one kind.
    pub const fn set_kind_live(
        &mut self,
        kind: bcode_session_view_models::StreamingKind,
        live: StreamingKindLiveConfig,
    ) {
        match kind {
            bcode_session_view_models::StreamingKind::Markdown => self.markdown.live = live,
            bcode_session_view_models::StreamingKind::Reasoning => self.reasoning.live = live,
            bcode_session_view_models::StreamingKind::Pages => self.pages.live = live,
            bcode_session_view_models::StreamingKind::ToolPreviews => {
                self.tool_previews.live = live;
            }
        }
    }

    /// The smoothing configured for one kind; `None` for kinds without their own smoothing.
    #[must_use]
    pub const fn kind_smooth(
        &self,
        kind: bcode_session_view_models::StreamingKind,
    ) -> Option<StreamingKindSmoothConfig> {
        match kind {
            bcode_session_view_models::StreamingKind::Markdown => Some(self.markdown.smooth),
            bcode_session_view_models::StreamingKind::Reasoning => Some(self.reasoning.smooth),
            bcode_session_view_models::StreamingKind::Pages
            | bcode_session_view_models::StreamingKind::ToolPreviews => None,
        }
    }

    /// Set the smoothing of one kind; kinds without their own smoothing ignore it.
    pub const fn set_kind_smooth(
        &mut self,
        kind: bcode_session_view_models::StreamingKind,
        smooth: StreamingKindSmoothConfig,
    ) {
        match kind {
            bcode_session_view_models::StreamingKind::Markdown => self.markdown.smooth = smooth,
            bcode_session_view_models::StreamingKind::Reasoning => self.reasoning.smooth = smooth,
            bcode_session_view_models::StreamingKind::Pages
            | bcode_session_view_models::StreamingKind::ToolPreviews => {}
        }
    }
}

impl Default for PresentationStreamingConfig {
    fn default() -> Self {
        Self {
            live: StreamingLiveModeConfig::default(),
            smooth: default_streaming_presentation_smooth(),
            curve: StreamingInterpolationCurveConfig::default(),
            graphemes_per_second: default_streaming_presentation_graphemes_per_second(),
            max_lag_ms: default_streaming_presentation_max_lag_ms(),
            markdown: StreamingTextKindConfig::default(),
            reasoning: StreamingTextKindConfig::default(),
            pages: StreamingPagesConfig::default(),
            tool_previews: StreamingToolPreviewsConfig::default(),
        }
    }
}

const fn default_streaming_presentation_smooth() -> bool {
    true
}

const fn default_streaming_presentation_graphemes_per_second() -> u32 {
    bcode_session_view_models::StreamingPresentationPolicy::DEFAULT_GRAPHEMES_PER_SECOND
}

const fn default_streaming_presentation_max_lag_ms() -> u64 {
    bcode_session_view_models::StreamingPresentationPolicy::DEFAULT_MAX_LAG_MS
}

const fn default_streaming_page_interval_ms() -> u64 {
    bcode_session_view_models::StreamingPresentationPolicy::DEFAULT_PAGE_INTERVAL_MS
}

/// Streaming presentation of a text kind (assistant replies or reasoning).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, ConfigDoc)]
#[config_doc(section = "streaming_text")]
pub struct StreamingTextKindConfig {
    /// What the text shows while it streams: `inherit`, `render`, `source` or `hidden`.
    #[serde(default)]
    pub live: StreamingKindLiveConfig,
    /// Whether the text is smoothed: `inherit`, `true` or `false`.
    #[config_doc(value_type = "bool or string", values("inherit", "true", "false"))]
    #[serde(default)]
    pub smooth: StreamingKindSmoothConfig,
}

/// Streaming presentation of pages.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ConfigDoc)]
#[config_doc(section = "streaming_pages")]
pub struct StreamingPagesConfig {
    /// What a page shows while it is written: `inherit`, `render`, `source` or `hidden`.
    #[serde(default)]
    pub live: StreamingKindLiveConfig,
    /// Minimum time between layouts of a streaming page, in milliseconds, at most 5,000.
    #[serde(default = "default_streaming_page_interval_ms")]
    pub interval_ms: u64,
}

impl Default for StreamingPagesConfig {
    fn default() -> Self {
        Self {
            live: StreamingKindLiveConfig::default(),
            interval_ms: default_streaming_page_interval_ms(),
        }
    }
}

/// Streaming presentation of tool argument previews.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, ConfigDoc)]
#[config_doc(section = "streaming_tool_previews")]
pub struct StreamingToolPreviewsConfig {
    /// What a tool preview shows while its arguments stream: `inherit`, `render`, `source` or
    /// `hidden`.
    #[serde(default)]
    pub live: StreamingKindLiveConfig,
}

/// What streaming content shows while it arrives.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, ConfigDocEnum)]
#[serde(rename_all = "snake_case")]
pub enum StreamingLiveModeConfig {
    /// Render progressively, as the completed content renders.
    #[default]
    Render,
    /// Show the unformatted source as it arrives.
    Source,
    /// Show a one-line progress note until the content completes.
    Hidden,
}

impl StreamingLiveModeConfig {
    /// The renderer-neutral mode.
    #[must_use]
    pub const fn policy(self) -> bcode_session_view_models::StreamingLiveMode {
        match self {
            Self::Render => bcode_session_view_models::StreamingLiveMode::Render,
            Self::Source => bcode_session_view_models::StreamingLiveMode::Source,
            Self::Hidden => bcode_session_view_models::StreamingLiveMode::Hidden,
        }
    }

    /// The configuration value of a renderer-neutral mode.
    #[must_use]
    pub const fn from_policy(mode: bcode_session_view_models::StreamingLiveMode) -> Self {
        match mode {
            bcode_session_view_models::StreamingLiveMode::Render => Self::Render,
            bcode_session_view_models::StreamingLiveMode::Source => Self::Source,
            bcode_session_view_models::StreamingLiveMode::Hidden => Self::Hidden,
        }
    }

    /// The TOML value, without quotes.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Render => "render",
            Self::Source => "source",
            Self::Hidden => "hidden",
        }
    }
}

/// What one streaming kind shows while it arrives, or `inherit` for the global mode.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, ConfigDocEnum)]
#[serde(rename_all = "snake_case")]
pub enum StreamingKindLiveConfig {
    /// Use `[presentation.streaming] live`.
    #[default]
    Inherit,
    /// Render progressively, as the completed content renders.
    Render,
    /// Show the unformatted source as it arrives.
    Source,
    /// Show a one-line progress note until the content completes.
    Hidden,
}

impl StreamingKindLiveConfig {
    /// The renderer-neutral mode; `None` inherits.
    #[must_use]
    pub const fn policy(self) -> Option<bcode_session_view_models::StreamingLiveMode> {
        match self {
            Self::Inherit => None,
            Self::Render => Some(bcode_session_view_models::StreamingLiveMode::Render),
            Self::Source => Some(bcode_session_view_models::StreamingLiveMode::Source),
            Self::Hidden => Some(bcode_session_view_models::StreamingLiveMode::Hidden),
        }
    }

    /// The TOML value, without quotes.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Inherit => "inherit",
            Self::Render => "render",
            Self::Source => "source",
            Self::Hidden => "hidden",
        }
    }
}

/// Whether one streaming text kind is smoothed: `inherit`, `true` or `false`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum StreamingKindSmoothConfig {
    /// Use `[presentation.streaming] smooth`.
    #[default]
    Inherit,
    /// Smooth this kind.
    On,
    /// Show this kind's text as it arrives.
    Off,
}

impl StreamingKindSmoothConfig {
    /// The renderer-neutral switch; `None` inherits.
    #[must_use]
    pub const fn policy(self) -> Option<bool> {
        match self {
            Self::Inherit => None,
            Self::On => Some(true),
            Self::Off => Some(false),
        }
    }

    /// The TOML value, with quotes around `inherit`.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Inherit => "\"inherit\"",
            Self::On => "true",
            Self::Off => "false",
        }
    }
}

impl Serialize for StreamingKindSmoothConfig {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Inherit => serializer.serialize_str("inherit"),
            Self::On => serializer.serialize_bool(true),
            Self::Off => serializer.serialize_bool(false),
        }
    }
}

impl<'de> Deserialize<'de> for StreamingKindSmoothConfig {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;
        impl serde::de::Visitor<'_> for Visitor {
            type Value = StreamingKindSmoothConfig;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("`inherit`, `true` or `false`")
            }

            fn visit_bool<E: serde::de::Error>(self, value: bool) -> Result<Self::Value, E> {
                Ok(if value {
                    StreamingKindSmoothConfig::On
                } else {
                    StreamingKindSmoothConfig::Off
                })
            }

            fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<Self::Value, E> {
                match value {
                    "inherit" => Ok(StreamingKindSmoothConfig::Inherit),
                    "true" => Ok(StreamingKindSmoothConfig::On),
                    "false" => Ok(StreamingKindSmoothConfig::Off),
                    other => Err(E::invalid_value(serde::de::Unexpected::Str(other), &self)),
                }
            }
        }
        deserializer.deserialize_any(Visitor)
    }
}

/// Easing curve for renderer-neutral live text presentation.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, ConfigDocEnum)]
#[serde(rename_all = "snake_case")]
pub enum StreamingInterpolationCurveConfig {
    /// Constant-rate progression.
    #[default]
    Linear,
    /// Slow start followed by acceleration.
    EaseIn,
    /// Fast start followed by deceleration.
    EaseOut,
    /// Slow start and end around a faster midpoint.
    EaseInOut,
}

impl StreamingInterpolationCurveConfig {
    /// The renderer-neutral curve.
    #[must_use]
    pub const fn policy(self) -> bcode_session_view_models::StreamingInterpolationCurve {
        match self {
            Self::Linear => bcode_session_view_models::StreamingInterpolationCurve::Linear,
            Self::EaseIn => bcode_session_view_models::StreamingInterpolationCurve::EaseIn,
            Self::EaseOut => bcode_session_view_models::StreamingInterpolationCurve::EaseOut,
            Self::EaseInOut => bcode_session_view_models::StreamingInterpolationCurve::EaseInOut,
        }
    }

    /// The configuration value of a renderer-neutral curve.
    #[must_use]
    pub const fn from_policy(
        curve: bcode_session_view_models::StreamingInterpolationCurve,
    ) -> Self {
        match curve {
            bcode_session_view_models::StreamingInterpolationCurve::Linear => Self::Linear,
            bcode_session_view_models::StreamingInterpolationCurve::EaseIn => Self::EaseIn,
            bcode_session_view_models::StreamingInterpolationCurve::EaseOut => Self::EaseOut,
            bcode_session_view_models::StreamingInterpolationCurve::EaseInOut => Self::EaseInOut,
        }
    }
}

/// Host-independent application resurrection participation.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, ConfigDoc)]
#[config_doc(section = "session_resurrection")]
pub struct SessionResurrectionConfig {
    /// Auto-detect a compatible host, explicitly enable, or disable participation.
    #[serde(default)]
    pub mode: SessionResurrectionMode,
    /// Optional local host endpoint used when integration is explicitly enabled.
    #[serde(default)]
    pub endpoint: Option<String>,
}

/// Whether to exchange session references with a resurrection host.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, ConfigDocEnum)]
#[serde(rename_all = "snake_case")]
pub enum SessionResurrectionMode {
    /// Participate only when the host advertises the supported protocol.
    #[default]
    Auto,
    /// Participate using the configured endpoint or host advertisement.
    Enabled,
    /// Ignore host advertisements and restoration offers.
    Disabled,
}

/// Terminal UI configuration.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, ConfigDoc)]
#[config_doc(section = "tui")]
pub struct TuiConfig {
    /// Host-independent session resurrection integration.
    #[config_doc(nested)]
    #[serde(default)]
    pub session_resurrection: SessionResurrectionConfig,
    /// Render scheduling configuration.
    #[config_doc(nested)]
    #[serde(default)]
    pub render: TuiRenderConfig,
    /// Scoped keybindings keyed by key stroke. Values are action IDs.
    #[config_doc(nested)]
    #[serde(default)]
    pub keybindings: TuiKeyBindingConfig,
    /// Diff viewer rendering configuration.
    #[config_doc(nested)]
    #[serde(default)]
    pub diff_viewer: TuiDiffViewerConfig,
    /// Interactive surface presentation configuration.
    #[config_doc(nested)]
    #[serde(default)]
    pub interactions: TuiInteractionConfig,
    /// Mouse interaction configuration.
    #[config_doc(nested)]
    #[serde(default)]
    pub mouse: TuiMouseConfig,
    /// Transcript selection copy and clearing configuration.
    #[config_doc(nested)]
    #[serde(default)]
    pub selection: TuiSelectionConfig,
    /// Rich Markdown image and diagram presentation configuration.
    #[config_doc(nested)]
    #[serde(default)]
    pub markdown: TuiMarkdownConfig,
    /// Visual adapter selection and fallback configuration.
    #[config_doc(nested)]
    #[serde(default)]
    pub visual_adapters: TuiVisualAdapterConfig,
    /// Provider-exposed reasoning / thinking display configuration.
    #[config_doc(nested)]
    #[serde(default)]
    pub thinking: TuiThinkingConfig,
    /// Theme rendering configuration.
    #[config_doc(nested)]
    #[serde(default)]
    pub theme: TuiThemeConfig,
    /// Terminal color depth: `auto` follows terminal detection.
    #[serde(default)]
    pub color_depth: TuiColorDepth,
    /// Make every animation instant or still: activity spinners, focus sweeps,
    /// accent transitions, transcript scroll animations, and the latest-bar
    /// glow. Overrides the theme's motion level and explicit accent settings.
    #[serde(default)]
    pub reduce_motion: bool,
    /// Transcript scrollbar: `off` (default), `overlay` (drawn over the last transcript column
    /// while the session does not fit the view) or `gutter` (a reserved column). The thumb
    /// shows the position within the whole session, estimated for history that is not loaded;
    /// pressing or dragging the track jumps there. Transcript regions narrower than two columns
    /// show no scrollbar.
    #[serde(default)]
    pub transcript_scrollbar: TuiTranscriptScrollbar,
}

/// Scrollbar of the transcript.
#[derive(
    Debug,
    Clone,
    Copy,
    Default,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    Serialize,
    Deserialize,
    ConfigDocEnum,
)]
#[serde(rename_all = "snake_case")]
pub enum TuiTranscriptScrollbar {
    /// No scrollbar.
    #[default]
    Off,
    /// Drawn over the last transcript column while the session does not fit the view.
    Overlay,
    /// Drawn in a reserved column, always shown.
    Gutter,
}

/// Terminal color depth policy.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, ConfigDocEnum)]
#[serde(rename_all = "snake_case")]
pub enum TuiColorDepth {
    /// Follow terminal capability detection (`NO_COLOR`, `COLORTERM`, `TERM`).
    #[default]
    Auto,
    /// Emit 24-bit colors unchanged.
    Truecolor,
    /// Reduce RGB colors to the 256-color palette.
    Ansi256,
    /// Reduce colors to the 16 ANSI colors.
    Ansi16,
    /// Emit no colors; modifiers only.
    None,
}

/// Terminal visual-adapter selection configuration.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, ConfigDoc)]
#[config_doc(section = "visual_adapters")]
pub struct TuiVisualAdapterConfig {
    /// Stable `<plugin-id>/<adapter-id>` references in descending preference order.
    #[serde(default)]
    pub preferred: Vec<String>,
    /// Stable `<plugin-id>/<adapter-id>` references that must not be selected.
    #[serde(default)]
    pub disabled: BTreeSet<String>,
}

impl TuiVisualAdapterConfig {
    /// Return compatible routes in configured preference order followed by manifest defaults.
    #[must_use]
    pub fn order_routes(
        &self,
        routes: Vec<bcode_plugin_models::PluginVisualAdapterRoute>,
    ) -> Vec<bcode_plugin_models::PluginVisualAdapterRoute> {
        let preferred = self
            .preferred
            .iter()
            .enumerate()
            .map(|(index, adapter)| (adapter.as_str(), index))
            .collect::<BTreeMap<_, _>>();
        let mut routes = routes
            .into_iter()
            .filter(|route| !self.disabled.contains(&route.adapter_reference()))
            .collect::<Vec<_>>();
        routes.sort_by_key(|route| {
            preferred
                .get(route.adapter_reference().as_str())
                .copied()
                .unwrap_or(usize::MAX)
        });
        routes
    }
}

/// Terminal render scheduling configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ConfigDoc)]
#[config_doc(section = "render")]
pub struct TuiRenderConfig {
    /// Maximum terminal draws per second, capped at 240. Zero disables cadence limiting.
    #[serde(default = "default_tui_render_max_fps")]
    pub max_fps: u16,
}

impl TuiRenderConfig {
    /// Return the frame interval, or `None` when cadence limiting is disabled.
    #[must_use]
    pub fn frame_interval(self) -> Option<std::time::Duration> {
        (self.max_fps != 0).then(|| {
            std::time::Duration::from_secs_f64(1.0 / f64::from(self.max_fps.clamp(1, 240)))
        })
    }
}

impl Default for TuiRenderConfig {
    fn default() -> Self {
        Self {
            max_fps: default_tui_render_max_fps(),
        }
    }
}

const fn default_tui_render_max_fps() -> u16 {
    60
}

/// Terminal interactive-surface presentation configuration.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, ConfigDoc)]
#[config_doc(section = "interactions")]
pub struct TuiInteractionConfig {
    /// Where the active interaction is rendered.
    #[serde(default)]
    pub placement: TuiInteractionPlacement,
    /// How keyboard focus behaves while an inline interaction is fully off-screen.
    #[serde(default)]
    pub offscreen_focus: TuiInteractionOffscreenFocus,
}

/// Active terminal interaction placement.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, ConfigDocEnum)]
#[serde(rename_all = "snake_case")]
pub enum TuiInteractionPlacement {
    /// Render the interaction at its semantic transcript position.
    #[default]
    Transcript,
    /// Pin the interaction above the composer while leaving transcript layout unchanged.
    Pinned,
}

/// Keyboard focus behavior for a fully hidden inline interaction.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, ConfigDocEnum)]
#[serde(rename_all = "snake_case")]
pub enum TuiInteractionOffscreenFocus {
    /// Keep routing interaction input while the user reads other transcript content.
    #[default]
    Retain,
    /// Suspend interaction input until the active interaction is restored into view.
    Suspend,
}

/// Terminal diff viewer rendering configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ConfigDoc)]
#[config_doc(section = "diff_viewer")]
pub struct TuiDiffViewerConfig {
    /// Responsive or fixed diff layout.
    #[serde(default)]
    pub layout: TuiDiffViewerLayout,
    /// Component width at which automatic layout becomes side-by-side.
    #[serde(default = "default_diff_viewer_breakpoint")]
    pub side_by_side_breakpoint: u16,
}

impl Default for TuiDiffViewerConfig {
    fn default() -> Self {
        Self {
            layout: TuiDiffViewerLayout::Auto,
            side_by_side_breakpoint: default_diff_viewer_breakpoint(),
        }
    }
}

const fn default_diff_viewer_breakpoint() -> u16 {
    120
}

/// Diff viewer layout selection.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, ConfigDocEnum)]
#[serde(rename_all = "snake_case")]
pub enum TuiDiffViewerLayout {
    /// Unified at narrow widths and side-by-side at wide widths.
    #[default]
    Auto,
    /// Always render a unified diff.
    Unified,
    /// Always render old and new content side-by-side.
    SideBySide,
}

/// Duration/easing curve for terminal UI accent color transitions.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, ConfigDocEnum)]
#[serde(rename_all = "snake_case")]
pub enum TuiAccentTransitionCurve {
    /// Constant-speed transition.
    Linear,
    /// Cubic slow-start transition.
    EaseIn,
    /// Cubic fast-start transition.
    #[default]
    EaseOut,
    /// Cubic slow-start and slow-end transition.
    EaseInOut,
}

/// Terminal UI theme rendering configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ConfigDoc)]
#[config_doc(section = "theme")]
pub struct TuiThemeConfig {
    /// Selected theme id or explicit configured theme name.
    #[serde(default = "default_tui_theme_name")]
    pub name: String,
    /// Ordered theme overlays applied after the selected base theme.
    #[serde(default)]
    pub overlays: Vec<String>,
    /// Profile (chrome, structure, and containers) applied over the selected
    /// palette before other overlays, for example `riced` or `bare`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    /// Light/dark variant selection behavior.
    #[serde(default)]
    pub variant: TuiThemeVariant,
    /// Additional authorized theme files or directories.
    #[serde(default)]
    pub paths: Vec<PathBuf>,
    /// Policy for applying agent-provided accent metadata.
    #[serde(default)]
    pub agent_accent: TuiAgentAccentPolicy,
    /// How accent color changes should be applied.
    #[serde(default)]
    pub accent_transition: TuiAccentTransitionMode,
    /// Duration of accent color transitions in milliseconds. Unset follows
    /// the theme's `motion` level (`none` instant, `subtle` 220, `full` 330);
    /// a value here wins over it. `tui.reduce_motion` always makes accent
    /// changes instant.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accent_transition_ms: Option<u64>,
    /// Easing curve used for accent color transitions.
    #[serde(default)]
    pub accent_transition_curve: TuiAccentTransitionCurve,
    /// Colors that paint terminal output (shell tool runs and other embedded terminal views):
    /// `theme` (default) uses the theme's sixteen ANSI colors when its palette declares them
    /// all; `terminal` always keeps the terminal's own ANSI colors.
    #[serde(default)]
    pub terminal_palette: TuiTerminalPalette,
    /// Contrast factor applied on top of the theme's exact colors, from 0.5 to 2.0: each
    /// adjusted color's lightness moves away from (above 1) or toward (below 1) the background
    /// it is painted on. `1.0` keeps the theme's colors exactly.
    #[config_doc(values(), value_type = "number")]
    #[serde(default)]
    pub contrast: bcode_tui_theme_models::ContrastFactor,
    /// Minimum WCAG contrast ratio (1 to 21) of every adjusted color against its background,
    /// reached by the smallest lightness change after `contrast`; `"off"` (default) sets none.
    #[config_doc(values(), value_type = "number | \"off\"")]
    #[serde(default)]
    pub minimum_contrast: bcode_tui_theme_models::MinimumContrast,
    /// Which colors `contrast` and `minimum_contrast` adjust, as a table of booleans that each
    /// default to `true`: `text` (text, state, accent, link, Markdown and border roles),
    /// `syntax` (code colors), `fills` (surfaces, selection, diff rows and state surfaces) and
    /// `ansi` (the theme's terminal colors).
    #[config_doc(values(), value_type = "table")]
    #[serde(default)]
    pub contrast_parts: bcode_tui_theme_models::ContrastParts,
    /// Vibrance applied on top of the theme's exact colors, from -1.0 to 1.0: colorful roles
    /// (syntax, accents, states, links, diff colors, tinted fills and the theme's ANSI colors)
    /// gain (above 0) or lose (below 0) chroma relative to the most the sRGB gamut allows at
    /// their lightness and hue; lightness and hue stay. `0.0` keeps the theme's colors exactly.
    #[config_doc(values(), value_type = "number")]
    #[serde(default)]
    pub vibrance: bcode_tui_theme_models::Vibrance,
    /// Richness, from 0.0 to 1.0: colorful roles move their lightness toward where their hue is
    /// most saturated (by at most 0.15 OKLCH lightness at 1.0), keeping their relative chroma,
    /// so pastel colors can become more saturated. `0.0` keeps the theme's colors exactly.
    #[config_doc(values(), value_type = "number")]
    #[serde(default)]
    pub richness: bcode_tui_theme_models::Richness,
    /// Background tint, from 0.0 to 2.0: scales the chroma of the canvas and neutral surfaces at
    /// the same lightness; `0.0` is neutral grey and `1.0` keeps the theme's colors exactly.
    #[config_doc(values(), value_type = "number")]
    #[serde(default)]
    pub background_tint: bcode_tui_theme_models::BackgroundTint,
    /// Which colors `vibrance` and `richness` change, as a table of booleans that each default
    /// to `true`: `syntax` (colorful code colors), `accents` (accent, state, link, heading and
    /// diff colors), `fills` (selection, diff rows and state surfaces, at half strength) and
    /// `ansi` (the theme's colored terminal colors).
    #[config_doc(values(), value_type = "table")]
    #[serde(default)]
    pub color_parts: bcode_tui_theme_models::ColorParts,
    /// Per-theme contrast and color values keyed by theme id, each with any of `contrast`,
    /// `minimum_contrast`, `contrast_parts`, `vibrance`, `richness`, `background_tint` and
    /// `color_parts`, replacing the global values for that theme.
    #[config_doc(
        map_key = "<theme-id>",
        values(),
        value_type = "table",
        value_description = "Any of contrast, minimum_contrast, contrast_parts, vibrance, richness, background_tint and color_parts for this theme."
    )]
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub overrides: BTreeMap<String, bcode_tui_theme_models::ContrastOverride>,
}

/// Colors that paint terminal output.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, ConfigDocEnum)]
#[serde(rename_all = "snake_case")]
pub enum TuiTerminalPalette {
    /// The theme's ANSI colors when its palette declares all sixteen, else the terminal's.
    #[default]
    Theme,
    /// Always the terminal's own ANSI colors.
    Terminal,
}

impl TuiThemeConfig {
    /// Overlays in application order: the profile first, then explicit overlays.
    #[must_use]
    pub fn effective_overlays(&self) -> Vec<String> {
        self.profile
            .iter()
            .filter(|profile| !profile.trim().is_empty())
            .chain(&self.overlays)
            .cloned()
            .collect()
    }

    /// The configured contrast values and per-theme overrides.
    #[must_use]
    pub fn contrast_preferences(&self) -> bcode_tui_theme_models::ContrastPreferences {
        bcode_tui_theme_models::ContrastPreferences {
            contrast: self.contrast,
            minimum_contrast: self.minimum_contrast,
            contrast_parts: self.contrast_parts,
            vibrance: self.vibrance,
            richness: self.richness,
            background_tint: self.background_tint,
            color_parts: self.color_parts,
            overrides: self.overrides.clone(),
        }
    }

    /// Return the user's explicit accent transition duration in milliseconds.
    ///
    /// `immediate` is an explicit `0`; `transition` yields
    /// `accent_transition_ms`, and `None` when it is unset, in which case the
    /// theme's motion level decides.
    #[must_use]
    pub const fn explicit_accent_transition_ms(&self) -> Option<u64> {
        if matches!(self.accent_transition, TuiAccentTransitionMode::Immediate) {
            Some(0)
        } else {
            self.accent_transition_ms
        }
    }
}

impl Default for TuiThemeConfig {
    fn default() -> Self {
        Self {
            name: default_tui_theme_name(),
            overlays: Vec::new(),
            profile: None,
            variant: TuiThemeVariant::Auto,
            paths: Vec::new(),
            agent_accent: TuiAgentAccentPolicy::AgentWithThemeFallback,
            accent_transition: TuiAccentTransitionMode::Transition,
            accent_transition_ms: None,
            accent_transition_curve: TuiAccentTransitionCurve::EaseOut,
            terminal_palette: TuiTerminalPalette::Theme,
            contrast: bcode_tui_theme_models::ContrastFactor::EXACT,
            minimum_contrast: bcode_tui_theme_models::MinimumContrast::OFF,
            contrast_parts: bcode_tui_theme_models::ContrastParts::ALL,
            vibrance: bcode_tui_theme_models::Vibrance::EXACT,
            richness: bcode_tui_theme_models::Richness::EXACT,
            background_tint: bcode_tui_theme_models::BackgroundTint::EXACT,
            color_parts: bcode_tui_theme_models::ColorParts::ALL,
            overrides: BTreeMap::new(),
        }
    }
}

fn default_tui_theme_name() -> String {
    "terminal-native".to_owned()
}

/// Terminal theme variant selection.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, ConfigDocEnum)]
#[serde(rename_all = "snake_case")]
pub enum TuiThemeVariant {
    /// Detect the terminal background and select the corresponding variant.
    #[default]
    Auto,
    /// Select the theme's dark variant.
    Dark,
    /// Select the theme's light variant.
    Light,
}

/// Policy for resolving an agent-provided accent against the selected theme.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, ConfigDocEnum)]
#[serde(rename_all = "snake_case")]
pub enum TuiAgentAccentPolicy {
    /// Ignore agent accent metadata and use only the selected theme.
    ThemeOnly,
    /// Prefer valid agent metadata and fall back to the selected theme accent.
    #[default]
    AgentWithThemeFallback,
}

/// Terminal UI accent color transition behavior.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, ConfigDocEnum)]
#[serde(rename_all = "snake_case")]
pub enum TuiAccentTransitionMode {
    /// Apply accent color changes immediately.
    Immediate,
    /// Animate accent color changes over `accent_transition_ms`, or the
    /// theme's motion level when that is unset.
    #[default]
    Transition,
}

/// Terminal UI configuration for provider-exposed reasoning / thinking.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ConfigDoc)]
#[config_doc(section = "thinking")]
pub struct TuiThinkingConfig {
    /// Whether provider-exposed reasoning should be shown in the TUI.
    #[serde(default)]
    pub show: bool,
    /// How provider-exposed reasoning should be rendered.
    #[serde(default)]
    pub mode: TuiThinkingMode,
}

impl Default for TuiThinkingConfig {
    fn default() -> Self {
        Self {
            show: true,
            mode: TuiThinkingMode::All,
        }
    }
}

impl TuiThinkingConfig {
    /// Configuration-layer presentation rules equivalent to this setting.
    ///
    /// Reasoning visibility is part of structural presentation: `show =
    /// false` is the rule `match = { kind = "reasoning" }, set = {
    /// disclosure = "hidden" }`, placed before `[[presentation.rules]]` so
    /// explicit rules can refine reasoning disclosure.
    #[must_use]
    pub fn presentation_rules(&self) -> Vec<bcode_presentation_policy_models::PresentationRule> {
        Self::visibility_rules(self.show)
    }

    /// Presentation rules for an effective reasoning visibility `show`
    /// (configured or toggled at runtime); empty when reasoning is shown.
    #[must_use]
    pub fn visibility_rules(show: bool) -> Vec<bcode_presentation_policy_models::PresentationRule> {
        use bcode_presentation_policy_models::{
            Disclosure, FactMatcher, OneOrMany, PresentationRule, PropertyPatch, UnitKind,
        };
        if show {
            return Vec::new();
        }
        vec![PresentationRule {
            matcher: FactMatcher {
                kind: OneOrMany(vec![UnitKind::Reasoning]),
                ..FactMatcher::default()
            },
            set: PropertyPatch {
                disclosure: Some(Disclosure::Hidden),
                ..PropertyPatch::default()
            },
        }]
    }
}

/// Tool default exposure mode.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, ConfigDocEnum)]
#[serde(rename_all = "kebab-case")]
pub enum ToolDefaultMode {
    /// Use active agent policy defaults.
    #[default]
    Agent,
    /// Expose no tools unless explicitly listed in `enabled`.
    None,
    /// Expose all loaded tools unless disabled.
    All,
}

/// Tool execution configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ConfigDoc)]
#[config_doc(section = "tools")]
pub struct ToolsConfig {
    /// Default tool exposure posture.
    #[serde(default)]
    pub default: ToolDefaultMode,
    /// Tool ids explicitly enabled in addition to default exposure, or as an allowlist when default is `none`.
    #[serde(default)]
    pub enabled: BTreeSet<String>,
    /// Tool ids disabled even if exposed by the default posture.
    #[serde(default)]
    pub disabled: BTreeSet<String>,
    /// Tool execution scheduling configuration.
    #[config_doc(nested)]
    #[serde(default)]
    pub execution: ToolExecutionConfig,
    /// Shell tool configuration.
    #[config_doc(nested)]
    #[serde(default)]
    pub shell: ShellToolConfig,
    /// Question/ask tool configuration.
    #[config_doc(nested)]
    #[serde(default)]
    pub question: QuestionToolConfig,
}

impl Default for ToolsConfig {
    fn default() -> Self {
        Self {
            default: ToolDefaultMode::Agent,
            enabled: BTreeSet::new(),
            disabled: BTreeSet::new(),
            execution: ToolExecutionConfig::default(),
            shell: ShellToolConfig::default(),
            question: QuestionToolConfig::default(),
        }
    }
}

const fn default_tool_execution_parallel() -> bool {
    true
}

const fn default_tool_preparation_timeout_ms() -> u64 {
    30_000
}

/// Tool invocation scheduler configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ConfigDoc)]
#[config_doc(section = "execution")]
pub struct ToolExecutionConfig {
    /// Whether approved tool calls from one provider batch may execute concurrently.
    #[serde(default = "default_tool_execution_parallel")]
    pub parallel: bool,
    /// Optional maximum number of approved same-batch tool calls executing concurrently.
    /// Omit this setting to allow the complete approved batch to overlap.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_concurrency: Option<std::num::NonZeroUsize>,
    /// Maximum duration of one side-effect-free preparation operation, in milliseconds. Zero is normalized to one.
    #[serde(default = "default_tool_preparation_timeout_ms")]
    pub preparation_timeout_ms: u64,
    /// Initial backoff for side-effect-free host preparation retries, in milliseconds.
    #[serde(default = "default_tool_host_retry_initial_delay_ms")]
    pub host_retry_initial_delay_ms: u64,
    /// Maximum host preparation retry delay, including jitter, in milliseconds.
    #[serde(default = "default_tool_host_retry_max_delay_ms")]
    pub host_retry_max_delay_ms: u64,
    /// Maximum host preparation retries. Omit for unlimited retries; zero disables retries.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_max_retries: Option<u64>,
}

const fn default_tool_host_retry_initial_delay_ms() -> u64 {
    250
}

const fn default_tool_host_retry_max_delay_ms() -> u64 {
    30_000
}

#[cfg(test)]
mod tool_host_retry_config_tests {
    use super::ToolExecutionConfig;

    #[test]
    fn old_execution_config_keeps_unlimited_host_retry_default() {
        let config: ToolExecutionConfig = toml::from_str("parallel = false").unwrap();
        assert!(!config.parallel);
        assert_eq!(config.host_max_retries, None);
        assert_eq!(config.host_retry_initial_delay_ms, 250);
        assert_eq!(config.host_retry_max_delay_ms, 30_000);
    }

    #[test]
    fn explicit_retry_limits_roundtrip() {
        for retries in [0, 3] {
            let config: ToolExecutionConfig = toml::from_str(&format!(
                "host_max_retries = {retries}\nhost_retry_initial_delay_ms = 4\nhost_retry_max_delay_ms = 50"
            )).unwrap();
            assert_eq!(config.host_max_retries, Some(retries));
            assert_eq!(
                toml::from_str::<ToolExecutionConfig>(&toml::to_string(&config).unwrap()).unwrap(),
                config
            );
        }
    }
}

impl ToolExecutionConfig {
    /// Convert configuration into the portable runtime execution options.
    #[must_use]
    pub fn runtime_options(&self) -> bcode_tool::ToolExecutionOptions {
        bcode_tool::ToolExecutionOptions {
            parallel: self.parallel,
            max_concurrency: self.max_concurrency,
            preparation_timeout_ms: std::num::NonZeroU64::new(self.preparation_timeout_ms)
                .unwrap_or(std::num::NonZeroU64::MIN),
        }
    }
}

impl Default for ToolExecutionConfig {
    fn default() -> Self {
        Self {
            parallel: default_tool_execution_parallel(),
            max_concurrency: None,
            preparation_timeout_ms: default_tool_preparation_timeout_ms(),
            host_retry_initial_delay_ms: default_tool_host_retry_initial_delay_ms(),
            host_retry_max_delay_ms: default_tool_host_retry_max_delay_ms(),
            host_max_retries: None,
        }
    }
}

/// Question/ask tool configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ConfigDoc)]
#[config_doc(section = "question")]
pub struct QuestionToolConfig {
    /// Currently has no effect; to disable the question tool, list `question` in
    /// `tools.disabled`.
    #[serde(default = "default_question_enabled")]
    pub enabled: bool,
    /// Intended prompt steering level, from 1 (rarely ask) to 10 (ask proactively). Currently
    /// has no effect.
    #[serde(default = "default_question_ask_aggressiveness")]
    pub ask_aggressiveness: u8,
}

impl Default for QuestionToolConfig {
    fn default() -> Self {
        Self {
            enabled: default_question_enabled(),
            ask_aggressiveness: default_question_ask_aggressiveness(),
        }
    }
}

const fn default_question_enabled() -> bool {
    true
}

const fn default_question_ask_aggressiveness() -> u8 {
    5
}

/// Shell tool configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ConfigDoc)]
#[config_doc(section = "shell")]
pub struct ShellToolConfig {
    /// Environment resolution configuration for shell commands.
    #[config_doc(nested)]
    #[serde(default)]
    pub env: ShellToolEnvConfig,
    /// Shell output handling configuration.
    #[config_doc(nested)]
    #[serde(default)]
    pub output: ShellToolOutputConfig,
    /// Intended limit of bytes retained per stdout/stderr stream. Currently has no effect.
    #[serde(default = "default_shell_max_output_bytes")]
    pub max_output_bytes: usize,
    /// Intended limit of bytes included inline in model-visible shell results. Currently has no
    /// effect; `model.tool_output.context_chars` can lower the built-in limit.
    #[serde(default = "default_shell_inline_output_bytes")]
    pub inline_output_bytes: usize,
    /// Environment variables removed from shell commands' environment, such as
    /// credentials the host process holds that commands should not see.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub remove_env: Vec<String>,
    /// Limits of background commands (`shell.run` with `background: true`).
    #[config_doc(nested)]
    #[serde(default)]
    pub background: ShellToolBackgroundConfig,
}

impl Default for ShellToolConfig {
    fn default() -> Self {
        Self {
            env: ShellToolEnvConfig::default(),
            output: ShellToolOutputConfig::default(),
            max_output_bytes: default_shell_max_output_bytes(),
            inline_output_bytes: default_shell_inline_output_bytes(),
            remove_env: Vec::new(),
            background: ShellToolBackgroundConfig::default(),
        }
    }
}

/// Limits of background shell commands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ConfigDoc)]
#[config_doc(section = "background")]
pub struct ShellToolBackgroundConfig {
    /// Most background commands one session runs at once.
    #[serde(default = "default_shell_background_max_jobs_per_session")]
    pub max_jobs_per_session: usize,
    /// Most background commands the daemon runs at once, across sessions.
    #[serde(default = "default_shell_background_max_jobs")]
    pub max_jobs: usize,
    /// Bytes of output kept in a background command's log; later output is discarded and a
    /// truncation note is written.
    #[serde(default = "default_shell_background_max_log_bytes")]
    pub max_log_bytes: u64,
}

impl Default for ShellToolBackgroundConfig {
    fn default() -> Self {
        Self {
            max_jobs_per_session: default_shell_background_max_jobs_per_session(),
            max_jobs: default_shell_background_max_jobs(),
            max_log_bytes: default_shell_background_max_log_bytes(),
        }
    }
}

const fn default_shell_background_max_jobs_per_session() -> usize {
    8
}

const fn default_shell_background_max_jobs() -> usize {
    32
}

const fn default_shell_background_max_log_bytes() -> u64 {
    64 * 1024 * 1024
}

const fn default_shell_max_output_bytes() -> usize {
    10 * 1024 * 1024
}

const fn default_shell_inline_output_bytes() -> usize {
    16 * 1024
}

/// Shell tool environment resolution configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ConfigDoc)]
#[config_doc(section = "env")]
pub struct ShellToolEnvConfig {
    /// Environment resolver mode.
    #[serde(default)]
    pub mode: ShellToolEnvMode,
    /// Fallback behavior when `auto` detects an environment manager but cannot apply it.
    #[serde(default)]
    pub auto_fallback: ShellToolEnvAutoFallback,
    /// Hide direnv startup output before the requested shell command begins.
    #[serde(default = "default_hide_direnv_prelude")]
    pub hide_direnv_prelude: bool,
}

impl Default for ShellToolEnvConfig {
    fn default() -> Self {
        Self {
            mode: ShellToolEnvMode::Auto,
            auto_fallback: ShellToolEnvAutoFallback::Inherit,
            hide_direnv_prelude: default_hide_direnv_prelude(),
        }
    }
}

const fn default_hide_direnv_prelude() -> bool {
    true
}

/// Shell tool output handling configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ConfigDoc)]
#[config_doc(section = "output")]
pub struct ShellToolOutputConfig {
    /// Whether shell commands are formatted for display in the terminal UI.
    #[serde(default = "default_shell_format_commands")]
    pub format_commands: bool,
    /// Renderer-neutral shell source presentation policy.
    #[config_doc(nested)]
    #[serde(default)]
    pub presentation: ShellOutputPresentationPolicy,
    /// Passive output prelude gates that suppress output before a marker appears.
    #[config_doc(skip)]
    #[serde(default)]
    pub prelude_gates: Vec<ShellToolPreludeGateConfig>,
}

impl Default for ShellToolOutputConfig {
    fn default() -> Self {
        Self {
            format_commands: default_shell_format_commands(),
            presentation: ShellOutputPresentationPolicy::default(),
            prelude_gates: Vec::new(),
        }
    }
}

impl ShellToolOutputConfig {
    /// Resolve presentation once using the existing per-invocation command-format override.
    /// The explicit presentation master remains an opt-out even when formatting is requested.
    #[must_use]
    pub fn resolve_presentation_policy(
        &self,
        format_commands: Option<bool>,
    ) -> ShellOutputPresentationPolicy {
        let mut policy = self.presentation.clone();
        policy.enabled &= format_commands.unwrap_or(self.format_commands);
        policy
    }
}

const fn default_shell_format_commands() -> bool {
    true
}

/// Passive shell output prelude gate configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShellToolPreludeGateConfig {
    /// Human-readable gate name.
    pub name: String,
    /// Marker that indicates real command output has begun.
    pub marker: String,
    /// Whether this gate is active.
    #[serde(default = "default_shell_prelude_gate_enabled")]
    pub enabled: bool,
    /// Output surfaces where the marker prelude should be hidden.
    #[serde(default = "default_shell_prelude_gate_hide_from")]
    pub hide_from: BTreeSet<ShellToolPreludeGateTarget>,
}

impl Default for ShellToolPreludeGateConfig {
    fn default() -> Self {
        Self {
            name: String::new(),
            marker: String::new(),
            enabled: default_shell_prelude_gate_enabled(),
            hide_from: default_shell_prelude_gate_hide_from(),
        }
    }
}

const fn default_shell_prelude_gate_enabled() -> bool {
    true
}

fn default_shell_prelude_gate_hide_from() -> BTreeSet<ShellToolPreludeGateTarget> {
    BTreeSet::from([
        ShellToolPreludeGateTarget::Live,
        ShellToolPreludeGateTarget::Replay,
        ShellToolPreludeGateTarget::Clean,
    ])
}

/// Shell output surface where a marker prelude can be hidden.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ShellToolPreludeGateTarget {
    /// Live streamed terminal output.
    Live,
    /// Final terminal replay output.
    Replay,
    /// Normalized model-oriented output.
    Clean,
}

/// Shell tool environment resolver mode.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, ConfigDocEnum)]
#[serde(rename_all = "snake_case")]
pub enum ShellToolEnvMode {
    /// Automatically detect project environment managers.
    #[default]
    Auto,
    /// Inherit the daemon process environment.
    Inherit,
    /// Use direnv when running shell commands.
    Direnv,
}

/// Shell tool auto environment fallback behavior.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, ConfigDocEnum)]
#[serde(rename_all = "snake_case")]
pub enum ShellToolEnvAutoFallback {
    /// Fail closed when the auto-detected direnv preflight cannot run successfully or the
    /// detected `.envrc` is blocked or denied by direnv.
    Error,
    /// Fail open to the daemon process environment on direnv preflight failure or a blocked
    /// or denied `.envrc` (default). A blocked file is never approved or loaded; the shell
    /// result reports that direnv was skipped. This does not retry commands or bypass
    /// direnv environment-loading failures of approved files.
    #[default]
    Inherit,
}

/// Terminal UI thinking display mode.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, ConfigDocEnum)]
#[serde(rename_all = "snake_case")]
pub enum TuiThinkingMode {
    /// Show every distinct readable reasoning representation exposed by the provider.
    #[default]
    All,
    /// Show provider reasoning summaries when available.
    Summary,
    /// Show raw provider reasoning when available.
    Raw,
}

/// Terminal Markdown rich-presentation configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ConfigDoc)]
#[config_doc(section = "markdown")]
pub struct TuiMarkdownConfig {
    /// Permit fetching classified HTTP(S) image sources for visible resident transcript items.
    #[serde(default)]
    pub network_images: bool,
    /// Draw Mermaid diagrams (natively, as terminal images) for visible resident transcript items.
    #[serde(default = "default_tui_markdown_mermaid")]
    pub mermaid: bool,
    /// How raw HTML embedded in Markdown is shown on every Bcode Markdown surface (chat
    /// transcript, review app, read pager): `render` (GitHub's sanitized subset, the default),
    /// `strip` (tags removed, text kept), or `raw` (HTML source as text).
    #[serde(default)]
    pub html: TuiMarkdownHtmlMode,
}

impl Default for TuiMarkdownConfig {
    fn default() -> Self {
        Self {
            network_images: false,
            mermaid: default_tui_markdown_mermaid(),
            html: TuiMarkdownHtmlMode::default(),
        }
    }
}

/// Presentation of raw HTML embedded in Markdown (`[tui.markdown] html`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, ConfigDocEnum)]
#[serde(rename_all = "snake_case")]
pub enum TuiMarkdownHtmlMode {
    /// Render the element subset GitHub keeps after sanitizing (formatting, links, images,
    /// tables, alignment, `<details>`); comments and scripts are removed.
    #[default]
    Render,
    /// Remove tags and keep their text; comments and scripts are removed.
    Strip,
    /// Show HTML source as text.
    Raw,
}

impl TuiMarkdownHtmlMode {
    /// The configuration spelling of this mode.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Render => "render",
            Self::Strip => "strip",
            Self::Raw => "raw",
        }
    }
}

const fn default_tui_markdown_mermaid() -> bool {
    true
}

/// Terminal UI transcript selection configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ConfigDoc)]
#[config_doc(section = "selection")]
pub struct TuiSelectionConfig {
    /// Copy valid, nonempty selected source text on transcript mouse drag release.
    /// Defaults to true; false keeps copying keyboard-only via `tui.transcript.copySelection`.
    #[serde(default = "default_tui_selection_auto_copy_on_mouse_release")]
    pub auto_copy_on_mouse_release: bool,
    /// Clear transcript selection after successful automatic or manual copying.
    /// Defaults to true; failed copying always retains selection.
    #[serde(default = "default_tui_selection_clear_after_copy")]
    pub clear_after_copy: bool,
    /// Milliseconds before clearing successfully copied selection. Defaults to 1000.
    /// Zero clears immediately; ignored when `clear_after_copy` is false.
    #[serde(default = "default_tui_selection_clear_delay_ms")]
    pub clear_delay_ms: u64,
}

impl Default for TuiSelectionConfig {
    fn default() -> Self {
        Self {
            auto_copy_on_mouse_release: default_tui_selection_auto_copy_on_mouse_release(),
            clear_after_copy: default_tui_selection_clear_after_copy(),
            clear_delay_ms: default_tui_selection_clear_delay_ms(),
        }
    }
}

const fn default_tui_selection_auto_copy_on_mouse_release() -> bool {
    true
}

const fn default_tui_selection_clear_after_copy() -> bool {
    true
}

const fn default_tui_selection_clear_delay_ms() -> u64 {
    1000
}

/// Terminal UI mouse interaction configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ConfigDoc)]
#[config_doc(section = "mouse")]
pub struct TuiMouseConfig {
    /// Whether dragging a transcript selection at a viewport edge autoscrolls.
    #[serde(default = "default_tui_selection_autoscroll")]
    pub selection_autoscroll: bool,
    /// Terminal rows to scroll for each terminal mouse-wheel event. Zero scrolls one row.
    #[serde(default = "default_tui_mouse_scroll_rows")]
    pub scroll_rows: usize,
    /// Intended maximum milliseconds between clicks in the same sequence. Currently has no effect.
    #[serde(default = "default_mouse_multi_click_ms")]
    pub multi_click_ms: u64,
    /// Intended maximum terminal-cell distance between clicks in the same sequence. Currently has
    /// no effect.
    #[serde(default)]
    pub multi_click_max_distance: u16,
    /// Intended double-click selection behavior. Currently has no effect.
    #[serde(default)]
    pub double_click_select: TuiMouseClickSelection,
    /// Intended triple-click selection behavior. Currently has no effect.
    #[serde(default = "default_triple_click_select")]
    pub triple_click_select: TuiMouseClickSelection,
}

impl TuiMouseConfig {
    /// Return the effective terminal rows to scroll for each wheel event.
    #[must_use]
    pub const fn effective_scroll_rows(self) -> usize {
        if self.scroll_rows == 0 {
            1
        } else {
            self.scroll_rows
        }
    }
}

impl Default for TuiMouseConfig {
    fn default() -> Self {
        Self {
            selection_autoscroll: default_tui_selection_autoscroll(),
            scroll_rows: default_tui_mouse_scroll_rows(),
            multi_click_ms: default_mouse_multi_click_ms(),
            multi_click_max_distance: 0,
            double_click_select: TuiMouseClickSelection::Word,
            triple_click_select: default_triple_click_select(),
        }
    }
}

const fn default_tui_selection_autoscroll() -> bool {
    true
}

const fn default_tui_mouse_scroll_rows() -> usize {
    3
}

const fn default_mouse_multi_click_ms() -> u64 {
    500
}

const fn default_triple_click_select() -> TuiMouseClickSelection {
    TuiMouseClickSelection::All
}

/// Selection behavior for a mouse click count.
/// Terminal UI click selection behavior.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, ConfigDocEnum)]
#[serde(rename_all = "snake_case")]
pub enum TuiMouseClickSelection {
    /// Do not select on this click count.
    Disabled,
    /// Select a word.
    #[default]
    Word,
    /// Select the current line.
    Line,
    /// Select the whole editable buffer.
    All,
}

/// Scoped terminal UI keybindings.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, ConfigDoc)]
#[config_doc(section = "keybindings")]
pub struct TuiKeyBindingConfig {
    /// Main chat view bindings keyed by key stroke.
    #[config_doc(map_key = "<key-stroke>")]
    #[serde(default)]
    pub chat: BTreeMap<String, String>,
    /// Permission prompt bindings keyed by key stroke.
    #[config_doc(map_key = "<key-stroke>")]
    #[serde(default)]
    pub permission: BTreeMap<String, String>,
    /// Session picker bindings keyed by key stroke.
    #[config_doc(map_key = "<key-stroke>")]
    #[serde(default)]
    pub session_picker: BTreeMap<String, String>,
    /// Skill picker bindings keyed by key stroke.
    #[config_doc(map_key = "<key-stroke>")]
    #[serde(default)]
    pub skill_picker: BTreeMap<String, String>,
    /// Contributor-defined scopes, each containing key-to-action overrides.
    /// Empty action IDs disable a binding. Unknown action IDs remain pending until registration.
    #[serde(default)]
    pub scopes: BTreeMap<String, BTreeMap<String, String>>,
    /// Legacy `[tui.keybindings]` action-to-keys entries, accepted but currently not applied.
    #[config_doc(skip)]
    #[serde(skip)]
    pub legacy_actions: BTreeMap<String, Vec<String>>,
}

impl TuiKeyBindingConfig {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.chat.is_empty()
            && self.permission.is_empty()
            && self.session_picker.is_empty()
            && self.skill_picker.is_empty()
            && self.scopes.is_empty()
            && self.legacy_actions.is_empty()
    }
}

impl TuiKeyBindingConfig {
    /// Combine compatibility scopes with contributor-defined scoped overrides.
    /// Explicit compatibility sections take precedence for the same key in their named scope.
    /// The terminal registry owns stroke parsing and unknown-action diagnostics.
    #[must_use]
    pub fn scoped_overrides(&self) -> BTreeMap<String, BTreeMap<String, String>> {
        self.scoped_overrides_with(str::to_owned)
    }

    /// Combine scopes while normalizing action aliases through the action owner's resolver.
    /// Empty action IDs remain explicit unbinds; unknown identities should be returned unchanged.
    #[must_use]
    pub fn scoped_overrides_with(
        &self,
        canonicalize: impl Fn(&str) -> String,
    ) -> BTreeMap<String, BTreeMap<String, String>> {
        let mut scopes = self.scopes.clone();
        for (scope, bindings) in [
            ("chat", &self.chat),
            ("permission", &self.permission),
            ("session_picker", &self.session_picker),
            ("skill_picker", &self.skill_picker),
        ] {
            scopes
                .entry(scope.into())
                .or_default()
                .extend(bindings.clone());
        }
        for bindings in scopes.values_mut() {
            for action in bindings.values_mut() {
                if !action.is_empty() {
                    *action = canonicalize(action);
                }
            }
        }
        scopes
    }
}

impl<'de> Deserialize<'de> for TuiKeyBindingConfig {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        use serde::de::Error as _;

        let raw = BTreeMap::<String, toml::Value>::deserialize(deserializer)?;
        let mut config = Self::default();
        for (key, value) in raw {
            match key.as_str() {
                "skill_picker" => {
                    config.skill_picker = parse_tui_keybinding_section(value, "skill_picker")?;
                }
                "scopes" => config.scopes = value.try_into().map_err(D::Error::custom)?,
                "chat" => config.chat = parse_tui_keybinding_section(value, "chat")?,
                "permission" => {
                    config.permission = parse_tui_keybinding_section(value, "permission")?;
                }
                "session_picker" | "sessionPicker" => {
                    config.session_picker = parse_tui_keybinding_section(value, "session_picker")?;
                }
                legacy_action => {
                    if let toml::Value::Array(values) = value {
                        let mut keys = Vec::new();
                        for item in values {
                            let toml::Value::String(key) = item else {
                                return Err(D::Error::custom(format!(
                                    "legacy tui keybinding '{legacy_action}' must be an array of strings"
                                )));
                            };
                            keys.push(key);
                        }
                        config
                            .legacy_actions
                            .insert(legacy_action.to_string(), keys);
                    } else {
                        return Err(D::Error::custom(format!(
                            "unknown tui keybinding section or invalid legacy entry '{legacy_action}'"
                        )));
                    }
                }
            }
        }
        Ok(config)
    }
}

fn parse_tui_keybinding_section<E>(
    value: toml::Value,
    section: &str,
) -> Result<BTreeMap<String, String>, E>
where
    E: serde::de::Error,
{
    let toml::Value::Table(table) = value else {
        return Err(E::custom(format!(
            "tui.keybindings.{section} must be a table of key = action entries"
        )));
    };
    let mut bindings = BTreeMap::new();
    for (key, value) in table {
        let toml::Value::String(action) = value else {
            return Err(E::custom(format!(
                "tui.keybindings.{section}.{key} must be a string action ID"
            )));
        };
        bindings.insert(key, action);
    }
    Ok(bindings)
}

/// Authentication configuration.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, ConfigDoc)]
#[config_doc(section = "auth")]
pub struct AuthConfig {
    /// Legacy `OpenAI` provider authentication shortcut.
    #[config_doc(nested)]
    #[serde(default)]
    pub openai: Option<AuthProviderConfig>,
    /// Named provider auth profiles.
    #[config_doc(nested, map_key = "<profile>")]
    #[serde(default)]
    pub profiles: BTreeMap<String, AuthProfileConfig>,
    /// Provider IDs mapped to selected auth profiles.
    #[config_doc(nested, map_key = "<provider-id>")]
    #[serde(default)]
    pub bindings: BTreeMap<String, AuthBindingConfig>,
    /// Named auth profile pools used for failover.
    #[config_doc(nested, map_key = "<pool>")]
    #[serde(default)]
    pub pools: BTreeMap<String, AuthPoolConfig>,
}

/// Ordered provider auth profiles that can satisfy the same model/provider request.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, ConfigDoc)]
#[config_doc(section = "auth_pool")]
pub struct AuthPoolConfig {
    /// Authentication provider identity required for declarative automatic enrollment.
    #[serde(default)]
    pub automatic_provider: Option<String>,
    /// Explicit opt-in to automatic/default enrollment. Unmarked pools remain manual.
    #[serde(default)]
    pub automatic_group: Option<String>,
    /// Provider plugin id this pool applies to.
    #[serde(default)]
    pub provider_plugin_id: Option<String>,
    /// Pool selection strategy.
    #[serde(default)]
    pub strategy: AuthPoolStrategy,
    /// Declarative preferred profile. The profile is moved to the front without reordering others.
    #[serde(default)]
    pub preferred_profile: Option<String>,
    /// Auth profile names included in this pool.
    #[config_doc(list_index = "<index>")]
    #[serde(default)]
    pub profiles: Vec<String>,
    /// Pre-strategy priming behavior.
    #[config_doc(nested)]
    #[serde(default)]
    pub priming: AuthPoolPrimingConfig,
    /// Provider-specific quota/cooldown policy hints.
    #[config_doc(nested)]
    #[serde(default)]
    pub quota: AuthPoolQuotaConfig,
}

/// Auth pool selection strategy.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, ConfigDocEnum)]
#[serde(rename_all = "snake_case")]
pub enum AuthPoolStrategy {
    /// Use the first healthy profile and fail over when provider-owned quota detection requires it.
    #[default]
    Failover,
    /// Rotate requests across healthy profiles.
    RoundRobin,
}

/// Pre-strategy auth pool priming behavior.
///
/// An omitted `[priming]` table means the same as an empty one, so effective
/// configuration round-trips through its TOML transport unchanged.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ConfigDoc)]
#[config_doc(section = "priming")]
pub struct AuthPoolPrimingConfig {
    /// Route to unprimed profiles before applying the normal strategy.
    #[serde(default)]
    pub enabled: bool,
    /// Include the primary selected auth profile in priming.
    #[serde(default)]
    pub include_primary: bool,
    /// Optional duration after which local fallback priming should be attempted again.
    #[serde(default)]
    pub reprime_after: Option<String>,
    /// Use provider-confirmed usage windows when the provider supports them.
    #[serde(default = "default_priming_provider_windows")]
    pub provider_windows: bool,
    /// Fallback duration when provider usage windows are unavailable.
    #[serde(default = "default_priming_fallback_reprime_after")]
    pub fallback_reprime_after: Option<String>,
    /// Required usage windows grouped by provider meter id.
    #[config_doc(skip)]
    #[serde(default)]
    pub required_windows: BTreeMap<String, Vec<String>>,
}

impl Default for AuthPoolPrimingConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            include_primary: false,
            reprime_after: None,
            provider_windows: default_priming_provider_windows(),
            fallback_reprime_after: default_priming_fallback_reprime_after(),
            required_windows: BTreeMap::new(),
        }
    }
}

const fn default_priming_provider_windows() -> bool {
    true
}

#[allow(clippy::unnecessary_wraps)]
fn default_priming_fallback_reprime_after() -> Option<String> {
    Some("7d".to_string())
}

/// Provider-specific quota/cooldown policy hints for an auth pool.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, ConfigDoc)]
#[config_doc(section = "quota")]
pub struct AuthPoolQuotaConfig {
    /// Intended cooldown for unknown quota failures. Currently has no effect.
    #[serde(default)]
    pub unknown_cooldown: Option<String>,
    /// Intended cooldown for rate-limit failures. Currently has no effect.
    #[serde(default)]
    pub rate_limit_cooldown: Option<String>,
    /// Intended cooldown for weekly quota failures. Currently has no effect.
    #[serde(default)]
    pub weekly_cooldown: Option<String>,
}

/// Declarative provider-to-profile authentication binding.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, ConfigDoc)]
#[config_doc(section = "auth_binding")]
pub struct AuthBindingConfig {
    /// Selected auth profile. Defaults to the provider ID when omitted.
    #[serde(default)]
    pub profile: Option<String>,
}

/// Generic authentication profile configuration.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, ConfigDoc)]
#[config_doc(section = "auth_profile")]
pub struct AuthProfileConfig {
    /// Auth backend id for this profile.
    pub backend: String,
    /// Provider ID this profile authenticates.
    #[serde(default)]
    pub provider_id: Option<String>,
    /// Plugin that owns the provider registration for this profile.
    #[serde(default)]
    pub owner_plugin_id: Option<String>,
    /// Optional provider/plugin auth scheme, for example `api_key` or `chatgpt`.
    #[serde(default)]
    pub scheme: Option<String>,
    /// Canonical credential-to-source mappings.
    ///
    /// Example: `map.api_key.env = "OPENROUTER_API_KEY"` reads/stores the canonical
    /// `api_key` credential from `OPENROUTER_API_KEY` in the selected auth backend.
    #[config_doc(nested, map_key = "<credential>")]
    #[serde(default)]
    pub map: BTreeMap<String, AuthCredentialMapping>,
    /// Provider/backend-specific additional auth settings.
    #[serde(default)]
    pub settings: BTreeMap<String, String>,
}

/// Mapping from a canonical auth credential name to a backend/environment key.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, ConfigDoc)]
#[config_doc(section = "auth_credential_mapping")]
pub struct AuthCredentialMapping {
    /// Environment variable source.
    #[serde(default)]
    pub env: Option<String>,
    /// Backend-specific credential key.
    #[serde(default)]
    pub key: Option<String>,
}

/// Per-provider authentication configuration.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, ConfigDoc)]
#[config_doc(section = "auth_provider")]
pub struct AuthProviderConfig {
    /// Auth backend used for credentials.
    pub backend: String,
    /// Provider authentication mode.
    #[serde(default)]
    pub mode: AuthMode,
    /// Auth profile name.
    pub profile: String,
    /// Optional credential vault path.
    #[serde(default)]
    pub vault: Option<PathBuf>,
}

/// Authentication mode for a provider.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, ConfigDocEnum)]
#[serde(rename_all = "snake_case")]
pub enum AuthMode {
    /// `OpenAI` platform API key authentication.
    #[default]
    ApiKey,
    /// `ChatGPT` subscription authentication for `Codex` models.
    #[serde(rename = "chatgpt", alias = "chat_gpt")]
    ChatGpt,
}

/// Model selection configuration.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, ConfigDoc)]
#[config_doc(section = "model")]
#[serde(deny_unknown_fields)]
pub struct ModelConfig {
    /// Default model provider plugin id.
    #[serde(default)]
    pub provider_plugin_id: Option<String>,
    /// Default provider-specific model id.
    #[serde(default)]
    pub model_id: Option<String>,
    /// Default auth profile name from `auth.profiles`, used when the active model profile does
    /// not select one.
    #[serde(default)]
    pub auth_profile: Option<String>,
    /// Default auth pool name from `auth.pools`, used when the active model profile does not
    /// select one.
    #[serde(default)]
    pub auth_pool: Option<String>,
    /// Default provider-specific settings, merged beneath the active model profile's settings.
    #[config_doc(map_key = "<setting>")]
    #[serde(default)]
    pub settings: BTreeMap<String, String>,
    /// Approved external credential connection to authenticate with, set by startup selection.
    /// Holds a connection binding digest, never a credential. See `bcode auth connections`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_auth_binding: Option<String>,
    /// Reasoning effort shown in the model status. Does not affect requests; set
    /// `model.reasoning.effort` instead.
    #[config_doc(values("low", "medium", "high"))]
    #[serde(default)]
    pub default_thinking_level: Option<bcode_model::ReasoningEffort>,
    /// Default reasoning request controls.
    #[config_doc(nested)]
    #[serde(default)]
    pub reasoning: ReasoningConfig,
    /// Maximum tool-call rounds allowed in one model turn.
    #[serde(default)]
    pub max_tool_rounds: Option<u32>,
    /// Model context management strategy.
    #[config_doc(nested)]
    #[serde(default)]
    pub context_strategy: ContextStrategyConfig,
    /// Provider prompt cache behavior.
    #[config_doc(nested)]
    #[serde(default)]
    pub prompt_cache: PromptCacheConfig,
    /// Conversation reuse behavior.
    #[config_doc(nested)]
    #[serde(default)]
    pub conversation_reuse: ConversationReuseConfig,
    /// Tool output context behavior.
    #[config_doc(nested)]
    #[serde(default)]
    pub tool_output: ToolOutputConfig,
    /// Provider streaming progress and timeout behavior.
    #[config_doc(nested)]
    #[serde(default)]
    pub streaming: StreamingConfig,
    /// Provider retry behavior.
    #[config_doc(nested)]
    #[serde(default)]
    pub retry: ModelRetryConfig,
    /// Conversation compaction behavior.
    #[config_doc(nested)]
    #[serde(default)]
    pub compaction: CompactionConfig,
    /// Active model profile name selected from `model.profiles`.
    #[serde(default)]
    pub profile: Option<String>,
    /// Named model profiles for provider/model/auth/request overrides.
    #[config_doc(nested, map_key = "<profile>")]
    #[serde(default)]
    pub profiles: BTreeMap<String, ModelProfileConfig>,
    /// Named model aliases resolved before provider selection.
    #[config_doc(nested, map_key = "<alias>")]
    #[serde(default)]
    pub aliases: BTreeMap<String, ModelAliasConfig>,
    /// Model metadata keyed by model id; an entry's `provider_plugin_id` can restrict it to one
    /// provider.
    #[config_doc(nested, map_key = "<provider-or-model>")]
    #[serde(default)]
    pub metadata: BTreeMap<String, ModelMetadataConfig>,
    /// Declarative model ignore rules keyed by provider id.
    #[config_doc(nested, map_key = "<provider>")]
    #[serde(default)]
    pub ignored: BTreeMap<String, ModelIgnoreConfig>,
}

/// Declarative or state-backed model ignore rules for one provider.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, ConfigDoc)]
#[config_doc(section = "model_ignore")]
pub struct ModelIgnoreConfig {
    /// Exact provider model ids to hide.
    #[serde(default)]
    pub models: BTreeSet<String>,
    /// Substring patterns used to hide matching provider model ids.
    #[serde(default)]
    pub patterns: Vec<String>,
}

/// Source that caused a model to be ignored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelIgnoreSource {
    Config,
    State,
    Both,
}

/// Matched model ignore rule.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelIgnoreMatch {
    pub source: ModelIgnoreSource,
    /// The matching model id or `*pattern*`; both, joined with `; `, when config and state match.
    pub rule: String,
}

/// Effective model ignore rules after unioning declarative config and runtime state.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EffectiveModelIgnoreRules {
    pub config: ModelIgnoreConfig,
    pub state: ModelIgnoreConfig,
}

impl EffectiveModelIgnoreRules {
    /// Return the rule that hides `model_id`, if any. Patterns match as substrings.
    #[must_use]
    pub fn is_ignored(&self, model_id: &str) -> Option<ModelIgnoreMatch> {
        let config_rule = ignore_rule_match(&self.config, model_id);
        let state_rule = ignore_rule_match(&self.state, model_id);
        match (config_rule, state_rule) {
            (Some(config), Some(state)) => Some(ModelIgnoreMatch {
                source: ModelIgnoreSource::Both,
                rule: format!("{config}; {state}"),
            }),
            (Some(rule), None) => Some(ModelIgnoreMatch {
                source: ModelIgnoreSource::Config,
                rule,
            }),
            (None, Some(rule)) => Some(ModelIgnoreMatch {
                source: ModelIgnoreSource::State,
                rule,
            }),
            (None, None) => None,
        }
    }
}

fn ignore_rule_match(rules: &ModelIgnoreConfig, model_id: &str) -> Option<String> {
    if rules.models.contains(model_id) {
        return Some(model_id.to_string());
    }
    rules
        .patterns
        .iter()
        .find(|pattern| model_id.contains(pattern.as_str()))
        .map(|pattern| format!("*{pattern}*"))
}

impl ModelConfig {
    /// The configured tool round limit, treating zero as unset.
    #[must_use]
    pub fn effective_max_tool_rounds(&self) -> Option<u32> {
        self.max_tool_rounds.filter(|rounds| *rounds > 0)
    }

    /// The prompt cache mode, forced to aggressive by the explicit cached transcript strategy.
    #[must_use]
    pub const fn effective_prompt_cache_mode(&self) -> bcode_model::PromptCacheMode {
        match self.context_strategy.mode {
            ContextStrategyMode::ProviderReuse => self.prompt_cache.mode,
            ContextStrategyMode::ExplicitCachedTranscript => {
                bcode_model::PromptCacheMode::Aggressive
            }
        }
    }

    /// The conversation reuse mode, forced off by the explicit cached transcript strategy.
    #[must_use]
    pub const fn effective_conversation_reuse_mode(&self) -> bcode_model::ConversationReuseMode {
        match self.context_strategy.mode {
            ContextStrategyMode::ProviderReuse => self.conversation_reuse.mode,
            ContextStrategyMode::ExplicitCachedTranscript => {
                bcode_model::ConversationReuseMode::Off
            }
        }
    }
}

/// High-level model context management strategy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ConfigDoc)]
#[config_doc(section = "context_strategy")]
pub struct ContextStrategyConfig {
    /// Context strategy mode. Defaults to provider-native continuation where available.
    #[serde(default)]
    pub mode: ContextStrategyMode,
}

impl Default for ContextStrategyConfig {
    fn default() -> Self {
        Self {
            mode: ContextStrategyMode::ProviderReuse,
        }
    }
}

/// High-level context strategy mode.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, ConfigDocEnum)]
#[serde(rename_all = "snake_case")]
pub enum ContextStrategyMode {
    /// Prefer provider-native continuation/state reuse when supported.
    #[default]
    ProviderReuse,
    /// Resend explicit transcript context, using prompt cache hints aggressively.
    ExplicitCachedTranscript,
}

/// Reasoning / thinking request configuration.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, ConfigDoc)]
#[config_doc(section = "reasoning")]
pub struct ReasoningConfig {
    /// Provider-specific reasoning effort value.
    #[serde(default)]
    pub effort: Option<String>,
    /// Provider-specific reasoning summary value.
    #[serde(default)]
    pub summary: Option<String>,
    /// Supported reasoning effort values for metadata overrides.
    #[serde(default)]
    pub effort_values: Vec<String>,
    /// Supported reasoning summary values for metadata overrides.
    #[serde(default)]
    pub summary_values: Vec<String>,
    /// Default reasoning effort advertised for metadata overrides.
    #[serde(default)]
    pub default_effort: Option<String>,
    /// Default reasoning summary advertised for metadata overrides.
    #[serde(default)]
    pub default_summary: Option<String>,
    /// Whether visible reasoning summaries are supported.
    #[serde(default)]
    pub visible_summary_supported: Option<bool>,
    /// Whether raw reasoning output is supported.
    #[serde(default)]
    pub raw_reasoning_supported: Option<bool>,
}

/// Prompt cache configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ConfigDoc)]
#[config_doc(section = "prompt_cache")]
pub struct PromptCacheConfig {
    /// Prompt cache mode. Defaults to `auto`.
    #[config_doc(values("off", "auto", "aggressive"))]
    #[serde(default)]
    pub mode: bcode_model::PromptCacheMode,
}

impl Default for PromptCacheConfig {
    fn default() -> Self {
        Self {
            mode: bcode_model::PromptCacheMode::Auto,
        }
    }
}

/// Tool output context policy for future model turns.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ConfigDoc)]
#[config_doc(section = "tool_output")]
pub struct ToolOutputConfig {
    /// Maximum characters of each tool result included directly in model context.
    #[serde(default = "default_tool_output_context_chars")]
    pub context_chars: usize,
    /// Maximum raw argument characters included when a historical tool call must be projected as plain text.
    #[serde(default = "default_fallback_tool_argument_chars")]
    pub fallback_argument_chars: std::num::NonZeroUsize,
}

impl Default for ToolOutputConfig {
    fn default() -> Self {
        Self {
            context_chars: default_tool_output_context_chars(),
            fallback_argument_chars: default_fallback_tool_argument_chars(),
        }
    }
}

/// Provider streaming progress and timeout configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ConfigDoc)]
#[config_doc(section = "streaming")]
pub struct StreamingConfig {
    /// Seconds without meaningful provider progress before Bcode shows a warning.
    #[serde(default = "default_streaming_no_progress_warning_secs")]
    pub no_progress_warning_secs: u64,
    /// Seconds without meaningful provider progress before Bcode times out the turn. Zero does not
    /// disable the timeout but makes it immediate.
    #[serde(default = "default_streaming_no_progress_timeout_secs")]
    pub no_progress_timeout_secs: u64,
    /// Trailing bytes of a streamed tool call's arguments that, when they are one short fragment
    /// repeated back to back, end the provider round as degenerate repetition; 0 disables.
    #[serde(default = "default_streaming_tool_argument_repetition_window_bytes")]
    pub tool_argument_repetition_window_bytes: usize,
}

impl Default for StreamingConfig {
    fn default() -> Self {
        Self {
            no_progress_warning_secs: default_streaming_no_progress_warning_secs(),
            no_progress_timeout_secs: default_streaming_no_progress_timeout_secs(),
            tool_argument_repetition_window_bytes:
                default_streaming_tool_argument_repetition_window_bytes(),
        }
    }
}

/// Model provider retry configuration.
///
/// Independent booleans intentionally preserve stable, separately configurable retry controls.
#[allow(clippy::struct_excessive_bools)]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ConfigDoc)]
#[config_doc(section = "retry")]
pub struct ModelRetryConfig {
    /// Enable automatic model-provider retries.
    #[serde(default = "default_model_retry_enabled")]
    pub enabled: bool,
    /// Enable built-in provider overload retries.
    #[serde(default = "default_overload_retry_enabled")]
    pub overload_enabled: bool,
    /// Retry provider overload errors indefinitely. Defaults to true when no finite limit is set.
    #[serde(default)]
    pub overload_retry_forever: Option<bool>,
    /// Maximum automatic retry attempts for provider overload errors when indefinite retry is disabled.
    #[serde(default)]
    pub max_overload_retries: Option<u64>,
    /// Initial overload retry delay in milliseconds.
    #[serde(default = "default_overload_initial_delay_ms")]
    pub overload_initial_delay_ms: u64,
    /// Maximum overload retry delay in milliseconds.
    #[serde(default = "default_overload_max_delay_ms")]
    pub overload_max_delay_ms: u64,
    /// Enable built-in model no-progress timeout retries.
    #[serde(default = "default_no_progress_timeout_retry_enabled")]
    pub no_progress_timeout_enabled: bool,
    /// Retry model no-progress timeouts indefinitely. Defaults to true when no finite limit is set.
    #[serde(default)]
    pub no_progress_timeout_retry_forever: Option<bool>,
    /// Maximum automatic retry attempts for model no-progress timeouts when indefinite retry is disabled.
    #[serde(default)]
    pub max_no_progress_timeout_retries: Option<u64>,
    /// Initial model no-progress timeout retry delay in milliseconds.
    #[serde(default = "default_no_progress_timeout_initial_delay_ms")]
    pub no_progress_timeout_initial_delay_ms: u64,
    /// Maximum model no-progress timeout retry delay in milliseconds.
    #[serde(default = "default_no_progress_timeout_max_delay_ms")]
    pub no_progress_timeout_max_delay_ms: u64,
    /// Enable recoverable error patterns imported from the remote model catalog.
    #[serde(default = "default_remote_catalog_retry_rules_enabled")]
    pub remote_catalog_rules_enabled: bool,
    /// Custom provider-error retry rules.
    #[config_doc(nested, list_index = "<index>")]
    #[serde(default)]
    pub rules: Vec<ModelRetryRuleConfig>,
}

const fn default_remote_catalog_retry_rules_enabled() -> bool {
    true
}

/// User-configured provider error retry rule.
///
/// The configuration form of the model-provider contract's `ProviderRetryRule`; rules from
/// configuration and from providers merge as that contract type.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, ConfigDoc)]
#[config_doc(section = "retry_rule")]
pub struct ModelRetryRuleConfig {
    /// Stable retry rule identifier.
    pub id: String,
    /// Enable this retry rule. `None` inherits from provider defaults or final defaults.
    #[serde(default)]
    pub enabled: Option<bool>,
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
    /// Retry indefinitely when this rule matches. Defaults to true when no finite limit is set.
    #[serde(default)]
    pub retry_forever: Option<bool>,
    /// Maximum retry attempts when this rule matches. Omit for the indefinite default.
    #[serde(default)]
    pub max_retries: Option<u64>,
    /// Initial retry delay in milliseconds.
    #[serde(default)]
    pub initial_delay_ms: Option<u64>,
    /// Maximum retry delay in milliseconds.
    #[serde(default)]
    pub max_delay_ms: Option<u64>,
    /// Use provider retry hints when present.
    #[serde(default)]
    pub use_provider_retry_hint: Option<bool>,
    /// Error match conditions.
    #[config_doc(nested)]
    #[serde(default)]
    pub r#match: ModelRetryRuleMatchConfig,
}

/// Provider error retry rule match conditions.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, ConfigDoc)]
#[config_doc(section = "retry_rule_match")]
pub struct ModelRetryRuleMatchConfig {
    /// Provider error category to match.
    #[config_doc(values(
        "config",
        "auth",
        "rate_limit",
        "network",
        "timeout",
        "model_not_found",
        "context_length",
        "invalid_request",
        "unsupported_feature",
        "provider_internal",
        "overloaded",
        "cancelled"
    ))]
    #[serde(default)]
    pub category: Option<bcode_model::ProviderErrorCategory>,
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

impl From<ModelRetryRuleConfig> for bcode_model::ProviderRetryRule {
    fn from(rule: ModelRetryRuleConfig) -> Self {
        Self {
            id: rule.id,
            enabled: rule.enabled,
            provider_plugin_id: rule.provider_plugin_id,
            provider_plugin_id_contains: rule.provider_plugin_id_contains,
            model_id: rule.model_id,
            model_id_contains: rule.model_id_contains,
            retry_forever: rule.retry_forever,
            max_retries: rule.max_retries,
            initial_delay_ms: rule.initial_delay_ms,
            max_delay_ms: rule.max_delay_ms,
            use_provider_retry_hint: rule.use_provider_retry_hint,
            r#match: rule.r#match.into(),
        }
    }
}

impl From<ModelRetryRuleMatchConfig> for bcode_model::ProviderRetryRuleMatch {
    fn from(conditions: ModelRetryRuleMatchConfig) -> Self {
        Self {
            category: conditions.category,
            code: conditions.code,
            message_equals: conditions.message_equals,
            message_contains: conditions.message_contains,
            provider_message_equals: conditions.provider_message_equals,
            provider_message_contains: conditions.provider_message_contains,
        }
    }
}

impl Default for ModelRetryConfig {
    fn default() -> Self {
        Self {
            enabled: default_model_retry_enabled(),
            overload_enabled: default_overload_retry_enabled(),
            overload_retry_forever: None,
            max_overload_retries: None,
            overload_initial_delay_ms: default_overload_initial_delay_ms(),
            overload_max_delay_ms: default_overload_max_delay_ms(),
            no_progress_timeout_enabled: default_no_progress_timeout_retry_enabled(),
            no_progress_timeout_retry_forever: None,
            max_no_progress_timeout_retries: None,
            no_progress_timeout_initial_delay_ms: default_no_progress_timeout_initial_delay_ms(),
            no_progress_timeout_max_delay_ms: default_no_progress_timeout_max_delay_ms(),
            remote_catalog_rules_enabled: default_remote_catalog_retry_rules_enabled(),
            rules: Vec::new(),
        }
    }
}

const fn default_model_retry_enabled() -> bool {
    true
}

const fn default_overload_retry_enabled() -> bool {
    true
}

const fn default_overload_initial_delay_ms() -> u64 {
    2_000
}

const fn default_overload_max_delay_ms() -> u64 {
    600_000
}

const fn default_no_progress_timeout_retry_enabled() -> bool {
    true
}

const fn default_no_progress_timeout_initial_delay_ms() -> u64 {
    2_000
}

const fn default_no_progress_timeout_max_delay_ms() -> u64 {
    600_000
}

/// Automatic context compaction configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ConfigDoc)]
#[config_doc(section = "compaction")]
pub struct CompactionConfig {
    /// Automatic compaction trigger policy. Defaults to capability-driven `auto`.
    #[serde(default)]
    pub mode: CompactionMode,
    /// Compaction implementation preference. Defaults to provider-native with local fallback.
    #[serde(default)]
    pub backend: CompactionBackend,
    /// Legacy switch for adaptive packing in local compaction. Currently has no effect.
    #[serde(default)]
    pub experimental_adaptive_packing: bool,
    /// Percentage of the selected model's context window that triggers proactive compaction.
    #[serde(default = "default_proactive_compaction_threshold_percent")]
    pub proactive_threshold_percent: u8,
    /// Approximate recent context tokens retained verbatim after local compaction.
    #[serde(default = "default_compaction_keep_recent_tokens")]
    pub keep_recent_tokens: u32,
    /// Model-specific compaction policy overrides keyed by effective model id.
    #[config_doc(nested, map_key = "<model-id>")]
    #[serde(default)]
    pub models: BTreeMap<String, ModelCompactionOverrideConfig>,
    /// Legacy projected-character threshold. Retained only for configuration compatibility.
    #[serde(default)]
    pub context_chars: usize,
}

impl Default for CompactionConfig {
    fn default() -> Self {
        Self {
            mode: CompactionMode::Auto,
            backend: CompactionBackend::Auto,
            experimental_adaptive_packing: false,
            proactive_threshold_percent: default_proactive_compaction_threshold_percent(),
            keep_recent_tokens: default_compaction_keep_recent_tokens(),
            models: BTreeMap::new(),
            context_chars: 0,
        }
    }
}

/// Model-specific automatic context compaction overrides.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, ConfigDoc)]
#[config_doc(section = "model_compaction_override")]
pub struct ModelCompactionOverrideConfig {
    /// Provider plugin id required for this override to match.
    #[serde(default)]
    pub provider_plugin_id: Option<String>,
    /// Model-specific automatic compaction trigger policy.
    #[serde(default)]
    pub mode: Option<CompactionMode>,
    /// Model-specific compaction implementation preference.
    #[serde(default)]
    pub backend: Option<CompactionBackend>,
    /// Model-specific value of the legacy adaptive packing switch. Currently has no effect.
    #[serde(default)]
    pub experimental_adaptive_packing: Option<bool>,
    /// Absolute candidate input-token count that triggers proactive compaction.
    #[serde(default)]
    pub proactive_threshold_tokens: Option<u64>,
    /// Model-specific percentage threshold used when no absolute threshold is configured.
    #[serde(default)]
    pub proactive_threshold_percent: Option<u8>,
    /// Model-specific recent context tokens retained after local compaction.
    #[serde(default)]
    pub keep_recent_tokens: Option<u32>,
}

/// Effective proactive compaction threshold.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProactiveCompactionThreshold {
    /// Percentage of the selected model's context window.
    Percent(u8),
    /// Absolute candidate input-token count.
    Tokens(u64),
}

/// Effective compaction policy after model-specific overrides.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EffectiveCompactionConfig {
    pub mode: CompactionMode,
    pub backend: CompactionBackend,
    /// Whether experimental adaptive packing is enabled for the selected model.
    pub experimental_adaptive_packing: bool,
    pub proactive_threshold: ProactiveCompactionThreshold,
    pub keep_recent_tokens: u32,
}

impl CompactionConfig {
    /// Resolve compaction policy for an effective provider and model selection.
    #[must_use]
    pub fn effective_for(
        &self,
        provider_plugin_id: Option<&str>,
        model_id: Option<&str>,
    ) -> EffectiveCompactionConfig {
        let matched = model_id
            .and_then(|model_id| self.models.get(model_id))
            .filter(|policy| {
                policy.provider_plugin_id.as_deref().is_none()
                    || policy.provider_plugin_id.as_deref() == provider_plugin_id
            });
        EffectiveCompactionConfig {
            mode: matched.and_then(|policy| policy.mode).unwrap_or(self.mode),
            backend: matched
                .and_then(|policy| policy.backend)
                .unwrap_or(self.backend),
            experimental_adaptive_packing: matched
                .and_then(|policy| policy.experimental_adaptive_packing)
                .unwrap_or(self.experimental_adaptive_packing),
            proactive_threshold: matched
                .and_then(|policy| policy.proactive_threshold_tokens)
                .map_or_else(
                    || {
                        ProactiveCompactionThreshold::Percent(
                            matched
                                .and_then(|policy| policy.proactive_threshold_percent)
                                .unwrap_or(self.proactive_threshold_percent),
                        )
                    },
                    ProactiveCompactionThreshold::Tokens,
                ),
            keep_recent_tokens: matched
                .and_then(|policy| policy.keep_recent_tokens)
                .unwrap_or(self.keep_recent_tokens),
        }
    }
}

/// Automatic context compaction trigger policy.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, ConfigDocEnum)]
#[serde(rename_all = "snake_case")]
pub enum CompactionMode {
    /// Capability-driven policy: prefer provider management and otherwise recover on overflow.
    #[default]
    Auto,
    /// Disable automatic compaction entirely. Manual compaction remains available.
    Off,
    /// Compact only after the provider reports a context-length overflow.
    OnOverflow,
    /// Compact before model turns at the model-aware token threshold.
    Proactive,
    /// Compact proactively and also recover from provider context-length overflows.
    ProactiveAndOverflow,
}

impl CompactionMode {
    /// Return whether proactive threshold-based compaction may run.
    #[must_use]
    pub const fn is_proactive_enabled(self) -> bool {
        matches!(self, Self::Proactive | Self::ProactiveAndOverflow)
    }

    /// Return whether provider context-length overflow should trigger compaction and retry.
    #[must_use]
    pub const fn is_overflow_recovery_enabled(self) -> bool {
        matches!(
            self,
            Self::Auto | Self::OnOverflow | Self::ProactiveAndOverflow
        )
    }
}

/// Preferred implementation for a compaction operation.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, ConfigDocEnum)]
#[serde(rename_all = "snake_case")]
pub enum CompactionBackend {
    /// Prefer provider-native compaction when supported, otherwise use local compaction.
    #[default]
    Auto,
    /// Require provider-native compaction.
    ProviderNative,
    /// Always use Bcode's local compaction implementation.
    Local,
}

/// Default per-result tool output budget, in characters.
///
/// Roughly 4,000 tokens: whole source files of a few hundred lines, `artifact.read` slices of
/// 15 KB, and the shell tool's 16 KiB inline output fit, while one result still uses only
/// about 2% of a 200,000-token context window. The budget is deliberately fixed rather than
/// derived from the active model, so historical projections stay byte-stable across model
/// switches (prompt-cache prefixes) and plugins that pre-fit results agree with the host.
const fn default_tool_output_context_chars() -> usize {
    16_000
}

const fn default_fallback_tool_argument_chars() -> std::num::NonZeroUsize {
    std::num::NonZeroUsize::new(6_000).expect("fallback tool argument limit is non-zero")
}

const fn default_streaming_no_progress_warning_secs() -> u64 {
    30
}

const fn default_streaming_no_progress_timeout_secs() -> u64 {
    300
}

const fn default_streaming_tool_argument_repetition_window_bytes() -> usize {
    8 * 1024
}

const fn default_proactive_compaction_threshold_percent() -> u8 {
    90
}

const fn default_compaction_keep_recent_tokens() -> u32 {
    20_000
}

/// Provider-native conversation reuse configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ConfigDoc)]
#[config_doc(section = "conversation_reuse")]
pub struct ConversationReuseConfig {
    /// Conversation reuse mode. Defaults to `auto` so providers can use native continuation when supported.
    #[config_doc(values("off", "auto"))]
    #[serde(default = "default_conversation_reuse_mode")]
    pub mode: bcode_model::ConversationReuseMode,
}

impl Default for ConversationReuseConfig {
    fn default() -> Self {
        Self {
            mode: default_conversation_reuse_mode(),
        }
    }
}

const fn default_conversation_reuse_mode() -> bcode_model::ConversationReuseMode {
    bcode_model::ConversationReuseMode::Auto
}

/// Generic model provider profile configuration.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, ConfigDoc)]
#[config_doc(section = "model_profile")]
pub struct ModelProfileConfig {
    /// Optional presentation label for this configured model profile.
    #[serde(default)]
    pub display_name: Option<String>,
    /// Provider plugin id for this profile.
    pub provider_plugin_id: String,
    /// Provider-specific model id for this profile.
    #[serde(default)]
    pub model_id: Option<String>,
    /// Auth profile name selected from `auth.profiles`.
    #[serde(default)]
    pub auth_profile: Option<String>,
    /// Auth pool name selected from `auth.pools`.
    #[serde(default)]
    pub auth_pool: Option<String>,
    /// Provider-specific persistent settings keyed by provider setting name.
    #[config_doc(map_key = "<setting>")]
    #[serde(default)]
    pub settings: BTreeMap<String, String>,
    /// Profile-specific reasoning controls.
    #[config_doc(nested)]
    #[serde(default)]
    pub reasoning: ReasoningConfig,
    /// Provider-specific request overrides.
    ///
    /// Common keys include `temperature`, `top_p`, and `max_tokens`, but supported keys depend on
    /// the selected provider plugin.
    #[config_doc(map_key = "<request-key>", value_type = "any")]
    #[serde(default)]
    pub request: BTreeMap<String, serde_json::Value>,
}

/// Generic model alias resolved before provider requests are built.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, ConfigDoc)]
#[config_doc(section = "model_alias")]
pub struct ModelAliasConfig {
    /// Optional presentation label for this model alias.
    #[serde(default)]
    pub display_name: Option<String>,
    /// Provider plugin id selected by the alias.
    #[serde(default)]
    pub provider_plugin_id: Option<String>,
    /// Provider-specific model id selected by the alias.
    pub model_id: String,
    /// Provider-specific request overrides.
    ///
    /// Common keys include `temperature`, `top_p`, and `max_tokens`, but supported keys depend on
    /// the selected provider plugin.
    #[config_doc(map_key = "<request-key>", value_type = "any")]
    #[serde(default)]
    pub request: BTreeMap<String, serde_json::Value>,
}

/// User-provided model metadata override.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, ConfigDoc)]
#[config_doc(section = "model_metadata")]
pub struct ModelMetadataConfig {
    /// Provider plugin id associated with this metadata override.
    #[serde(default)]
    pub provider_plugin_id: Option<String>,
    /// Approximate context window token count.
    #[serde(default)]
    pub context_window: Option<u32>,
    /// Maximum output token count.
    #[serde(default)]
    pub max_output_tokens: Option<u32>,
    /// Reasoning metadata overrides.
    #[config_doc(nested)]
    #[serde(default)]
    pub reasoning: ReasoningConfig,
}

/// Source that selected a resolved provider or model value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModelSelectionSource {
    /// Base model configuration selected the value.
    Config,
    /// A named model profile selected the value.
    Profile { name: String },
    /// A model alias selected or rewrote the value.
    Alias { name: String },
    /// Authentication configuration implied the provider.
    AuthConfig,
    /// An exact environment variable selected the value.
    Environment { variable: String },
}

/// Resolved model selection after applying the active model profile, if any.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ResolvedModelSelection {
    /// Effective provider plugin ID.
    pub provider_plugin_id: Option<String>,
    /// Winning source of the provider.
    pub provider_source: Option<ModelSelectionSource>,
    /// Effective provider-native model ID after alias resolution.
    pub model_id: Option<String>,
    /// Winning source of the effective model ID.
    pub model_source: Option<ModelSelectionSource>,
    /// Configured model ID or alias name before alias resolution; environment model overrides
    /// do not change it.
    pub selected_model_id: Option<String>,
    pub model_profile: Option<String>,
    pub auth_profile: Option<String>,
    pub auth_pool: Option<String>,
    pub settings: BTreeMap<String, String>,
    pub request: BTreeMap<String, bcode_model::ProviderRequestValue>,
    pub reasoning: ReasoningConfig,
    /// Approved external credential connection, never credential material.
    pub external_auth_binding: Option<String>,
}

/// Missing configuration required to select a model. This is not a remote readiness check.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ModelSelectionIncomplete {
    /// Neither provider nor model is selected.
    #[error("Connect a provider, then choose a model in Models before launching.")]
    ProviderAndModel,
    /// A model was supplied without a provider.
    #[error("Select a provider for the chosen model before launching.")]
    Provider,
    /// A provider was supplied without a model.
    #[error(
        "Choose a model in Models before launching. Connecting an account alone does not select a model."
    )]
    Model,
}

impl ResolvedModelSelection {
    /// Check that selection contains non-empty provider and model identifiers.
    ///
    /// This does not verify provider availability, catalog membership, or credentials.
    ///
    /// # Errors
    /// Returns the missing selection prerequisite, without exposing supplied values.
    pub fn validate_selection(&self) -> Result<(), ModelSelectionIncomplete> {
        let provider = self
            .provider_plugin_id
            .as_deref()
            .is_some_and(|id| !id.trim().is_empty());
        let model = self
            .model_id
            .as_deref()
            .is_some_and(|id| !id.trim().is_empty());
        match (provider, model) {
            (true, true) => Ok(()),
            (false, false) => Err(ModelSelectionIncomplete::ProviderAndModel),
            (false, true) => Err(ModelSelectionIncomplete::Provider),
            (true, false) => Err(ModelSelectionIncomplete::Model),
        }
    }
}

/// Plugin default selection mode.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, ConfigDocEnum)]
#[serde(rename_all = "kebab-case")]
pub enum PluginDefaultMode {
    /// Enable Bcode's distribution-provided bundled defaults unless disabled.
    #[default]
    Bundled,
    /// Enable no bundled plugins unless listed in `enabled`. Model provider plugins (the built-in
    /// ones and the selected one) are still enabled unless disabled.
    None,
    /// Enable every discovered plugin unless disabled.
    All,
}

/// Explicit startup packaging choice for one logical plugin.
///
/// A dynamic selection must resolve exactly this artifact; loaders must not fall
/// back to the bundled implementation when loading or compatibility checks fail.
/// Selection does not enable a disabled plugin or grant execution authority.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ConfigDocEnum)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum PluginSourceOverride {
    /// Select the implementation embedded in this Bcode artifact.
    Bundled,
    /// Select a native artifact at an explicit absolute path.
    Dynamic {
        /// Absolute artifact path. The loader verifies identity and compatibility.
        path: PathBuf,
    },
}

/// Plugin configuration.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ConfigDoc)]
#[config_doc(section = "plugins")]
pub struct PluginConfig {
    /// Default plugin selection posture.
    #[serde(default)]
    pub default: PluginDefaultMode,
    /// Plugin ids explicitly enabled in addition to bundled defaults, or as an allowlist when default is `none`.
    #[serde(default)]
    pub enabled: BTreeSet<String>,
    /// Plugin ids disabled even if bundled or discovered.
    #[serde(default)]
    pub disabled: BTreeSet<String>,
    /// Explicit packaging selection by plugin id, independent of enablement.
    #[config_doc(
        map_key = "<plugin-id>",
        values(),
        value_type = "table",
        value_description = "Explicit source: kind = bundled, or kind = dynamic with an absolute path."
    )]
    #[serde(default)]
    pub sources: BTreeMap<String, PluginSourceOverride>,
    /// Provider/plugin-specific plugin configuration tables keyed by plugin id.
    #[config_doc(
        map_key = "<plugin-id>.<setting>",
        value_type = "any",
        value_description = "Plugin-specific setting owned by the target plugin."
    )]
    #[serde(default)]
    pub config: BTreeMap<String, toml::Value>,
}

impl Default for PluginConfig {
    fn default() -> Self {
        Self {
            default: PluginDefaultMode::Bundled,
            enabled: BTreeSet::new(),
            disabled: BTreeSet::new(),
            sources: BTreeMap::new(),
            config: BTreeMap::new(),
        }
    }
}

fn merge_reasoning_config(base: &ReasoningConfig, overlay: &ReasoningConfig) -> ReasoningConfig {
    ReasoningConfig {
        effort: overlay.effort.clone().or_else(|| base.effort.clone()),
        summary: overlay.summary.clone().or_else(|| base.summary.clone()),
        effort_values: if overlay.effort_values.is_empty() {
            base.effort_values.clone()
        } else {
            overlay.effort_values.clone()
        },
        summary_values: if overlay.summary_values.is_empty() {
            base.summary_values.clone()
        } else {
            overlay.summary_values.clone()
        },
        default_effort: overlay
            .default_effort
            .clone()
            .or_else(|| base.default_effort.clone()),
        default_summary: overlay
            .default_summary
            .clone()
            .or_else(|| base.default_summary.clone()),
        visible_summary_supported: overlay
            .visible_summary_supported
            .or(base.visible_summary_supported),
        raw_reasoning_supported: overlay
            .raw_reasoning_supported
            .or(base.raw_reasoning_supported),
    }
}

fn reasoning_capabilities_from_config(
    reasoning: &ReasoningConfig,
) -> Option<bcode_model::ModelReasoningInfo> {
    (!reasoning.effort_values.is_empty()
        || !reasoning.summary_values.is_empty()
        || reasoning.default_effort.is_some()
        || reasoning.default_summary.is_some()
        || reasoning.visible_summary_supported.is_some()
        || reasoning.raw_reasoning_supported.is_some())
    .then(|| bcode_model::ModelReasoningInfo {
        control: None,
        effort_values: reasoning.effort_values.clone(),
        default_effort: reasoning.default_effort.clone(),
        visible_summary_supported: reasoning.visible_summary_supported.unwrap_or_default(),
        summary_values: reasoning.summary_values.clone(),
        default_summary: reasoning.default_summary.clone(),
        raw_reasoning_supported: reasoning.raw_reasoning_supported.unwrap_or_default(),
        source: bcode_model::ModelReasoningCapabilitySource::ConfigOverride,
    })
}

fn insert_model_reasoning_settings(
    settings: &mut BTreeMap<String, String>,
    model_id: &str,
    reasoning: &bcode_model::ModelReasoningInfo,
) {
    if !reasoning.effort_values.is_empty() {
        settings.insert(
            format!("model_metadata.{model_id}.reasoning.effort_values"),
            reasoning.effort_values.join(","),
        );
    }
    if let Some(default_effort) = &reasoning.default_effort {
        settings.insert(
            format!("model_metadata.{model_id}.reasoning.default_effort"),
            default_effort.clone(),
        );
    }
    settings.insert(
        format!("model_metadata.{model_id}.reasoning.visible_summary_supported"),
        reasoning.visible_summary_supported.to_string(),
    );
    if !reasoning.summary_values.is_empty() {
        settings.insert(
            format!("model_metadata.{model_id}.reasoning.summary_values"),
            reasoning.summary_values.join(","),
        );
    }
    if let Some(default_summary) = &reasoning.default_summary {
        settings.insert(
            format!("model_metadata.{model_id}.reasoning.default_summary"),
            default_summary.clone(),
        );
    }
    settings.insert(
        format!("model_metadata.{model_id}.reasoning.raw_reasoning_supported"),
        reasoning.raw_reasoning_supported.to_string(),
    );
}

impl From<&PluginConfig> for PluginSelection {
    fn from(value: &PluginConfig) -> Self {
        Self {
            mode: match value.default {
                PluginDefaultMode::All => bcode_plugin_models::PluginSelectionMode::All,
                PluginDefaultMode::Bundled | PluginDefaultMode::None => {
                    bcode_plugin_models::PluginSelectionMode::Explicit
                }
            },
            enabled: value.enabled.clone(),
            disabled: value.disabled.clone(),
        }
    }
}

impl From<&BcodeConfig> for PluginSelection {
    fn from(value: &BcodeConfig) -> Self {
        plugin_selection_with_default_plugin_ids(value, std::iter::empty::<&str>())
    }
}

/// Resolve plugin selection using caller-provided distribution/bundle default plugin IDs.
#[must_use]
pub fn plugin_selection_with_default_plugin_ids<I, S>(
    value: &BcodeConfig,
    default_plugin_ids: I,
) -> PluginSelection
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut selection = PluginSelection::from(&value.plugins);
    let had_explicit_enabled_plugins = !selection.enabled.is_empty();
    let env_provider = provider_plugin_id_from_environment();
    let resolved_provider = value.resolved_model_selection().provider_plugin_id;
    let provider = env_provider
        .clone()
        .or_else(|| resolved_provider.clone())
        .unwrap_or_else(|| DEFAULT_MODEL_PROVIDER_PLUGIN_ID.to_string());

    if value.plugins.default == PluginDefaultMode::Bundled {
        for plugin_id in default_plugin_ids {
            enable_plugin_unless_disabled(&mut selection, plugin_id.as_ref());
        }
    }
    enable_default_model_provider_plugins(&mut selection);
    if !had_explicit_enabled_plugins {
        enable_plugin_unless_disabled(&mut selection, &provider);
    } else if let Some(env_provider) = env_provider {
        enable_plugin_unless_disabled(&mut selection, &env_provider);
    } else if let Some(resolved_provider) = resolved_provider {
        enable_plugin_unless_disabled(&mut selection, &resolved_provider);
    }
    selection
}

fn enable_default_model_provider_plugins(selection: &mut PluginSelection) {
    for plugin_id in DEFAULT_MODEL_PROVIDER_PLUGIN_IDS {
        enable_plugin_unless_disabled(selection, plugin_id);
    }
}

fn enable_plugin_unless_disabled(selection: &mut PluginSelection, plugin_id: &str) {
    if !selection.disabled.contains(plugin_id) {
        selection.enabled.insert(plugin_id.to_string());
    }
}

/// Errors returned by configuration and user state operations.
#[derive(Debug, Error)]
pub enum ConfigError {
    /// A file or directory operation failed.
    #[error("I/O error while reading {path}: {source}")]
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
    /// Configuration or state could not be validated, parsed, encoded, locked or updated, or
    /// conflicts with existing data.
    #[error("composition error: {message}")]
    Composition { message: String },
    #[error("unknown permission category: {0}")]
    UnknownPermissionCategory(String),
    #[error("unknown permission action: {0}")]
    UnknownPermissionAction(String),
    #[error(
        "removed shorthand tool ID at agent.{agent_id}.tools.{tool_id}; use exact tool ID {replacement} instead"
    )]
    RemovedShorthandToolId {
        agent_id: String,
        tool_id: String,
        replacement: &'static str,
    },
    #[error(
        "removed permission category at agent.{agent_id}.permission.{category}; use permission.{replacement} instead"
    )]
    RemovedPermissionCategory {
        agent_id: String,
        category: String,
        replacement: &'static str,
    },
}

fn validate_plugin_sources(config: &PluginConfig) -> Result<(), ConfigError> {
    for (plugin_id, source) in &config.sources {
        if plugin_id.trim().is_empty() {
            return Err(ConfigError::Composition {
                message: "plugins.sources requires a nonempty plugin id".to_owned(),
            });
        }
        if let PluginSourceOverride::Dynamic { path } = source
            && !path.is_absolute()
        {
            return Err(ConfigError::Composition {
                message: format!(
                    "plugins.sources.{plugin_id}: dynamic source requires an absolute path"
                ),
            });
        }
    }
    Ok(())
}

fn validate_config(config: &BcodeConfig) -> Result<(), ConfigError> {
    validate_plugin_sources(&config.plugins)?;
    if config.session_storage.maintenance_interval_secs == 0
        || config.session_storage.artifact_timeout_secs == 0
    {
        return Err(ConfigError::Composition { message: "session_storage maintenance_interval_secs and artifact_timeout_secs must be positive".to_owned() });
    }
    if config.session_storage.light_after_days == 0
        || config.session_storage.deep_after_days <= config.session_storage.light_after_days
    {
        return Err(ConfigError::Composition {
            message: "session_storage requires 0 < light_after_days < deep_after_days".to_owned(),
        });
    }
    if config.client.request_timeout_secs == 0 {
        return Err(ConfigError::Composition {
            message: "client.request_timeout_secs must be greater than zero".to_owned(),
        });
    }
    if config.model.compaction.proactive_threshold_percent == 0
        || config.model.compaction.proactive_threshold_percent > 100
    {
        return Err(ConfigError::Composition {
            message: "model.compaction.proactive_threshold_percent must be between 1 and 100"
                .to_owned(),
        });
    }
    for (model_id, policy) in &config.model.compaction.models {
        if policy
            .proactive_threshold_percent
            .is_some_and(|value| value == 0 || value > 100)
        {
            return Err(ConfigError::Composition {
                message: format!(
                    "model.compaction.models.{model_id}.proactive_threshold_percent must be between 1 and 100"
                ),
            });
        }
        if policy.proactive_threshold_tokens == Some(0) {
            return Err(ConfigError::Composition {
                message: format!(
                    "model.compaction.models.{model_id}.proactive_threshold_tokens must be greater than zero"
                ),
            });
        }
        if policy.keep_recent_tokens == Some(0) {
            return Err(ConfigError::Composition {
                message: format!(
                    "model.compaction.models.{model_id}.keep_recent_tokens must be greater than zero"
                ),
            });
        }
    }
    let mut visual_adapters = BTreeSet::new();
    for adapter in config
        .tui
        .visual_adapters
        .preferred
        .iter()
        .chain(&config.tui.visual_adapters.disabled)
    {
        let valid = adapter
            .split_once('/')
            .is_some_and(|(plugin_id, adapter_id)| {
                !plugin_id.is_empty()
                    && !adapter_id.is_empty()
                    && adapter.len() <= 512
                    && !adapter.chars().any(char::is_whitespace)
            });
        if !valid || !visual_adapters.insert(adapter) {
            return Err(ConfigError::Composition {
                message: format!(
                    "TUI visual adapter references must be unique `<plugin-id>/<adapter-id>` values: {adapter}"
                ),
            });
        }
    }
    for (agent_id, agent) in &config.agent {
        for tool_id in agent.tools.keys() {
            if let Some(replacement) = removed_shorthand_tool_replacement(tool_id) {
                return Err(ConfigError::RemovedShorthandToolId {
                    agent_id: agent_id.clone(),
                    tool_id: tool_id.clone(),
                    replacement,
                });
            }
        }
    }
    Ok(())
}

fn removed_shorthand_tool_replacement(tool_id: &str) -> Option<&'static str> {
    match tool_id {
        "bash" | "command" => Some("shell.run"),
        "read" => Some("filesystem.read"),
        "grep" => Some("filesystem.grep"),
        "find" => Some("filesystem.find"),
        "ls" => Some("filesystem.list"),
        "stat" => Some("filesystem.stat"),
        "write" => Some("filesystem.write"),
        "edit" => Some("filesystem.edit"),
        "worktree.read" => Some("worktree.list"),
        _ => None,
    }
}

fn validate_removed_permission_categories(value: &toml::Value) -> Result<(), ConfigError> {
    let Some(agents) = value.get("agent").and_then(toml::Value::as_table) else {
        return Ok(());
    };
    for (agent_id, agent) in agents {
        let Some(permission) = agent.get("permission").and_then(toml::Value::as_table) else {
            continue;
        };
        if permission.contains_key("bash") {
            return Err(ConfigError::RemovedPermissionCategory {
                agent_id: agent_id.clone(),
                category: "bash".to_string(),
                replacement: "command",
            });
        }
    }
    Ok(())
}

fn validate_config_value(value: toml::Value, context: &str) -> Result<BcodeConfig, ConfigError> {
    if value.get("auth_pool_config").is_some() {
        return Err(ConfigError::Composition { message: "auth_pool_config requires a file-backed configuration layer; unresolved references are not accepted in inline or transported configuration".to_owned() });
    }
    validate_removed_permission_categories(&value)?;
    let config = value
        .try_into()
        .map_err(|source| ConfigError::Composition {
            message: format!("failed to deserialize {context}: {source}"),
        })?;
    validate_config(&config)?;
    Ok(config)
}

/// Upsert a permission rule under `[agent.<agent_id>.permission.<category>]` in
/// the runtime permissions state file.
///
/// Runtime rules live in `$BCODE_STATE_DIR/permissions.toml` (or the XDG state
/// directory; `$BCODE_PERMISSIONS_STATE` names a different file) rather than
/// `bcode.toml`, so declarative configuration (for example a read-only
/// Nix-managed `bcode.toml`) is never touched. When merged
/// at load time, state-file rules win over same-pattern rules declared in
/// `bcode.toml`.
///
/// `category` must be one of `command`, `read`, `write`, `edit`, or `web`.
/// `action` must be one of `allow`, `ask`, or `deny`.
///
/// # Errors
///
/// Returns an error when the state file cannot be read, the category or action
/// is unknown, or the updated file cannot be written.
pub fn upsert_agent_permission_rule(
    agent_id: &str,
    category: &str,
    pattern: String,
    action: &str,
) -> Result<PathBuf, ConfigError> {
    let action = parse_action(action)?;
    update_permissions_state(|agents| {
        insert_agent_permission_rule(agents, agent_id, category, pattern, action)
    })
}

/// Configure OpenAI-compatible provider (`OpenAI`, xAI/Grok, etc.) authentication
/// backed by an `sshenv` vault.
///
/// Rewrites the file, losing settings; see [`set_openai_compatible_sshenv_auth_method`].
///
/// # Errors
///
/// Returns an error when the config cannot be read, updated, or written.
pub fn set_openai_sshenv_auth(
    profile: String,
    vault: PathBuf,
    model_id: Option<String>,
) -> Result<PathBuf, ConfigError> {
    set_openai_sshenv_auth_mode(profile, vault, model_id, AuthMode::ApiKey)
}

/// Configure OpenAI-compatible provider authentication mode backed by an `sshenv` vault.
///
/// Rewrites the file, losing settings; see [`set_openai_compatible_sshenv_auth_method`].
///
/// # Errors
///
/// Returns an error when the config cannot be read, updated, or written.
pub fn set_openai_sshenv_auth_mode(
    profile: String,
    vault: PathBuf,
    model_id: Option<String>,
    mode: AuthMode,
) -> Result<PathBuf, ConfigError> {
    set_openai_compatible_sshenv_auth_mode("openai", profile, vault, model_id, mode, None)
}

/// Configure an OpenAI-compatible provider auth profile backed by an `sshenv` vault.
///
/// Rewrites the file, losing settings; see [`set_openai_compatible_sshenv_auth_method`].
///
/// # Errors
///
/// Returns an error when the config cannot be read, updated, or written.
pub fn set_openai_compatible_sshenv_auth_mode(
    provider: &str,
    profile: String,
    vault: PathBuf,
    model_id: Option<String>,
    mode: AuthMode,
    base_url: Option<&str>,
) -> Result<PathBuf, ConfigError> {
    let method = auth_mode_setting(&mode);
    set_openai_compatible_sshenv_auth_method(OpenAiCompatibleAuthConfigUpdate {
        provider,
        profile,
        vault,
        model_id,
        mode,
        method,
        base_url,
    })
}

/// Options for writing OpenAI-compatible provider configuration after enrollment.
pub struct OpenAiCompatibleAuthConfigUpdate<'a> {
    /// Provider ID registered by the OpenAI-compatible plugin.
    pub provider: &'a str,
    /// Auth profile to select.
    pub profile: String,
    /// Credential vault path.
    pub vault: PathBuf,
    /// Optional model selection.
    pub model_id: Option<String>,
    /// Provider auth mode.
    pub mode: AuthMode,
    /// Registered auth method ID.
    pub method: &'a str,
    /// Optional provider API base URL.
    pub base_url: Option<&'a str>,
}

/// Configure an OpenAI-compatible provider auth profile with a registered auth method.
///
/// Writes to `BCODE_CONFIG`, else `bcode.toml` in [`default_config_dir`]. The whole file is
/// rewritten: comments are lost and, unless the file has `contexts`, so are many settings, such
/// as `daemon`, `worktree`, `tools.shell`, `auth.pools`, `auth.bindings` and model profiles'
/// `auth_pool`.
///
/// # Errors
///
/// Returns an error when the config cannot be read, updated, or written.
pub fn set_openai_compatible_sshenv_auth_method(
    options: OpenAiCompatibleAuthConfigUpdate<'_>,
) -> Result<PathBuf, ConfigError> {
    let OpenAiCompatibleAuthConfigUpdate {
        provider,
        profile,
        vault,
        model_id,
        mode,
        method,
        base_url,
    } = options;
    update_writable_config(|config| {
        let vault_setting = vault.display().to_string();
        let mode_setting = auth_mode_setting(&mode);
        config
            .plugins
            .enabled
            .insert("bcode.openai-compatible".to_string());
        config.model.provider_plugin_id = Some("bcode.openai-compatible".to_string());
        // xAI and other OpenAI-compatibles reuse the same plugin ID + service
        if let Some(model_id) = model_id {
            config.model.model_id = Some(model_id);
        }
        let auth_map = openai_compatible_auth_map(provider, &mode);
        if provider == "openai" {
            config.auth.openai = Some(AuthProviderConfig {
                backend: "sshenv".to_string(),
                mode,
                profile: profile.clone(),
                vault: Some(vault),
            });
        }
        let mut settings = BTreeMap::new();
        settings.insert("provider".to_string(), provider.to_string());
        settings.insert("profile".to_string(), profile.clone());
        settings.insert("vault".to_string(), vault_setting);
        settings.insert("mode".to_string(), mode_setting.to_string());
        if let Some(base_url) = base_url {
            settings.insert("base_url".to_string(), base_url.to_string());
        }
        config.auth.profiles.insert(
            profile.clone(),
            AuthProfileConfig {
                backend: "sshenv".to_string(),
                provider_id: Some(provider.to_string()),
                owner_plugin_id: Some("bcode.openai-compatible".to_string()),
                scheme: Some(method.to_string()),
                map: auth_map,
                settings,
            },
        );
        if let Some(model_id) = config.model.model_id.clone() {
            config
                .model
                .profiles
                .entry(profile.clone())
                .or_insert_with(|| ModelProfileConfig {
                    display_name: None,
                    provider_plugin_id: "bcode.openai-compatible".to_string(),
                    model_id: Some(model_id),
                    auth_profile: Some(profile),
                    auth_pool: None,
                    settings: BTreeMap::new(),
                    reasoning: ReasoningConfig::default(),
                    request: BTreeMap::new(),
                });
        }
        Ok(())
    })
}

/// Configure an `OpenAI` `ChatGPT` subscription auth profile and add it to a failover auth pool.
///
/// The pool is saved only if the file has `contexts`. Rewrites the file, losing settings; see
/// [`set_openai_compatible_sshenv_auth_method`].
///
/// # Errors
///
/// Returns an error when the config cannot be read, updated, or written.
pub fn add_openai_chatgpt_subscription_auth(
    pool: &str,
    profile: &str,
    vault: &Path,
    model_id: Option<String>,
) -> Result<PathBuf, ConfigError> {
    update_writable_config(|config| {
        let vault_setting = vault.display().to_string();
        config
            .plugins
            .enabled
            .insert("bcode.openai-compatible".to_string());
        config.model.provider_plugin_id = Some("bcode.openai-compatible".to_string());
        if let Some(model_id) = model_id {
            config.model.model_id = Some(model_id);
        }
        let mut settings = BTreeMap::new();
        settings.insert("provider".to_string(), "openai".to_string());
        settings.insert("profile".to_string(), profile.to_string());
        settings.insert("vault".to_string(), vault_setting);
        settings.insert("mode".to_string(), "chatgpt".to_string());
        config.auth.profiles.insert(
            profile.to_string(),
            AuthProfileConfig {
                backend: "sshenv".to_string(),
                provider_id: Some("openai".to_owned()),
                owner_plugin_id: Some("bcode.openai-compatible".to_owned()),
                scheme: Some("chatgpt".to_string()),
                map: openai_compatible_auth_map("openai", &AuthMode::ChatGpt),
                settings,
            },
        );
        let auth_pool = config
            .auth
            .pools
            .entry(pool.to_string())
            .or_insert_with(|| AuthPoolConfig {
                automatic_provider: None,
                automatic_group: None,
                provider_plugin_id: Some("bcode.openai-compatible".to_string()),
                strategy: AuthPoolStrategy::Failover,
                preferred_profile: None,
                profiles: Vec::new(),
                priming: AuthPoolPrimingConfig::default(),
                quota: AuthPoolQuotaConfig::default(),
            });
        auth_pool.provider_plugin_id = Some("bcode.openai-compatible".to_string());
        auth_pool.strategy = AuthPoolStrategy::Failover;
        if !auth_pool
            .profiles
            .iter()
            .any(|candidate| candidate == profile)
        {
            auth_pool.profiles.push(profile.to_string());
        }
        if let Some(model_id) = config.model.model_id.clone() {
            config
                .model
                .profiles
                .entry(pool.to_string())
                .and_modify(|model_profile| {
                    model_profile.auth_profile = None;
                    model_profile.auth_pool = Some(pool.to_string());
                })
                .or_insert_with(|| ModelProfileConfig {
                    display_name: None,
                    provider_plugin_id: "bcode.openai-compatible".to_string(),
                    model_id: Some(model_id),
                    auth_profile: None,
                    auth_pool: Some(pool.to_string()),
                    settings: BTreeMap::new(),
                    reasoning: ReasoningConfig::default(),
                    request: BTreeMap::new(),
                });
        }
        Ok(())
    })
}

fn openai_compatible_auth_map(
    provider: &str,
    mode: &AuthMode,
) -> BTreeMap<String, AuthCredentialMapping> {
    match mode {
        AuthMode::ApiKey => BTreeMap::from([(
            "api_key".to_string(),
            AuthCredentialMapping {
                env: Some(match provider {
                    "xai" | "grok" => "BCODE_XAI_API_KEY".to_string(),
                    _ => "BCODE_OPENAI_API_KEY".to_string(),
                }),
                key: None,
            },
        )]),
        AuthMode::ChatGpt => BTreeMap::from([
            (
                "access_token".to_string(),
                AuthCredentialMapping {
                    env: Some("BCODE_OPENAI_CODEX_ACCESS_TOKEN".to_string()),
                    key: None,
                },
            ),
            (
                "refresh_token".to_string(),
                AuthCredentialMapping {
                    env: Some("BCODE_OPENAI_CODEX_REFRESH_TOKEN".to_string()),
                    key: None,
                },
            ),
            (
                "id_token".to_string(),
                AuthCredentialMapping {
                    env: Some("BCODE_OPENAI_CODEX_ID_TOKEN".to_string()),
                    key: None,
                },
            ),
            (
                "expires_at".to_string(),
                AuthCredentialMapping {
                    env: Some("BCODE_OPENAI_CODEX_EXPIRES_AT".to_string()),
                    key: None,
                },
            ),
            (
                "account_id".to_string(),
                AuthCredentialMapping {
                    env: Some("BCODE_OPENAI_CODEX_ACCOUNT_ID".to_string()),
                    key: None,
                },
            ),
        ]),
    }
}

const fn auth_mode_setting(mode: &AuthMode) -> &'static str {
    match mode {
        AuthMode::ApiKey => "api_key",
        AuthMode::ChatGpt => "chatgpt",
    }
}

/// Configure a generic Bedrock model profile using AWS's default credential chain.
///
/// Rewrites the file, losing settings; see [`set_openai_compatible_sshenv_auth_method`].
///
/// # Errors
///
/// Returns an error when the config cannot be read, updated, or written.
pub fn set_bedrock_model_profile(
    profile: &str,
    model_id: String,
    aws_profile: Option<String>,
    region: Option<String>,
    endpoint_url: Option<&str>,
    model_ids: &[String],
) -> Result<PathBuf, ConfigError> {
    update_writable_config(|config| {
        config.plugins.enabled.insert("bcode.bedrock".to_string());
        config.model.profile = Some(profile.to_string());
        config.model.provider_plugin_id = Some("bcode.bedrock".to_string());
        config.model.model_id = Some(model_id.clone());
        let auth_profile = format!("{profile}-aws");
        let mut settings = BTreeMap::new();
        if let Some(region) = region.clone() {
            settings.insert("region".to_string(), region);
        }
        if let Some(endpoint_url) = endpoint_url {
            settings.insert("endpoint_url".to_string(), endpoint_url.to_string());
        }
        if !model_ids.is_empty() {
            settings.insert("models".to_string(), model_ids.join(","));
        }
        config.model.profiles.insert(
            profile.to_string(),
            ModelProfileConfig {
                display_name: None,
                provider_plugin_id: "bcode.bedrock".to_string(),
                model_id: Some(model_id),
                auth_profile: Some(auth_profile.clone()),
                auth_pool: None,
                settings,
                reasoning: ReasoningConfig::default(),
                request: BTreeMap::new(),
            },
        );
        let mut auth_settings = BTreeMap::new();
        if let Some(aws_profile) = aws_profile {
            auth_settings.insert("profile".to_string(), aws_profile);
        }
        if let Some(region) = region {
            auth_settings.insert("region".to_string(), region);
        }
        config.auth.profiles.insert(
            auth_profile,
            AuthProfileConfig {
                backend: "aws_default_chain".to_string(),
                provider_id: None,
                owner_plugin_id: None,
                scheme: Some("aws_default_chain".to_string()),
                settings: auth_settings,
                ..AuthProfileConfig::default()
            },
        );
        Ok(())
    })
}

fn update_writable_config(
    update: impl FnOnce(&mut BcodeConfig) -> Result<(), ConfigError>,
) -> Result<PathBuf, ConfigError> {
    let path = writable_config_path();
    let mut config = if path.exists() {
        read_config(&path)?
    } else {
        BcodeConfig::default()
    };
    update(&mut config)?;
    if let Some(parent) = path.parent() {
        bcode_confined_fs::create_private_dir_all(parent).map_err(|source| ConfigError::Io {
            path: parent.to_path_buf(),
            source,
        })?;
    }
    std::fs::write(&path, config_to_toml(&config)).map_err(|source| ConfigError::Io {
        path: path.clone(),
        source,
    })?;
    Ok(path)
}

mod auth_enrollment;
mod auth_pool_reconciliation;
pub use auth_enrollment::publish_auth_enrollment;
pub use auth_pool_reconciliation::publish_auth_pool_reconciliation;

pub mod account_settings;

/// Non-secret runtime subscription registry for provider logins that should not mutate declarative config.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeAuthSubscriptions {
    #[serde(default)]
    pub pools: BTreeMap<String, RuntimeAuthSubscriptionPool>,
    /// Runtime provider-to-profile bindings used only when no declarative binding/profile exists.
    #[serde(default)]
    pub bindings: BTreeMap<String, RuntimeAuthBinding>,
    /// Runtime auth profile metadata. Secret values remain in the vault.
    #[serde(default)]
    pub profiles: BTreeMap<String, RuntimeAuthProfile>,
}

/// Non-secret runtime provider binding.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeAuthBinding {
    pub profile: String,
    pub owner_plugin_id: String,
}

/// Non-secret runtime auth profile metadata.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeAuthProfile {
    pub provider_id: String,
    pub owner_plugin_id: String,
    pub backend: String,
    pub scheme: String,
    pub storage_profile: String,
    pub vault: PathBuf,
    #[serde(default)]
    pub map: BTreeMap<String, AuthCredentialMapping>,
    /// Host-owned device-seal policy selection.
    #[serde(default)]
    pub device_seal: Option<String>,
}

/// Runtime subscriptions associated with one logical auth pool.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeAuthSubscriptionPool {
    /// Explicit managed-default compatibility group; absence means manual.
    #[serde(default)]
    pub automatic_group: Option<String>,
    #[serde(default)]
    pub provider_plugin_id: Option<String>,
    /// Provider ID associated with this pool.
    #[serde(default)]
    pub provider_id: Option<String>,
    /// Plugin that owns the provider registration.
    #[serde(default)]
    pub owner_plugin_id: Option<String>,
    /// Interactive preferred profile override. Secret values remain in the vault.
    #[serde(default)]
    pub preferred_profile: Option<String>,
    #[serde(default)]
    pub profiles: Vec<RuntimeAuthSubscriptionProfile>,
}

/// Runtime subscription profile metadata. Secret values remain in the auth vault.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeAuthSubscriptionProfile {
    pub auth_profile: String,
    pub storage_profile: String,
    pub vault: PathBuf,
    pub provider: String,
    pub scheme: String,
    /// Plugin that owns this runtime profile when known.
    #[serde(default)]
    pub owner_plugin_id: Option<String>,
    /// Canonical credential-to-vault mapping for this subscription.
    #[serde(default)]
    pub map: BTreeMap<String, AuthCredentialMapping>,
    /// Host-owned device-seal policy selection.
    #[serde(default)]
    pub device_seal: Option<String>,
}

/// Return the runtime auth subscription registry path.
#[must_use]
pub fn runtime_auth_subscriptions_path() -> PathBuf {
    if let Ok(path) = env::var("BCODE_AUTH_SUBSCRIPTIONS") {
        return PathBuf::from(path);
    }
    default_state_dir().join("auth").join("subscriptions.json")
}

/// Acquire exclusive registry ownership before reading state for mutation.
fn lock_auth_subscriptions(path: &Path) -> Result<fs::File, ConfigError> {
    lock_auth_subscriptions_with_wait(path, false)
}

fn lock_auth_subscriptions_with_wait(path: &Path, wait: bool) -> Result<fs::File, ConfigError> {
    let parent = path.parent().ok_or_else(|| ConfigError::Composition {
        message: "auth registry requires a parent directory".to_owned(),
    })?;
    bcode_confined_fs::create_private_dir_all(parent).map_err(|source| ConfigError::Io {
        path: parent.to_path_buf(),
        source,
    })?;
    let lock_path = path.with_extension("lock");
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .map_err(|source| ConfigError::Io {
            path: lock_path.clone(),
            source,
        })?;
    if wait {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            match file.try_lock() {
                Ok(()) => break,
                Err(std::fs::TryLockError::WouldBlock) if std::time::Instant::now() < deadline => {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                Err(error) => {
                    return Err(ConfigError::Composition {
                        message: format!("auth registry cannot be locked: {error}"),
                    });
                }
            }
        }
    } else {
        file.try_lock().map_err(|error| ConfigError::Composition {
            message: format!("auth registry is busy or cannot be locked: {error}"),
        })?;
    }
    Ok(file)
}

// Defaulted fields may be added, but no supplied field or value may disappear on write.
fn auth_registry_representation_preserved(
    original: &serde_json::Value,
    supported: &serde_json::Value,
) -> bool {
    match (original, supported) {
        (serde_json::Value::Object(original), serde_json::Value::Object(supported)) => {
            original.iter().all(|(key, value)| {
                supported
                    .get(key)
                    .is_some_and(|known| auth_registry_representation_preserved(value, known))
            })
        }
        (serde_json::Value::Array(original), serde_json::Value::Array(supported)) => {
            original.len() == supported.len()
                && original
                    .iter()
                    .zip(supported)
                    .all(|(value, known)| auth_registry_representation_preserved(value, known))
        }
        _ => original == supported,
    }
}

fn read_auth_subscriptions_for_update(
    path: &Path,
) -> Result<RuntimeAuthSubscriptions, ConfigError> {
    use std::io::Read as _;

    const MAX_REGISTRY_BYTES: u64 = 8 * 1024 * 1024;
    match fs::File::open(path) {
        Ok(file) => {
            let invalid = || ConfigError::Composition {
                message: "auth registry is invalid or unsupported; existing state preserved"
                    .to_owned(),
            };
            let mut bytes = Vec::new();
            file.take(MAX_REGISTRY_BYTES + 1)
                .read_to_end(&mut bytes)
                .map_err(|source| ConfigError::Io {
                    path: path.to_path_buf(),
                    source,
                })?;
            if bytes.len() as u64 > MAX_REGISTRY_BYTES {
                return Err(ConfigError::Composition {
                    message:
                        "auth registry exceeds the supported read bound; existing state preserved"
                            .to_owned(),
                });
            }
            let original: serde_json::Value =
                serde_json::from_slice(&bytes).map_err(|_| invalid())?;
            let registry: RuntimeAuthSubscriptions =
                serde_json::from_value(original.clone()).map_err(|_| invalid())?;
            let supported = serde_json::to_value(&registry).map_err(|_| invalid())?;
            if !auth_registry_representation_preserved(&original, &supported) {
                return Err(invalid());
            }
            Ok(registry)
        }
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => {
            match fs::symlink_metadata(path) {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    Ok(RuntimeAuthSubscriptions::default())
                }
                _ => Err(ConfigError::Io {
                    path: path.to_path_buf(),
                    source,
                }),
            }
        }
        Err(source) => Err(ConfigError::Io {
            path: path.to_path_buf(),
            source,
        }),
    }
}

/// Read runtime authentication metadata without concealing damaged or unsupported state.
///
/// A missing file represents an unenrolled installation. Reads are bounded and never create,
/// repair, or rewrite metadata. Enrollment must use this rather than the best-effort loader.
///
/// # Errors
/// Returns an error for unreadable, malformed, oversized, or unsupported metadata.
pub fn try_load_runtime_auth_subscriptions() -> Result<RuntimeAuthSubscriptions, ConfigError> {
    read_auth_subscriptions_for_update(&runtime_auth_subscriptions_path())
}

/// Load runtime auth subscriptions from user state.
///
/// A missing, unreadable or malformed file yields an empty registry.
#[must_use]
pub fn load_runtime_auth_subscriptions() -> RuntimeAuthSubscriptions {
    let path = runtime_auth_subscriptions_path();
    let Ok(contents) = fs::read_to_string(path) else {
        return RuntimeAuthSubscriptions::default();
    };
    serde_json::from_str(&contents).unwrap_or_default()
}

/// Register a runtime auth subscription without mutating declarative config.
///
/// # Errors
///
/// Returns an error when plugin ownership is missing, the auth profile, storage
/// profile, provider, or scheme is empty, an existing profile, pool, or pool
/// member conflicts, or the registry cannot be locked, read, or written.
pub fn register_runtime_auth_subscription(
    pool: &str,
    profile: RuntimeAuthSubscriptionProfile,
) -> Result<PathBuf, ConfigError> {
    let owner_plugin_id =
        profile
            .owner_plugin_id
            .clone()
            .ok_or_else(|| ConfigError::Composition {
                message: "runtime auth subscription requires plugin ownership".to_owned(),
            })?;
    if profile.auth_profile.trim().is_empty()
        || profile.storage_profile.trim().is_empty()
        || profile.provider.trim().is_empty()
        || profile.scheme.trim().is_empty()
    {
        return Err(ConfigError::Composition {
            message: "runtime auth subscription requires non-empty profile, storage profile, provider, and scheme"
                .to_owned(),
        });
    }
    let runtime_profile = RuntimeAuthProfile {
        provider_id: profile.provider.clone(),
        owner_plugin_id,
        backend: "sshenv".to_owned(),
        scheme: profile.scheme.clone(),
        storage_profile: profile.storage_profile.clone(),
        vault: profile.vault.clone(),
        map: profile.map.clone(),
        device_seal: profile.device_seal.clone(),
    };
    let path = runtime_auth_subscriptions_path();
    let _lock = lock_auth_subscriptions(&path)?;
    let mut registry = read_auth_subscriptions_for_update(&path)?;
    if let Some(existing) = registry.profiles.get(&profile.auth_profile)
        && existing != &runtime_profile
    {
        return Err(ConfigError::Composition {
            message: format!(
                "runtime auth profile '{}' ownership conflicts with existing metadata",
                profile.auth_profile
            ),
        });
    }
    registry
        .profiles
        .insert(profile.auth_profile.clone(), runtime_profile);
    let pool_entry =
        registry
            .pools
            .entry(pool.to_string())
            .or_insert_with(|| RuntimeAuthSubscriptionPool {
                automatic_group: None,
                provider_plugin_id: profile.owner_plugin_id.clone(),
                provider_id: Some(profile.provider.clone()),
                owner_plugin_id: profile.owner_plugin_id.clone(),
                preferred_profile: None,
                profiles: Vec::new(),
            });
    if [
        pool_entry.provider_plugin_id.as_ref(),
        pool_entry.owner_plugin_id.as_ref(),
    ]
    .into_iter()
    .flatten()
    .any(|owner| Some(owner) != profile.owner_plugin_id.as_ref())
        || pool_entry
            .provider_id
            .as_ref()
            .is_some_and(|provider| provider != &profile.provider)
    {
        return Err(ConfigError::Composition {
            message: "runtime authentication pool ownership conflicts with enrollment; existing metadata preserved".to_owned(),
        });
    }
    pool_entry
        .provider_plugin_id
        .clone_from(&profile.owner_plugin_id);
    pool_entry.provider_id = Some(profile.provider.clone());
    pool_entry
        .owner_plugin_id
        .clone_from(&profile.owner_plugin_id);
    if let Some(existing) = pool_entry
        .profiles
        .iter_mut()
        .find(|existing| existing.auth_profile == profile.auth_profile)
    {
        if existing != &profile {
            return Err(ConfigError::Composition {
                message: "runtime authentication pool member conflicts with enrollment; existing metadata preserved".to_owned(),
            });
        }
    } else {
        pool_entry.profiles.push(profile);
    }
    write_runtime_auth_subscriptions(&path, &registry)?;
    Ok(path)
}

/// Register non-secret runtime auth profile metadata, binding the provider only if unbound.
///
/// Adding another account preserves the existing primary selection. Selecting a different
/// primary account is a separate operation, never an implicit enrollment side effect.
/// Declarative profiles and bindings are never modified by this operation and take precedence
/// during resolution.
///
/// # Errors
///
/// Returns an error when ownership is incomplete, an existing runtime entry conflicts, or the
/// runtime metadata file cannot be locked, read, or written.
pub fn register_runtime_auth_profile(
    profile_name: &str,
    profile: RuntimeAuthProfile,
) -> Result<PathBuf, ConfigError> {
    if profile_name.trim().is_empty()
        || profile.provider_id.trim().is_empty()
        || profile.owner_plugin_id.trim().is_empty()
    {
        return Err(ConfigError::Composition {
            message: "runtime auth profile requires non-empty profile, provider, and plugin IDs"
                .to_string(),
        });
    }
    let path = runtime_auth_subscriptions_path();
    let _lock = lock_auth_subscriptions(&path)?;
    let mut registry = read_auth_subscriptions_for_update(&path)?;
    if let Some(existing) = registry.profiles.get(profile_name)
        && existing != &profile
    {
        return Err(ConfigError::Composition {
            message: format!(
                "runtime auth profile '{profile_name}' ownership conflicts with existing metadata"
            ),
        });
    }
    if let Some(existing) = registry.bindings.get(&profile.provider_id)
        && existing.owner_plugin_id != profile.owner_plugin_id
    {
        return Err(ConfigError::Composition {
            message: format!(
                "runtime auth binding '{}' conflicts with existing metadata",
                profile.provider_id
            ),
        });
    }
    registry
        .bindings
        .entry(profile.provider_id.clone())
        .or_insert_with(|| RuntimeAuthBinding {
            profile: profile_name.to_string(),
            owner_plugin_id: profile.owner_plugin_id.clone(),
        });
    registry.profiles.insert(profile_name.to_string(), profile);
    write_runtime_auth_subscriptions(&path, &registry)?;
    Ok(path)
}

/// Outcome of removing one runtime auth profile's metadata.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RuntimeAuthProfileRemoval {
    /// Whether a top-level runtime profile entry was removed.
    pub removed_profile: bool,
    /// Provider IDs whose runtime binding pointed at the profile and was removed.
    pub removed_bindings: Vec<String>,
    /// Pools the profile was removed from as a member.
    pub removed_from_pools: Vec<String>,
    /// Owned runtime pools whose preference referenced the forgotten profile.
    pub cleared_preferences: Vec<String>,
}

impl RuntimeAuthProfileRemoval {
    /// Return whether any runtime metadata changed.
    #[must_use]
    pub const fn changed(&self) -> bool {
        self.removed_profile
            || !self.removed_bindings.is_empty()
            || !self.removed_from_pools.is_empty()
            || !self.cleared_preferences.is_empty()
    }
}

/// Remove every runtime metadata reference to one auth profile owned by `owner_plugin_id`.
///
/// This forgets the profile entry, any provider binding that selects it, its membership in
/// every runtime pool, and a pool preference that names it. Pools left with no members are
/// dropped. Declarative configuration is never modified, and vault secrets are not touched;
/// callers delete credentials through the ownership-checked vault lifecycle first.
///
/// Entries recorded under a different plugin owner are left in place and reported as unchanged
/// so one plugin cannot forget another plugin's registrations.
///
/// # Errors
///
/// Returns an error when the runtime metadata file cannot be locked, read, or written.
pub fn remove_runtime_auth_profile(
    profile_name: &str,
    owner_plugin_id: &str,
) -> Result<RuntimeAuthProfileRemoval, ConfigError> {
    let path = runtime_auth_subscriptions_path();
    let _lock = lock_auth_subscriptions(&path)?;
    let mut registry = read_auth_subscriptions_for_update(&path)?;
    let removal = remove_runtime_auth_profile_from(&mut registry, profile_name, owner_plugin_id);
    if removal.changed() {
        write_runtime_auth_subscriptions(&path, &registry)?;
    }
    Ok(removal)
}

/// Remove owned runtime references from a caller-owned snapshot without I/O.
///
/// Declarative configuration and entries owned by other plugins are untouched.
pub fn remove_runtime_auth_profile_from(
    registry: &mut RuntimeAuthSubscriptions,
    profile_name: &str,
    owner_plugin_id: &str,
) -> RuntimeAuthProfileRemoval {
    let mut removal = RuntimeAuthProfileRemoval::default();
    if registry
        .profiles
        .get(profile_name)
        .is_some_and(|profile| profile.owner_plugin_id == owner_plugin_id)
    {
        registry.profiles.remove(profile_name);
        removal.removed_profile = true;
    }
    let bound_providers = registry
        .bindings
        .iter()
        .filter(|(_, binding)| {
            binding.profile == profile_name && binding.owner_plugin_id == owner_plugin_id
        })
        .map(|(provider_id, _)| provider_id.clone())
        .collect::<Vec<_>>();
    for provider_id in &bound_providers {
        registry.bindings.remove(provider_id);
    }
    removal.removed_bindings = bound_providers;
    let mut emptied_pools = Vec::new();
    for (pool_name, pool) in &mut registry.pools {
        let owned = |member: &RuntimeAuthSubscriptionProfile| {
            member
                .owner_plugin_id
                .as_deref()
                .or(pool.owner_plugin_id.as_deref())
                .or(pool.provider_plugin_id.as_deref())
                == Some(owner_plugin_id)
        };
        let before = pool.profiles.len();
        pool.profiles
            .retain(|member| member.auth_profile != profile_name || !owned(member));
        let removed_member = pool.profiles.len() != before;
        let owned_pool = pool
            .owner_plugin_id
            .as_deref()
            .or(pool.provider_plugin_id.as_deref())
            == Some(owner_plugin_id);
        if (removed_member || owned_pool) && pool.preferred_profile.as_deref() == Some(profile_name)
        {
            pool.preferred_profile = None;
            removal.cleared_preferences.push(pool_name.clone());
        }
        if removed_member {
            removal.removed_from_pools.push(pool_name.clone());
            if pool.profiles.is_empty() {
                emptied_pools.push(pool_name.clone());
            }
        }
    }
    for pool_name in emptied_pools {
        registry.pools.remove(&pool_name);
    }
    removal
}

/// Persist an interactive preferred profile for an auth pool without changing declarative config.
///
/// A `profile` of `None` clears the preference.
///
/// # Errors
///
/// Returns an error when the pool ID is empty, the pool/profile is unknown, configuration
/// cannot be loaded, or runtime metadata cannot be locked, read, or written.
pub fn set_runtime_auth_pool_preference(
    pool: &str,
    profile: Option<&str>,
) -> Result<PathBuf, ConfigError> {
    if pool.trim().is_empty() {
        return Err(ConfigError::Composition {
            message: "auth pool preference requires a non-empty pool ID".to_owned(),
        });
    }
    let config = load_config()?;
    let path = runtime_auth_subscriptions_path();
    let _lock = lock_auth_subscriptions(&path)?;
    let mut registry = read_auth_subscriptions_for_update(&path)?;
    update_runtime_auth_pool_preference(&config, &mut registry, pool, profile)?;
    write_runtime_auth_subscriptions(&path, &registry)?;
    Ok(path)
}

/// Validate and update a preference in caller-owned subscription state.
///
/// Performs no configuration loading or persistence. The caller owns committing the
/// updated registry and coordinating provider-auth routing state. A `profile` of `None` clears
/// the preference.
///
/// # Errors
///
/// Returns an error for an empty or unknown pool or a profile outside that pool.
/// The supplied registry is unchanged on error.
pub fn update_runtime_auth_pool_preference(
    config: &BcodeConfig,
    registry: &mut RuntimeAuthSubscriptions,
    pool: &str,
    profile: Option<&str>,
) -> Result<(), ConfigError> {
    if pool.trim().is_empty() {
        return Err(ConfigError::Composition {
            message: "auth pool preference requires a non-empty pool ID".to_owned(),
        });
    }
    let mut known_profiles = config
        .auth
        .pools
        .get(pool)
        .map_or_default(|entry| entry.profiles.clone());
    if let Some(runtime_pool) = registry.pools.get(pool) {
        known_profiles.extend(
            runtime_pool
                .profiles
                .iter()
                .map(|entry| entry.auth_profile.clone()),
        );
    }
    known_profiles.sort();
    known_profiles.dedup();
    if known_profiles.is_empty() {
        return Err(ConfigError::Composition {
            message: format!("auth pool '{pool}' is not declared or registered"),
        });
    }
    if let Some(profile) = profile
        && !known_profiles.iter().any(|known| known == profile)
    {
        return Err(ConfigError::Composition {
            message: format!("auth profile '{profile}' is not a member of pool '{pool}'"),
        });
    }
    let entry = registry.pools.entry(pool.to_owned()).or_default();
    entry.preferred_profile = profile.map(str::to_owned);
    Ok(())
}

/// Non-secret effective auth-pool order and preference source.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EffectiveAuthPoolOrder {
    /// Profiles in effective routing order.
    pub profiles: Vec<String>,
    /// Effective preferred profile.
    pub preferred_profile: Option<String>,
    /// Preference source label: `interactive_state`, `declarative`, `selected_profile`, or `pool_order`.
    pub preference_source: Option<String>,
    /// Conflicting automatic pools, or an invalid persisted/configured preference, surfaced
    /// without guessing.
    pub degraded_reason: Option<String>,
}

fn automatic_pool_conflict(
    config: &BcodeConfig,
    registry: &RuntimeAuthSubscriptions,
    pool: &str,
) -> Option<String> {
    let declared = config.auth.pools.get(pool);
    let runtime = registry.pools.get(pool);
    let automatic = declared
        .and_then(|entry| entry.automatic_group.as_deref())
        .zip(declared.and_then(|entry| entry.automatic_provider.as_deref()))
        .zip(declared.and_then(|entry| entry.provider_plugin_id.as_deref()))
        .map(|((group, provider), owner)| (group, provider, owner))
        .or_else(|| {
            runtime.and_then(|entry| {
                Some((
                    entry.automatic_group.as_deref()?,
                    entry.provider_id.as_deref()?,
                    entry.owner_plugin_id.as_deref()?,
                ))
            })
        });
    let competing = automatic.map(|(group, provider, owner)| {
        config
            .auth
            .pools
            .iter()
            .filter(|(_, entry)| {
                entry.automatic_group.as_deref() == Some(group)
                    && entry.automatic_provider.as_deref() == Some(provider)
                    && entry.provider_plugin_id.as_deref() == Some(owner)
            })
            .map(|(name, _)| name.clone())
            .chain(
                registry
                    .pools
                    .iter()
                    .filter(|(_, entry)| {
                        entry.automatic_group.as_deref() == Some(group)
                            && entry.provider_id.as_deref() == Some(provider)
                            && entry.owner_plugin_id.as_deref() == Some(owner)
                    })
                    .map(|(name, _)| name.clone()),
            )
            .collect::<BTreeSet<_>>()
    });
    competing.filter(|names| names.len() > 1).map(|names| format!(
        "Conflicting automatic auth pools: {}. Reconcile pool membership explicitly with `bcode auth pool reconcile`.",
        names.into_iter().collect::<Vec<_>>().join(", ")
    ))
}

/// Resolve an auth pool's effective profile order from config and user state.
#[must_use]
pub fn effective_auth_pool_order(
    config: &BcodeConfig,
    registry: &RuntimeAuthSubscriptions,
    pool: &str,
    selected_profile: Option<&str>,
) -> EffectiveAuthPoolOrder {
    let declared = config.auth.pools.get(pool);
    let runtime = registry.pools.get(pool);
    let mut profiles = Vec::new();
    let mut seen = BTreeSet::new();
    for profile in selected_profile
        .into_iter()
        .chain(
            declared
                .into_iter()
                .flat_map(|entry| entry.profiles.iter().map(String::as_str)),
        )
        .chain(runtime.into_iter().flat_map(|entry| {
            entry
                .profiles
                .iter()
                .map(|profile| profile.auth_profile.as_str())
        }))
    {
        if seen.insert(profile.to_owned()) {
            profiles.push(profile.to_owned());
        }
    }
    let preferences = [
        (
            runtime.and_then(|entry| entry.preferred_profile.as_deref()),
            "interactive_state",
        ),
        (
            declared.and_then(|entry| entry.preferred_profile.as_deref()),
            "declarative",
        ),
        (selected_profile, "selected_profile"),
        (profiles.first().map(String::as_str), "pool_order"),
    ];
    let mut degraded_reason = automatic_pool_conflict(config, registry, pool);
    let mut effective = None;
    for (preference, source) in preferences {
        let Some(preference) = preference else {
            continue;
        };
        if profiles.iter().any(|profile| profile == preference) {
            effective = Some((preference.to_owned(), source.to_owned()));
            break;
        }
        if matches!(source, "interactive_state" | "declarative") && degraded_reason.is_none() {
            degraded_reason = Some(format!(
                "preferred auth profile '{preference}' is not a member of pool '{pool}'"
            ));
        }
    }
    if let Some((preferred, _)) = &effective
        && let Some(position) = profiles.iter().position(|profile| profile == preferred)
    {
        let profile = profiles.remove(position);
        profiles.insert(0, profile);
    }
    EffectiveAuthPoolOrder {
        profiles,
        preferred_profile: effective.as_ref().map(|(profile, _)| profile.clone()),
        preference_source: effective.map(|(_, source)| source),
        degraded_reason,
    }
}

fn write_runtime_auth_subscriptions(
    path: &Path,
    registry: &RuntimeAuthSubscriptions,
) -> Result<(), ConfigError> {
    use std::io::Write as _;
    if let Some(parent) = path.parent() {
        bcode_confined_fs::create_private_dir_all(parent).map_err(|source| ConfigError::Io {
            path: parent.to_path_buf(),
            source,
        })?;
    }
    let contents =
        serde_json::to_string_pretty(registry).map_err(|source| ConfigError::Composition {
            message: format!("failed to serialize runtime auth metadata: {source}"),
        })?;
    // Callers retain the registry lock across read, validation, and publication.
    // A same-directory temporary keeps failed writes away from canonical bytes.
    let parent = path.parent().ok_or_else(|| ConfigError::Composition {
        message: "auth registry requires a parent directory".to_owned(),
    })?;
    let io_error = |source| ConfigError::Io {
        path: path.to_path_buf(),
        source,
    };
    let mut temporary = tempfile::NamedTempFile::new_in(parent).map_err(io_error)?;
    temporary.write_all(contents.as_bytes()).map_err(io_error)?;
    temporary.as_file().sync_all().map_err(io_error)?;
    bcode_confined_fs::persist(temporary, path).map_err(io_error)?;
    bcode_confined_fs::sync_directory_path(parent).map_err(io_error)?;
    Ok(())
}

/// Retained ownership of the native runtime auth registry.
///
/// Multi-domain account mutations acquire this first, then account settings, then
/// observation ownership. All file locks are nonblocking. Dropping releases ownership.
pub struct RuntimeAuthTransaction {
    path: PathBuf,
    _lock: fs::File,
}

impl RuntimeAuthTransaction {
    /// Acquire the selected runtime registry without repairing or initializing its contents.
    ///
    /// # Errors
    /// Fails on unavailable ownership or unsupported existing state.
    pub fn acquire() -> Result<Self, ConfigError> {
        Self::acquire_at(runtime_auth_subscriptions_path())
    }

    /// Acquire an explicit registry path using the same lock discipline as normal writers.
    ///
    /// # Errors
    /// Fails on unavailable ownership or unsupported existing state.
    pub fn acquire_at(path: PathBuf) -> Result<Self, ConfigError> {
        let lock = lock_auth_subscriptions(&path)?;
        let transaction = Self { path, _lock: lock };
        transaction.snapshot()?;
        Ok(transaction)
    }

    /// Read bounded, losslessly supported state under retained ownership.
    ///
    /// # Errors
    /// Fails closed on damaged, unsupported or unreadable state.
    pub fn snapshot(&self) -> Result<RuntimeAuthSubscriptions, ConfigError> {
        read_auth_subscriptions_for_update(&self.path)
    }

    /// Compare and publish a replacement while retaining ownership.
    ///
    /// # Errors
    /// A mismatch is rejected before writing. I/O errors during publication can have an
    /// uncertain outcome, including a successful rename followed by failed directory sync.
    pub fn commit(
        &mut self,
        expected: &RuntimeAuthSubscriptions,
        replacement: &RuntimeAuthSubscriptions,
    ) -> Result<(), ConfigError> {
        if self.snapshot()? != *expected {
            return Err(ConfigError::Composition {
                message: "runtime auth state changed; existing state preserved".into(),
            });
        }
        if expected != replacement {
            write_runtime_auth_subscriptions(&self.path, replacement)?;
        }
        Ok(())
    }
}

/// Return an explicitly selected state root, without opting into default persistence.
///
/// Process selection takes precedence over a nonempty `BCODE_STATE_DIR`. This
/// performs no filesystem access or validation and never falls back to XDG/home.
#[allow(clippy::must_use_candidate)] // Option already carries must-use semantics.
pub fn explicit_state_dir() -> Option<PathBuf> {
    explicit_state_dir_with_environment(&ProcessConfigEnvironment)
}

/// Return an explicitly selected state root for the supplied environment.
///
/// Like [`explicit_state_dir`], this is a non-validating selection lookup.
pub fn explicit_state_dir_with_environment(
    environment: &impl ConfigEnvironment,
) -> Option<PathBuf> {
    process_state_location_root().or_else(|| {
        environment
            .var(BCODE_STATE_DIR_ENV)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
    })
}

/// Return the default Bcode state directory.
#[must_use]
pub fn default_state_dir() -> PathBuf {
    default_state_dir_with_environment(&ProcessConfigEnvironment)
}

/// Return the canonical default Bcode session store directory.
///
/// Resolution precedence:
///
/// * The session root of a process-scoped explicit state selection, if one is active.
/// * Otherwise `$BCODE_SESSION_STORE_DIR` if set.
/// * Otherwise `<default_state_dir>/sessions`.
#[must_use]
pub fn default_session_store_dir() -> PathBuf {
    default_session_store_dir_with_environment(&ProcessConfigEnvironment)
}

/// Return the canonical default Bcode session store directory for an explicit environment.
#[must_use]
pub fn default_session_store_dir_with_environment(environment: &impl ConfigEnvironment) -> PathBuf {
    if let Some(sessions_root) = process_state_sessions_root() {
        return sessions_root;
    }
    if let Some(path) = environment.var(BCODE_SESSION_STORE_DIR_ENV) {
        return PathBuf::from(path);
    }
    default_state_dir_with_environment(environment).join("sessions")
}

/// Return the default Bcode state directory for an explicit environment.
///
/// A process-scoped explicit selection outranks `BCODE_STATE_DIR`, which outranks
/// the XDG-derived default chain. Unlike
/// [`resolve_state_location_set_with_environment`], this does not consult `[state]`
/// configuration. This function performs no validation; callers
/// that must fail closed on an unavailable location use
/// [`resolve_state_location_set`].
#[must_use]
pub fn default_state_dir_with_environment(environment: &impl ConfigEnvironment) -> PathBuf {
    process_state_location_root().unwrap_or_else(|| {
        bcode_config_layers::user_state::default_state_dir_with_environment(environment)
    })
}

#[cfg(test)]
mod explicit_state_tests {
    use super::*;

    #[test]
    fn explicit_state_lookup_does_not_enable_default_persistence() {
        let environment = ConfigEnvironmentSnapshot::new(
            BTreeMap::from([("HOME".to_owned(), OsString::from("/home/test"))]),
            PathBuf::from("/"),
        );
        assert_eq!(
            explicit_state_dir_with_environment(&environment),
            process_state_location_root()
        );
        for (value, expected) in [("", None), ("/selected", Some(PathBuf::from("/selected")))] {
            let environment = ConfigEnvironmentSnapshot::new(
                BTreeMap::from([(BCODE_STATE_DIR_ENV.to_owned(), OsString::from(value))]),
                PathBuf::from("/"),
            );
            assert_eq!(
                explicit_state_dir_with_environment(&environment),
                process_state_location_root().or(expected)
            );
        }
    }
}

/// Process-scoped explicit state selection.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ProcessStateSelection {
    root: PathBuf,
    sessions_root: Option<PathBuf>,
}

fn process_state_selection() -> &'static std::sync::RwLock<Option<ProcessStateSelection>> {
    static SELECTION: std::sync::OnceLock<std::sync::RwLock<Option<ProcessStateSelection>>> =
        std::sync::OnceLock::new();
    SELECTION.get_or_init(|| std::sync::RwLock::new(None))
}

fn process_state_location_root() -> Option<PathBuf> {
    process_state_selection()
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .as_ref()
        .map(|selection| selection.root.clone())
}

fn process_state_sessions_root() -> Option<PathBuf> {
    process_state_selection()
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .as_ref()
        .and_then(|selection| selection.sessions_root.clone())
}

/// Guard that restores the prior process-scoped state selection when dropped.
#[derive(Debug)]
pub struct StateLocationGuard {
    previous: Option<ProcessStateSelection>,
}

impl Drop for StateLocationGuard {
    fn drop(&mut self) {
        let mut guard = process_state_selection()
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        (*guard).clone_from(&self.previous);
    }
}

/// Apply a resolved state location process-wide until the returned guard drops.
///
/// This lets an explicit command-line selection take precedence over
/// `BCODE_STATE_DIR` for every durable-path consumer without threading the
/// location through unrelated call sites. It never changes which location owns a
/// session's canonical storage; it only selects which location this process uses.
#[must_use]
pub fn push_process_state_location(location: &StateLocation) -> StateLocationGuard {
    let sessions_root = Some(location.sessions_root().to_path_buf());
    let mut guard = process_state_selection()
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let previous = guard.clone();
    *guard = Some(ProcessStateSelection {
        root: location.root().to_path_buf(),
        sessions_root,
    });
    drop(guard);
    StateLocationGuard { previous }
}

/// Environment variable selecting the primary durable state root.
pub const BCODE_STATE_DIR_ENV: &str = bcode_config_layers::user_state::BCODE_STATE_DIR_ENV;
/// Environment variable selecting the canonical session store root.
pub const BCODE_SESSION_STORE_DIR_ENV: &str = "BCODE_SESSION_STORE_DIR";

/// How a state location was selected.
///
/// Provenance is diagnostic and ordering metadata. It never selects canonical
/// storage for a session: the owning location does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StateLocationProvenance {
    /// Selected by an explicit command-line argument.
    Cli,
    /// Selected by an environment variable.
    Env,
    /// Selected by a named `[state.profile.<name>]` entry.
    ConfigProfile,
    /// Selected by `[state] root`.
    Config,
    /// Derived from the XDG-style default chain.
    XdgDefault,
}

impl StateLocationProvenance {
    /// Return a stable lowercase identifier for diagnostics.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Cli => "cli",
            Self::Env => "env",
            Self::ConfigProfile => "config_profile",
            Self::Config => "config",
            Self::XdgDefault => "xdg_default",
        }
    }
}

/// Stable identity of one durable state location.
///
/// Derived only from the canonicalized state root, so two clients resolving the
/// same directory agree on the identity regardless of how they selected it.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct StateLocationId(String);

impl StateLocationId {
    /// Derive a location identity from an already-canonicalized root.
    #[must_use]
    pub fn from_canonical_root(root: &Path) -> Self {
        use sha2::{Digest as _, Sha256};

        let mut hasher = Sha256::new();
        hasher.update(root.as_os_str().as_encoded_bytes());
        let digest = hex::encode(hasher.finalize());
        Self(digest[..32].to_owned())
    }

    /// Return the identity as text.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for StateLocationId {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// Derive the stable identity of a daemon runtime scope.
///
/// A runtime scope is the pair `(state root, config directory)`. Both determine
/// daemon behavior: the state root selects which canonical session storage the
/// daemon owns, and the config directory selects which plugins, permissions, and
/// model policy it applies. Daemons are fingerprinted by this pair so a client
/// reaches only a daemon that resolved the same pair, and opening a session under a
/// different state root *or* a different config directory starts a separate daemon.
///
/// Paths are canonicalized as far as they exist so two clients naming the same directory
/// through different but equivalent paths agree on the identity, also when one of them
/// asks before the directory is created. A path that cannot
/// be canonicalized is used as given rather than failing, because identity
/// derivation must stay infallible on routing paths; resolution and validation of a
/// usable location is owned by [`resolve_state_location_set`].
#[must_use]
pub fn runtime_scope_id(state_root: &Path, config_dir: &Path) -> String {
    use sha2::{Digest as _, Sha256};

    let state_root = canonicalize_existing_part(state_root);
    let config_dir = canonicalize_existing_part(config_dir);
    let mut hasher = Sha256::new();
    hasher.update(state_root.as_os_str().as_encoded_bytes());
    hasher.update([0]);
    hasher.update(config_dir.as_os_str().as_encoded_bytes());
    let digest = hex::encode(hasher.finalize());
    digest[..32].to_owned()
}

/// Canonicalize the part of `path` that exists, and keep the rest: the canonical path that a
/// directory will have once it is created there.
fn canonicalize_existing_part(path: &Path) -> PathBuf {
    path.ancestors()
        .find_map(|existing| {
            let canonical = fs::canonicalize(existing).ok()?;
            let rest = path.strip_prefix(existing).ok()?;
            Some(if rest.as_os_str().is_empty() {
                canonical
            } else {
                canonical.join(rest)
            })
        })
        .unwrap_or_else(|| path.to_path_buf())
}

/// One resolved, validated durable state location.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StateLocation {
    root: PathBuf,
    sessions_root: PathBuf,
    id: StateLocationId,
    provenance: StateLocationProvenance,
    profile: Option<String>,
}

impl StateLocation {
    /// Return the canonicalized state root.
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Return the canonical session store root for this location.
    #[must_use]
    pub fn sessions_root(&self) -> &Path {
        &self.sessions_root
    }

    /// Return the stable identity of this location.
    #[must_use]
    pub const fn id(&self) -> &StateLocationId {
        &self.id
    }

    /// Return how this location was selected.
    #[must_use]
    pub const fn provenance(&self) -> StateLocationProvenance {
        self.provenance
    }

    /// Return the profile name when this location came from a named profile.
    #[must_use]
    pub fn profile(&self) -> Option<&str> {
        self.profile.as_deref()
    }
}

/// Resolved primary and readable durable state locations.
///
/// The primary location owns new session creation and non-session durable state.
/// Readable locations participate in aggregated discovery only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StateLocationSet {
    primary: StateLocation,
    readable: Vec<StateLocation>,
}

impl StateLocationSet {
    /// Return the primary write location.
    #[must_use]
    pub const fn primary(&self) -> &StateLocation {
        &self.primary
    }

    /// Return every readable location, including the primary, in stable order.
    #[must_use]
    pub fn readable(&self) -> &[StateLocation] {
        &self.readable
    }
}

/// Failure to resolve a durable state location.
///
/// Resolution never falls back to a different location on failure, because a
/// substitute location would manufacture a second canonical storage path for the
/// same session IDs.
#[derive(Debug, Error)]
pub enum StateLocationError {
    /// A configured or requested root was not absolute.
    #[error("state location {source_label} must be an absolute path, got {path}")]
    NotAbsolute {
        /// Where the rejected value came from.
        source_label: String,
        /// The rejected path.
        path: PathBuf,
    },
    /// A named profile was requested but not declared.
    #[error("state profile {profile} is not declared in [state.profile]")]
    UnknownProfile {
        /// Requested profile name.
        profile: String,
    },
    /// A declared profile had no usable root.
    #[error("state profile {profile} declares no root")]
    ProfileMissingRoot {
        /// Requested profile name.
        profile: String,
    },
    /// The location could not be created or reached.
    #[error("state location {source_label} at {path} is unavailable: {message}")]
    Unavailable {
        /// Where the rejected value came from.
        source_label: String,
        /// The rejected path.
        path: PathBuf,
        /// Normalized failure description.
        message: String,
    },
    /// The location exists but is not a directory.
    #[error("state location {source_label} at {path} is not a directory")]
    NotADirectory {
        /// Where the rejected value came from.
        source_label: String,
        /// The rejected path.
        path: PathBuf,
    },
    /// The location is not writable by this process.
    #[error("state location {source_label} at {path} is not writable: {message}")]
    NotWritable {
        /// Where the rejected value came from.
        source_label: String,
        /// The rejected path.
        path: PathBuf,
        /// Normalized failure description.
        message: String,
    },
}

/// Explicit caller-supplied state location selection.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StateLocationSelection {
    /// Explicit root supplied on the command line.
    pub root: Option<PathBuf>,
    /// Explicit profile name supplied on the command line.
    pub profile: Option<String>,
}

impl StateLocationSelection {
    /// Return whether no explicit selection was supplied.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.root.is_none() && self.profile.is_none()
    }
}

/// Resolve the durable state location set for the current process.
///
/// # Errors
///
/// Returns an error when a selected or readable location is relative, names an
/// undeclared profile or one without a root, cannot be created or reached, is not
/// a directory, or is not writable. Missing directories are created. Resolution
/// never substitutes a different location.
pub fn resolve_state_location_set(
    config: &StateConfig,
    selection: &StateLocationSelection,
) -> Result<StateLocationSet, StateLocationError> {
    resolve_state_location_set_with_environment(config, selection, &ProcessConfigEnvironment)
}

/// Resolve the durable state location set for an explicit environment.
///
/// Primary selection precedence, highest first:
///
/// * `--state-root` command-line value.
/// * `--state-profile` command-line value resolved through `[state.profile]`.
/// * `BCODE_STATE_DIR` environment variable.
/// * `[state] default_profile` resolved through `[state.profile]`.
/// * `[state] root`.
/// * XDG-derived default chain.
///
/// Primary session-root selection precedence, highest first:
///
/// * `BCODE_SESSION_STORE_DIR` environment variable.
/// * The selected profile's `sessions_root`.
/// * `[state] sessions_root`, only when the root is `[state] root` or the XDG default.
/// * `<primary root>/sessions`.
///
/// Readable profiles use their own `sessions_root` or `<root>/sessions`.
///
/// # Errors
///
/// Returns an error when a selected or readable location is relative, names an
/// undeclared profile or one without a root, cannot be created or reached, is not
/// a directory, or is not writable. Missing directories are created.
pub fn resolve_state_location_set_with_environment(
    config: &StateConfig,
    selection: &StateLocationSelection,
    environment: &impl ConfigEnvironment,
) -> Result<StateLocationSet, StateLocationError> {
    let primary = resolve_primary_state_location(config, selection, environment)?;
    let mut readable = vec![primary.clone()];
    for profile_name in &config.readable_profiles {
        if Some(profile_name.as_str()) == primary.profile() {
            continue;
        }
        let location = resolve_profile_state_location(config, profile_name, environment)?;
        if location.id() == primary.id()
            || readable
                .iter()
                .any(|existing| existing.id() == location.id())
        {
            continue;
        }
        readable.push(location);
    }
    Ok(StateLocationSet { primary, readable })
}

fn resolve_primary_state_location(
    config: &StateConfig,
    selection: &StateLocationSelection,
    environment: &impl ConfigEnvironment,
) -> Result<StateLocation, StateLocationError> {
    let sessions_override = environment
        .var(BCODE_SESSION_STORE_DIR_ENV)
        .map(PathBuf::from);

    if let Some(root) = &selection.root {
        return build_state_location(
            root,
            sessions_override,
            None,
            StateLocationProvenance::Cli,
            None,
            "--state-root",
        );
    }
    if let Some(profile) = &selection.profile {
        return resolve_named_profile_location(
            config,
            profile,
            sessions_override,
            StateLocationProvenance::Cli,
            &format!("--state-profile {profile}"),
        );
    }
    if let Some(root) = environment.var(BCODE_STATE_DIR_ENV) {
        return build_state_location(
            Path::new(&root),
            sessions_override,
            None,
            StateLocationProvenance::Env,
            None,
            BCODE_STATE_DIR_ENV,
        );
    }
    if let Some(profile) = &config.default_profile {
        return resolve_named_profile_location(
            config,
            profile,
            sessions_override,
            StateLocationProvenance::ConfigProfile,
            &format!("[state] default_profile = {profile}"),
        );
    }
    if let Some(root) = &config.root {
        return build_state_location(
            root,
            sessions_override,
            config.sessions_root.clone(),
            StateLocationProvenance::Config,
            None,
            "[state] root",
        );
    }
    build_state_location(
        &default_state_dir_with_environment(environment),
        sessions_override,
        config.sessions_root.clone(),
        StateLocationProvenance::XdgDefault,
        None,
        "default state directory",
    )
}

fn resolve_profile_state_location(
    config: &StateConfig,
    profile: &str,
    environment: &impl ConfigEnvironment,
) -> Result<StateLocation, StateLocationError> {
    let _ = environment;
    resolve_named_profile_location(
        config,
        profile,
        None,
        StateLocationProvenance::ConfigProfile,
        &format!("[state.profile.{profile}]"),
    )
}

fn resolve_named_profile_location(
    config: &StateConfig,
    profile: &str,
    sessions_override: Option<PathBuf>,
    provenance: StateLocationProvenance,
    source_label: &str,
) -> Result<StateLocation, StateLocationError> {
    let declared =
        config
            .profile
            .get(profile)
            .ok_or_else(|| StateLocationError::UnknownProfile {
                profile: profile.to_owned(),
            })?;
    let root = declared
        .root
        .clone()
        .ok_or_else(|| StateLocationError::ProfileMissingRoot {
            profile: profile.to_owned(),
        })?;
    build_state_location(
        &root,
        sessions_override,
        declared.sessions_root.clone(),
        provenance,
        Some(profile.to_owned()),
        source_label,
    )
}

fn build_state_location(
    root: &Path,
    sessions_override: Option<PathBuf>,
    configured_sessions_root: Option<PathBuf>,
    provenance: StateLocationProvenance,
    profile: Option<String>,
    source_label: &str,
) -> Result<StateLocation, StateLocationError> {
    let canonical_root = prepare_state_directory(root, source_label)?;
    let sessions_root = match sessions_override.or(configured_sessions_root) {
        Some(explicit) => {
            let label = format!("{source_label} sessions root");
            prepare_state_directory(&explicit, &label)?
        }
        None => canonical_root.join("sessions"),
    };
    let id = StateLocationId::from_canonical_root(&canonical_root);
    Ok(StateLocation {
        root: canonical_root,
        sessions_root,
        id,
        provenance,
        profile,
    })
}

fn prepare_state_directory(path: &Path, source_label: &str) -> Result<PathBuf, StateLocationError> {
    if !path.is_absolute() {
        return Err(StateLocationError::NotAbsolute {
            source_label: source_label.to_owned(),
            path: path.to_path_buf(),
        });
    }
    if let Err(source) = bcode_confined_fs::create_private_dir_all(path) {
        return Err(StateLocationError::Unavailable {
            source_label: source_label.to_owned(),
            path: path.to_path_buf(),
            message: source.to_string(),
        });
    }
    let canonical = fs::canonicalize(path).map_err(|source| StateLocationError::Unavailable {
        source_label: source_label.to_owned(),
        path: path.to_path_buf(),
        message: source.to_string(),
    })?;
    let metadata = fs::metadata(&canonical).map_err(|source| StateLocationError::Unavailable {
        source_label: source_label.to_owned(),
        path: canonical.clone(),
        message: source.to_string(),
    })?;
    if !metadata.is_dir() {
        return Err(StateLocationError::NotADirectory {
            source_label: source_label.to_owned(),
            path: canonical,
        });
    }
    verify_state_directory_writable(&canonical, source_label)?;
    Ok(canonical)
}

fn verify_state_directory_writable(
    path: &Path,
    source_label: &str,
) -> Result<(), StateLocationError> {
    let probe = path.join(".bcode-write-probe");
    match fs::OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .open(&probe)
    {
        Ok(file) => {
            drop(file);
            let _ = fs::remove_file(&probe);
            Ok(())
        }
        Err(source) => Err(StateLocationError::NotWritable {
            source_label: source_label.to_owned(),
            path: path.to_path_buf(),
            message: source.to_string(),
        }),
    }
}

/// Return the default Bcode auth vault path.
#[must_use]
pub fn default_auth_vault_path() -> PathBuf {
    default_auth_vault_path_with_environment(&ProcessConfigEnvironment)
}

/// Return the default Bcode auth vault path for an explicit environment.
#[must_use]
pub fn default_auth_vault_path_with_environment(environment: &impl ConfigEnvironment) -> PathBuf {
    if let Some(path) = environment.var("BCODE_AUTH_VAULT") {
        return PathBuf::from(path);
    }
    default_state_dir_with_environment(environment)
        .join("auth")
        .join("vault")
}

/// Return the default runtime permissions state file path.
///
/// Runtime "always allow" / "always deny" clicks from the TUI and
/// `bcode permission add` invocations persist to this path instead of the
/// user's `bcode.toml`, so declarative configuration (for example a Nix-managed
/// read-only `bcode.toml`) is never mutated at runtime.
///
/// Resolution precedence:
///
/// * `$BCODE_PERMISSIONS_STATE` if set.
/// * Otherwise `<default_state_dir>/permissions.toml`.
#[must_use]
pub fn default_permissions_state_path() -> PathBuf {
    default_permissions_state_path_with_environment(&ProcessConfigEnvironment)
}

/// Return the default runtime permissions state file path for an explicit environment.
#[must_use]
pub fn default_permissions_state_path_with_environment(
    environment: &impl ConfigEnvironment,
) -> PathBuf {
    if let Some(path) = environment.var("BCODE_PERMISSIONS_STATE") {
        return PathBuf::from(path);
    }
    default_state_dir_with_environment(environment).join("permissions.toml")
}

/// Return the default runtime TUI state file path.
///
/// Interactive presentation choices are stored here instead of mutating
/// declarative `bcode.toml` configuration.
#[must_use]
pub fn default_tui_state_path() -> PathBuf {
    default_tui_state_path_with_environment(&ProcessConfigEnvironment)
}

/// Return the default runtime TUI state file path for an explicit environment.
#[must_use]
pub fn default_tui_state_path_with_environment(environment: &impl ConfigEnvironment) -> PathBuf {
    bcode_config_layers::user_state::tui_state_path_in(
        environment,
        &default_state_dir_with_environment(environment),
    )
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
struct TuiState {
    #[serde(default)]
    theme: TuiThemeState,
    #[serde(default)]
    presentation: TuiPresentationState,
    #[serde(flatten)]
    extra: BTreeMap<String, toml::Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
struct TuiThemeState {
    #[serde(default)]
    name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    profile: Option<String>,
    #[serde(flatten)]
    extra: BTreeMap<String, toml::Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
struct TuiPresentationState {
    #[serde(default)]
    streaming: Option<TuiStreamingState>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    rules: Vec<bcode_presentation_policy_models::PresentationRule>,
    #[serde(flatten)]
    extra: BTreeMap<String, toml::Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct TuiStreamingState {
    enabled: bool,
    curve: bcode_session_view_models::StreamingInterpolationCurve,
    graphemes_per_second: u32,
    max_lag_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    live: Option<StreamingLiveModeConfig>,
    #[serde(default, skip_serializing_if = "StreamingKindOverride::is_empty")]
    markdown: StreamingKindOverride,
    #[serde(default, skip_serializing_if = "StreamingKindOverride::is_empty")]
    reasoning: StreamingKindOverride,
    #[serde(default, skip_serializing_if = "StreamingKindOverride::is_empty")]
    pages: StreamingKindOverride,
    #[serde(default, skip_serializing_if = "StreamingKindOverride::is_empty")]
    tool_previews: StreamingKindOverride,
    #[serde(flatten)]
    extra: BTreeMap<String, toml::Value>,
}

impl TuiStreamingState {
    fn presentation_override(&self) -> StreamingPresentationOverride {
        let policy = bcode_session_view_models::StreamingPresentationPolicy {
            graphemes_per_second: self.graphemes_per_second,
            max_lag_ms: self.max_lag_ms,
            ..bcode_session_view_models::StreamingPresentationPolicy::default()
        }
        .normalized();
        StreamingPresentationOverride {
            smooth: self.enabled,
            curve: StreamingInterpolationCurveConfig::from_policy(self.curve),
            graphemes_per_second: policy.graphemes_per_second,
            max_lag_ms: policy.max_lag_ms,
            live: self.live,
            markdown: self.markdown,
            reasoning: self.reasoning,
            pages: self.pages,
            tool_previews: self.tool_previews,
        }
    }
}

impl From<&StreamingPresentationOverride> for TuiStreamingState {
    fn from(value: &StreamingPresentationOverride) -> Self {
        let policy = bcode_session_view_models::StreamingPresentationPolicy {
            graphemes_per_second: value.graphemes_per_second,
            max_lag_ms: value.max_lag_ms,
            ..bcode_session_view_models::StreamingPresentationPolicy::default()
        }
        .normalized();
        Self {
            enabled: value.smooth,
            curve: value.curve.policy(),
            graphemes_per_second: policy.graphemes_per_second,
            max_lag_ms: policy.max_lag_ms,
            live: value.live,
            markdown: value.markdown,
            reasoning: value.reasoning,
            pages: value.pages,
            tool_previews: value.tool_previews,
            extra: BTreeMap::new(),
        }
    }
}

/// One kind's fields of an interactive streaming override. Unset fields keep the declarative
/// value; a set field, `inherit` included, replaces it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamingKindOverride {
    /// Replacement live mode.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub live: Option<StreamingKindLiveConfig>,
    /// Replacement smoothing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub smooth: Option<StreamingKindSmoothConfig>,
}

impl StreamingKindOverride {
    /// Whether the override replaces nothing.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.live.is_none() && self.smooth.is_none()
    }
}

/// Interactive streaming-presentation override (`/streaming`), kept in user state and merged
/// over `[presentation.streaming]` field by field.
///
/// The smoothing switch, curve, rate and lag are always set. The global live mode and each
/// kind's fields are set only where they were changed interactively, so a kind configured
/// declaratively keeps its value when the global setting changes at runtime.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamingPresentationOverride {
    /// Global smoothing switch.
    pub smooth: bool,
    /// Catch-up curve.
    pub curve: StreamingInterpolationCurveConfig,
    /// Nominal grapheme rate.
    pub graphemes_per_second: u32,
    /// Maximum backlog age in milliseconds.
    pub max_lag_ms: u64,
    /// Replacement global live mode.
    pub live: Option<StreamingLiveModeConfig>,
    /// Assistant reply text.
    pub markdown: StreamingKindOverride,
    /// Reasoning text.
    pub reasoning: StreamingKindOverride,
    /// Pages.
    pub pages: StreamingKindOverride,
    /// Tool argument previews.
    pub tool_previews: StreamingKindOverride,
}

impl StreamingPresentationOverride {
    /// The override that turns `declarative` into `selected`: the always-set fields from
    /// `selected`, and every other field only where the two differ.
    #[must_use]
    pub fn between(
        declarative: &PresentationStreamingConfig,
        selected: &PresentationStreamingConfig,
    ) -> Self {
        let kind = |kind: bcode_session_view_models::StreamingKind| StreamingKindOverride {
            live: (declarative.kind_live(kind) != selected.kind_live(kind))
                .then(|| selected.kind_live(kind)),
            smooth: selected
                .kind_smooth(kind)
                .filter(|smooth| declarative.kind_smooth(kind) != Some(*smooth)),
        };
        Self {
            smooth: selected.smooth,
            curve: selected.curve,
            graphemes_per_second: selected.graphemes_per_second,
            max_lag_ms: selected.max_lag_ms,
            live: (declarative.live != selected.live).then_some(selected.live),
            markdown: kind(bcode_session_view_models::StreamingKind::Markdown),
            reasoning: kind(bcode_session_view_models::StreamingKind::Reasoning),
            pages: kind(bcode_session_view_models::StreamingKind::Pages),
            tool_previews: kind(bcode_session_view_models::StreamingKind::ToolPreviews),
        }
    }

    /// Merge this override over declarative configuration.
    #[must_use]
    pub fn apply(&self, declarative: &PresentationStreamingConfig) -> PresentationStreamingConfig {
        let mut merged = *declarative;
        merged.smooth = self.smooth;
        merged.curve = self.curve;
        merged.graphemes_per_second = self.graphemes_per_second;
        merged.max_lag_ms = self.max_lag_ms;
        if let Some(live) = self.live {
            merged.live = live;
        }
        for kind in bcode_session_view_models::StreamingKind::ALL {
            let fields = self.kind(kind);
            if let Some(live) = fields.live {
                merged.set_kind_live(kind, live);
            }
            if let Some(smooth) = fields.smooth {
                merged.set_kind_smooth(kind, smooth);
            }
        }
        merged
    }

    /// One kind's fields.
    #[must_use]
    pub const fn kind(
        &self,
        kind: bcode_session_view_models::StreamingKind,
    ) -> StreamingKindOverride {
        match kind {
            bcode_session_view_models::StreamingKind::Markdown => self.markdown,
            bcode_session_view_models::StreamingKind::Reasoning => self.reasoning,
            bcode_session_view_models::StreamingKind::Pages => self.pages,
            bcode_session_view_models::StreamingKind::ToolPreviews => self.tool_previews,
        }
    }
}

/// The effective streaming policy: the interactive override, if any, merged over declarative
/// configuration.
#[must_use]
pub fn effective_streaming_presentation(
    declarative: &PresentationStreamingConfig,
    presentation_override: Option<&StreamingPresentationOverride>,
) -> PresentationStreamingConfig {
    presentation_override.map_or(*declarative, |value| value.apply(declarative))
}

fn load_tui_state_from(path: &Path) -> Result<TuiState, ConfigError> {
    if !path.exists() {
        return Ok(TuiState::default());
    }
    let raw = fs::read_to_string(path).map_err(|source| ConfigError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    toml::from_str::<TuiState>(&raw).map_err(|source| ConfigError::Composition {
        message: format!(
            "failed to parse TUI state {}: {source}",
            display_from_current_dir(path)
        ),
    })
}

/// Interactive sidebar preference, independent of temporary focus and viewport size.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SavedTuiSidebar {
    /// Keep the sidebar visible while typing.
    pub visible: bool,
    /// Requested columns; zero selects automatic sizing.
    pub width: u16,
    /// The main screen's saved panel layout, opaque to configuration (the interactive TUI
    /// owns its format). Absent in state written before panel layouts, which `visible` and
    /// `width` then describe.
    pub layout: Option<String>,
}

/// Read sidebar choices without making malformed optional fields invalidate other state.
///
/// # Errors
/// Returns an error if the state file cannot be read or parsed.
pub fn load_tui_sidebar_from(path: &Path) -> Result<Option<SavedTuiSidebar>, ConfigError> {
    let state = load_tui_state_from(path)?;
    let Some(table) = state.extra.get("sidebar").and_then(toml::Value::as_table) else {
        return Ok(None);
    };
    Ok(Some(SavedTuiSidebar {
        visible: table
            .get("visible")
            .and_then(toml::Value::as_bool)
            .unwrap_or_default(),
        width: table
            .get("width")
            .and_then(toml::Value::as_integer)
            .and_then(|value| u16::try_from(value).ok())
            .unwrap_or_default(),
        layout: table
            .get("layout")
            .and_then(toml::Value::as_str)
            .map(str::to_owned),
    }))
}

/// Save sidebar choices in interactive user state, preserving unrelated entries.
///
/// # Errors
/// Returns an error if the existing state cannot be read, parsed or atomically updated.
pub fn set_tui_sidebar_at(path: &Path, sidebar: &SavedTuiSidebar) -> Result<PathBuf, ConfigError> {
    update_tui_state(path, |state| {
        let mut table = match state.extra.remove("sidebar") {
            Some(toml::Value::Table(table)) => table,
            _ => toml::Table::new(),
        };
        table.insert("visible".to_owned(), toml::Value::Boolean(sidebar.visible));
        table.insert(
            "width".to_owned(),
            toml::Value::Integer(i64::from(sidebar.width)),
        );
        match &sidebar.layout {
            Some(layout) => {
                table.insert("layout".to_owned(), toml::Value::String(layout.clone()));
            }
            None => {
                table.remove("layout");
            }
        }
        state
            .extra
            .insert("sidebar".to_owned(), toml::Value::Table(table));
    })
}

/// Load the globally selected interactive TUI theme.
///
/// # Errors
///
/// Returns an error when the state file exists but cannot be read or parsed.
pub fn load_tui_theme_selection() -> Result<Option<String>, ConfigError> {
    load_tui_theme_selection_from(&default_tui_state_path())
}

/// Load the interactive TUI theme from a specific state path.
///
/// # Errors
///
/// Returns an error when the state file exists but cannot be read or parsed.
pub fn load_tui_theme_selection_from(path: &Path) -> Result<Option<String>, ConfigError> {
    Ok(load_saved_tui_appearance_from(path)?.theme)
}

/// Load the theme and profile the appearance picker saved in user state.
///
/// # Errors
///
/// Returns an error when the state file exists but cannot be read or parsed.
pub fn load_saved_tui_appearance() -> Result<SavedTuiAppearance, ConfigError> {
    load_saved_tui_appearance_from(&default_tui_state_path())
}

/// Load the saved theme and profile from a specific state path.
///
/// # Errors
///
/// Returns an error when the state file exists but cannot be read or parsed.
pub fn load_saved_tui_appearance_from(path: &Path) -> Result<SavedTuiAppearance, ConfigError> {
    SavedTuiAppearance::load(path).map_err(ConfigError::from)
}

/// Persist the globally selected interactive TUI theme to user state.
///
/// # Errors
///
/// Returns an error when the name is empty or the state cannot be read or written.
pub fn set_tui_theme_selection(name: &str) -> Result<PathBuf, ConfigError> {
    if name.trim().is_empty() {
        return Err(ConfigError::Composition {
            message: "theme name must not be empty".to_owned(),
        });
    }
    update_saved_tui_appearance(&default_tui_state_path(), |saved| {
        saved.theme = Some(name.to_owned());
    })
}

/// Load the globally selected interactive TUI profile.
///
/// # Errors
///
/// Returns an error when the state file exists but cannot be read or parsed.
pub fn load_tui_profile_selection() -> Result<Option<String>, ConfigError> {
    load_tui_profile_selection_from(&default_tui_state_path())
}

/// Load the interactive TUI profile from a specific state path.
///
/// # Errors
///
/// Returns an error when the state file exists but cannot be read or parsed.
pub fn load_tui_profile_selection_from(path: &Path) -> Result<Option<String>, ConfigError> {
    Ok(load_saved_tui_appearance_from(path)?.profile)
}

/// Persist (or clear, with `None`) the interactive TUI profile in user state.
///
/// # Errors
///
/// Returns an error when the name is empty or the state cannot be read or written.
pub fn set_tui_profile_selection(name: Option<&str>) -> Result<PathBuf, ConfigError> {
    set_tui_profile_selection_at(&default_tui_state_path(), name)
}

/// Persist (or clear) the interactive TUI profile at a specific state path.
///
/// # Errors
///
/// Returns an error when the name is empty or the state cannot be read or written.
pub fn set_tui_profile_selection_at(
    path: &Path,
    name: Option<&str>,
) -> Result<PathBuf, ConfigError> {
    if name.is_some_and(|name| name.trim().is_empty()) {
        return Err(ConfigError::Composition {
            message: "profile name must not be empty".to_owned(),
        });
    }
    update_saved_tui_appearance(path, |saved| saved.profile = name.map(str::to_owned))
}

/// Load the per-theme contrast values the appearance picker saved in user state
/// (`[theme.overrides.<theme-id>]`).
///
/// # Errors
///
/// Returns an error when the state file exists but cannot be read or parsed.
pub fn load_tui_contrast_overrides()
-> Result<BTreeMap<String, bcode_tui_theme_models::ContrastOverride>, ConfigError> {
    load_tui_contrast_overrides_from(&default_tui_state_path())
}

/// Load the saved per-theme contrast values from a specific state path.
///
/// # Errors
///
/// Returns an error when the state file exists but cannot be read or parsed.
pub fn load_tui_contrast_overrides_from(
    path: &Path,
) -> Result<BTreeMap<String, bcode_tui_theme_models::ContrastOverride>, ConfigError> {
    bcode_config_layers::user_state::load_saved_theme_overrides(path).map_err(ConfigError::from)
}

/// Save `values` for `theme_id` in user state: each value they set replaces the one saved for
/// that theme, and the others stay.
///
/// # Errors
///
/// Returns an error when the theme id is empty or the state cannot be read or written.
pub fn update_tui_contrast_override(
    theme_id: &str,
    values: &bcode_tui_theme_models::ContrastOverride,
) -> Result<PathBuf, ConfigError> {
    update_tui_contrast_override_at(&default_tui_state_path(), theme_id, values)
}

/// Save `values` for `theme_id` at a specific state path ([`update_tui_contrast_override`]).
///
/// # Errors
///
/// Returns an error when the theme id is empty or the state cannot be read or written.
pub fn update_tui_contrast_override_at(
    path: &Path,
    theme_id: &str,
    values: &bcode_tui_theme_models::ContrastOverride,
) -> Result<PathBuf, ConfigError> {
    let _guard = TUI_STATE_UPDATE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    bcode_config_layers::user_state::update_theme_override(path, theme_id, |prior| {
        values.saved_over(prior)
    })
    .map_err(ConfigError::from)?;
    Ok(path.to_path_buf())
}

/// Clear the globally selected interactive TUI theme.
///
/// # Errors
///
/// Returns an error when the state cannot be read or written.
pub fn clear_tui_theme_selection() -> Result<PathBuf, ConfigError> {
    update_saved_tui_appearance(&default_tui_state_path(), |saved| saved.theme = None)
}

/// Load the interactive TUI streaming-presentation override.
///
/// # Errors
///
/// Returns an error when the state file exists but cannot be read or parsed.
pub fn load_tui_streaming_presentation_override()
-> Result<Option<StreamingPresentationOverride>, ConfigError> {
    load_tui_streaming_presentation_override_from(&default_tui_state_path())
}

/// Load the interactive streaming-presentation override from a specific state path.
///
/// # Errors
///
/// Returns an error when the state file exists but cannot be read or parsed.
pub fn load_tui_streaming_presentation_override_from(
    path: &Path,
) -> Result<Option<StreamingPresentationOverride>, ConfigError> {
    Ok(load_tui_state_from(path)?
        .presentation
        .streaming
        .as_ref()
        .map(TuiStreamingState::presentation_override))
}

/// Persist the normalized interactive TUI streaming-presentation override.
///
/// Keys of the stored override this build does not know are kept.
///
/// # Errors
///
/// Returns an error when the state cannot be read or written.
pub fn set_tui_streaming_presentation_override(
    presentation_override: StreamingPresentationOverride,
) -> Result<PathBuf, ConfigError> {
    set_tui_streaming_presentation_override_at(&default_tui_state_path(), presentation_override)
}

/// Persist the interactive streaming-presentation override at a specific state path.
///
/// # Errors
///
/// Returns an error when the state cannot be read or written.
pub fn set_tui_streaming_presentation_override_at(
    path: &Path,
    presentation_override: StreamingPresentationOverride,
) -> Result<PathBuf, ConfigError> {
    update_tui_state(path, |state| {
        let extra = state
            .presentation
            .streaming
            .take()
            .map_or_default(|previous| previous.extra);
        let mut next = TuiStreamingState::from(&presentation_override);
        next.extra = extra;
        state.presentation.streaming = Some(next);
    })
}

/// Clear the interactive TUI streaming-presentation override.
///
/// # Errors
///
/// Returns an error when the state cannot be read or written.
pub fn clear_tui_streaming_presentation_override() -> Result<PathBuf, ConfigError> {
    update_tui_state(&default_tui_state_path(), |state| {
        state.presentation.streaming = None;
    })
}

/// Maximum interactive structural rules retained in user state; the oldest are dropped.
pub const MAX_TUI_PRESENTATION_RULES: usize = 128;

/// Load interactive structural presentation rules from user state.
///
/// # Errors
///
/// Returns an error when the state file exists but cannot be read or parsed.
pub fn load_tui_presentation_rules()
-> Result<Vec<bcode_presentation_policy_models::PresentationRule>, ConfigError> {
    load_tui_presentation_rules_from(&default_tui_state_path())
}

/// Load interactive structural presentation rules from a specific state path.
///
/// # Errors
///
/// Returns an error when the state file exists but cannot be read or parsed.
pub fn load_tui_presentation_rules_from(
    path: &Path,
) -> Result<Vec<bcode_presentation_policy_models::PresentationRule>, ConfigError> {
    Ok(load_tui_state_from(path)?.presentation.rules)
}

/// Persist one interactive structural rule to user state, replacing any rule
/// with an identical matcher. Declarative configuration is never modified.
///
/// # Errors
///
/// Returns an error when the state cannot be read or written.
pub fn add_tui_presentation_rule(
    rule: bcode_presentation_policy_models::PresentationRule,
) -> Result<PathBuf, ConfigError> {
    add_tui_presentation_rule_at(&default_tui_state_path(), rule)
}

/// Persist one interactive structural rule to a specific state path.
///
/// # Errors
///
/// Returns an error when the state cannot be read or written.
pub fn add_tui_presentation_rule_at(
    path: &Path,
    rule: bcode_presentation_policy_models::PresentationRule,
) -> Result<PathBuf, ConfigError> {
    add_tui_presentation_rules_at(path, std::iter::once(rule))
}

/// Persist several interactive structural rules to user state in one write,
/// each replacing any stored rule with an identical matcher (later rules win).
/// Declarative configuration is never modified.
///
/// # Errors
///
/// Returns an error when the state cannot be read or written.
pub fn add_tui_presentation_rules(
    rules: impl IntoIterator<Item = bcode_presentation_policy_models::PresentationRule>,
) -> Result<PathBuf, ConfigError> {
    add_tui_presentation_rules_at(&default_tui_state_path(), rules)
}

/// Persist several interactive structural rules to a specific state path in
/// one write.
///
/// # Errors
///
/// Returns an error when the state cannot be read or written.
pub fn add_tui_presentation_rules_at(
    path: &Path,
    rules: impl IntoIterator<Item = bcode_presentation_policy_models::PresentationRule>,
) -> Result<PathBuf, ConfigError> {
    update_tui_state(path, |state| {
        let stored = &mut state.presentation.rules;
        for rule in rules {
            stored.retain(|existing| existing.matcher != rule.matcher);
            stored.push(rule);
        }
        let excess = stored.len().saturating_sub(MAX_TUI_PRESENTATION_RULES);
        stored.drain(..excess);
    })
}

/// Clear interactive structural rules from user state.
///
/// # Errors
///
/// Returns an error when the state cannot be read or written.
pub fn clear_tui_presentation_rules() -> Result<PathBuf, ConfigError> {
    update_tui_state(&default_tui_state_path(), |state| {
        state.presentation.rules.clear();
    })
}

/// Serializes every read-modify-write of interactive user state in this
/// process, so concurrent frontend effects (theme, profile, streaming and
/// structural-rule saves) never overwrite each other's fields.
static TUI_STATE_UPDATE: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Read the user state at `path`, apply `update`, and atomically replace the
/// file, holding [`TUI_STATE_UPDATE`] across the whole read-modify-write.
fn update_tui_state(
    path: &Path,
    update: impl FnOnce(&mut TuiState),
) -> Result<PathBuf, ConfigError> {
    // A panic while holding the lock cannot leave a half-written file
    // (writes are atomic replacements), so a poisoned lock is still usable.
    let _guard = TUI_STATE_UPDATE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut state = load_tui_state_from(path)?;
    update(&mut state);
    write_tui_state(path, &state)
}

/// Change the appearance saved at `path` through the writer every Bcode program shares
/// ([`bcode_config_layers::user_state::save_tui_appearance`]), serialized with the other user
/// state updates of this process.
fn update_saved_tui_appearance(
    path: &Path,
    update: impl FnOnce(&mut SavedTuiAppearance),
) -> Result<PathBuf, ConfigError> {
    let _guard = TUI_STATE_UPDATE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut saved = SavedTuiAppearance::load(path).map_err(ConfigError::from)?;
    update(&mut saved);
    bcode_config_layers::user_state::save_tui_appearance(path, &saved)
        .map_err(ConfigError::from)?;
    Ok(path.to_path_buf())
}

fn write_tui_state(path: &Path, state: &TuiState) -> Result<PathBuf, ConfigError> {
    if let Some(parent) = path.parent() {
        bcode_confined_fs::create_private_dir_all(parent).map_err(|source| ConfigError::Io {
            path: parent.to_path_buf(),
            source,
        })?;
    }
    let contents = toml::to_string(state).map_err(|source| ConfigError::Composition {
        message: format!("failed to serialize TUI state: {source}"),
    })?;
    edit::atomic_replace(path, contents.as_bytes()).map_err(|source| ConfigError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    Ok(path.to_path_buf())
}

/// Return the default runtime model ignores state file path.
#[must_use]
pub fn default_model_ignores_state_path() -> PathBuf {
    if let Ok(path) = env::var("BCODE_MODEL_IGNORES_STATE") {
        return PathBuf::from(path);
    }
    default_state_dir().join("model-ignores.toml")
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct ModelIgnoresState {
    #[serde(default)]
    providers: BTreeMap<String, ModelIgnoreConfig>,
}

/// Load runtime model ignore rules.
///
/// # Errors
///
/// Returns an error when the state file exists but cannot be read or parsed.
pub fn load_model_ignores_state() -> Result<BTreeMap<String, ModelIgnoreConfig>, ConfigError> {
    load_model_ignores_state_from(&default_model_ignores_state_path())
}

/// Load runtime model ignore rules from a specific path.
///
/// # Errors
///
/// Returns an error when the state file exists but cannot be read or parsed.
pub fn load_model_ignores_state_from(
    path: &Path,
) -> Result<BTreeMap<String, ModelIgnoreConfig>, ConfigError> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(BTreeMap::new());
        }
        Err(source) => {
            return Err(ConfigError::Io {
                path: path.to_path_buf(),
                source,
            });
        }
    }
    let raw = std::fs::read_to_string(path).map_err(|source| ConfigError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    let state =
        toml::from_str::<ModelIgnoresState>(&raw).map_err(|_| ConfigError::Composition {
            message: format!(
                "failed to parse model ignore state {}: invalid TOML or ignore-rule schema",
                display_from_current_dir(path)
            ),
        })?;
    Ok(state.providers)
}

/// Return effective model ignore rules for a provider.
///
/// # Errors
///
/// Returns an error when config or state cannot be loaded.
pub fn effective_model_ignore_rules(
    provider_plugin_id: &str,
) -> Result<EffectiveModelIgnoreRules, ConfigError> {
    let config = load_config()?;
    let state = load_model_ignores_state()?;
    Ok(EffectiveModelIgnoreRules {
        config: config
            .model
            .ignored
            .get(provider_plugin_id)
            .cloned()
            .unwrap_or_default(),
        state: state.get(provider_plugin_id).cloned().unwrap_or_default(),
    })
}

/// Add a model to runtime ignores for a provider.
///
/// # Errors
///
/// Returns an error when state cannot be read or written.
pub fn ignore_model_in_state(
    provider_plugin_id: &str,
    model_id: String,
) -> Result<PathBuf, ConfigError> {
    update_model_ignores_state(|providers| {
        providers
            .entry(provider_plugin_id.to_string())
            .or_default()
            .models
            .insert(model_id);
        Ok(())
    })
}

/// Remove a model from runtime ignores for a provider.
///
/// # Errors
///
/// Returns an error when state cannot be read or written.
pub fn unignore_model_in_state(
    provider_plugin_id: &str,
    model_id: &str,
) -> Result<PathBuf, ConfigError> {
    update_model_ignores_state(|providers| {
        if let Some(rules) = providers.get_mut(provider_plugin_id) {
            rules.models.remove(model_id);
        }
        Ok(())
    })
}

fn update_model_ignores_state(
    update: impl FnOnce(&mut BTreeMap<String, ModelIgnoreConfig>) -> Result<(), ConfigError>,
) -> Result<PathBuf, ConfigError> {
    let path = default_model_ignores_state_path();
    let mut providers = load_model_ignores_state_from(&path)?;
    update(&mut providers)?;
    if let Some(parent) = path.parent() {
        bcode_confined_fs::create_private_dir_all(parent).map_err(|source| ConfigError::Io {
            path: parent.to_path_buf(),
            source,
        })?;
    }
    std::fs::write(&path, model_ignores_state_to_toml(&providers)).map_err(|source| {
        ConfigError::Io {
            path: path.clone(),
            source,
        }
    })?;
    Ok(path)
}

fn model_ignores_state_to_toml(providers: &BTreeMap<String, ModelIgnoreConfig>) -> String {
    let mut output = String::new();
    output.push_str(
        "# Bcode runtime model ignore state. Managed automatically by the TUI and CLI.\n",
    );
    output.push_str(
        "# Declarative [model.ignored] rules in bcode.toml are unioned with this file.\n\n",
    );
    for (provider, rules) in providers {
        let mut provider_key = String::from("\"");
        for character in provider.chars() {
            match character {
                '"' => provider_key.push_str("\\\""),
                '\\' => provider_key.push_str("\\\\"),
                character if character.is_control() => {
                    let _ = write!(provider_key, "\\u{:04X}", u32::from(character));
                }
                character => provider_key.push(character),
            }
        }
        provider_key.push('"');
        let _ = writeln!(output, "[providers.{provider_key}]");
        write_model_ignore_string_set(&mut output, "models", &rules.models);
        write_string_slice(&mut output, "patterns", &rules.patterns);
        output.push('\n');
    }
    output
}

fn write_model_ignore_string_set(output: &mut String, key: &str, values: &BTreeSet<String>) {
    let values = values.iter().cloned().collect::<Vec<_>>();
    write_string_slice(output, key, &values);
}

fn write_string_slice(output: &mut String, key: &str, values: &[String]) {
    if values.is_empty() {
        return;
    }
    let escaped = values
        .iter()
        .map(|value| toml::Value::String(value.clone()).to_string())
        .collect::<Vec<_>>()
        .join(", ");
    let _ = writeln!(output, "{key} = [{escaped}]");
}

/// Load the runtime permissions state file.
///
/// Returns an empty agent map when the file does not exist. The file uses the
/// same `[agent.<id>.permission.<category>]` schema as `bcode.toml`, so rules
/// can be promoted to declarative config by copying entries verbatim.
///
/// # Errors
///
/// Returns an error when the file exists but cannot be read or parsed.
pub fn load_permissions_state()
-> Result<BTreeMap<String, bcode_agent_policy_models::AgentConfig>, ConfigError> {
    load_permissions_state_from(&default_permissions_state_path())
}

/// Load runtime permissions state as a raw TOML config value.
///
/// Missing state files are represented as `None`. Existing files keep their raw
/// shape so composition can recursively merge future agent config fields without
/// typed field-by-field merge logic.
///
/// # Errors
///
/// Returns an error when the file exists but cannot be read or parsed.
pub fn load_permissions_state_value() -> Result<Option<toml::Value>, ConfigError> {
    load_permissions_state_value_from(&default_permissions_state_path())
}

/// Load runtime permissions state from an explicit path as a raw TOML config value.
///
/// # Errors
///
/// Returns an error when the file exists but cannot be read or parsed.
pub fn load_permissions_state_value_from(path: &Path) -> Result<Option<toml::Value>, ConfigError> {
    if !path.exists() {
        return Ok(None);
    }
    let value = load_toml_file(path)?;
    validate_removed_permission_categories(&value)?;
    Ok(Some(value))
}

/// Load the runtime permissions state file from an explicit path.
///
/// # Errors
///
/// Returns an error when the file exists but cannot be read or parsed.
pub fn load_permissions_state_from(
    path: &Path,
) -> Result<BTreeMap<String, bcode_agent_policy_models::AgentConfig>, ConfigError> {
    if !path.exists() {
        return Ok(BTreeMap::new());
    }
    let value = load_toml_file(path)?;
    let context = format!("permissions state {}", display_from_current_dir(path));
    let config = validate_config_value(value, &context)?;
    Ok(config.agent)
}

fn update_permissions_state(
    update: impl FnOnce(
        &mut BTreeMap<String, bcode_agent_policy_models::AgentConfig>,
    ) -> Result<(), ConfigError>,
) -> Result<PathBuf, ConfigError> {
    let path = default_permissions_state_path();
    let mut agents = if path.exists() {
        load_permissions_state_from(&path)?
    } else {
        BTreeMap::new()
    };
    update(&mut agents)?;
    if let Some(parent) = path.parent() {
        bcode_confined_fs::create_private_dir_all(parent).map_err(|source| ConfigError::Io {
            path: parent.to_path_buf(),
            source,
        })?;
    }
    std::fs::write(&path, permissions_state_to_toml(&agents)).map_err(|source| {
        ConfigError::Io {
            path: path.clone(),
            source,
        }
    })?;
    Ok(path)
}

fn permissions_state_to_toml(
    agents: &BTreeMap<String, bcode_agent_policy_models::AgentConfig>,
) -> String {
    let mut output = String::new();
    output.push_str("# Bcode runtime permissions state. Managed automatically by\n");
    output.push_str("# `bcode permission add` and the TUI always-allow prompts.\n");
    output.push_str("# Entries here win over same-pattern rules in bcode.toml.\n\n");
    write_agents_toml(&mut output, agents);
    output
}

fn insert_agent_permission_rule(
    agent: &mut BTreeMap<String, bcode_agent_policy_models::AgentConfig>,
    agent_id: &str,
    category: &str,
    pattern: String,
    action: bcode_agent_policy_models::Action,
) -> Result<(), ConfigError> {
    let entry = agent.entry(agent_id.to_string()).or_default();
    let permission = &mut entry.permission;
    let map = match category {
        "command" => &mut permission.command,
        "read" => &mut permission.read,
        "write" => &mut permission.write,
        "edit" => &mut permission.edit,
        "web" => &mut permission.web,
        _ => return Err(ConfigError::UnknownPermissionCategory(category.to_string())),
    };
    map.insert(pattern, action);
    Ok(())
}

fn parse_action(action: &str) -> Result<bcode_agent_policy_models::Action, ConfigError> {
    match action {
        "allow" => Ok(bcode_agent_policy_models::Action::Allow),
        "ask" => Ok(bcode_agent_policy_models::Action::Ask),
        "deny" => Ok(bcode_agent_policy_models::Action::Deny),
        _ => Err(ConfigError::UnknownPermissionAction(action.to_string())),
    }
}

/// Return the default Bcode config directory.
#[must_use]
pub fn default_config_dir() -> PathBuf {
    default_config_dir_with_environment(&ProcessConfigEnvironment)
}

/// Return the default Bcode config directory for an explicit environment.
#[must_use]
pub fn default_config_dir_with_environment(environment: &impl ConfigEnvironment) -> PathBuf {
    if let Some(config_home) = environment.var("XDG_CONFIG_HOME") {
        return PathBuf::from(config_home).join("bcode");
    }
    if let Some(home) = environment.var("HOME") {
        return PathBuf::from(home).join(".config").join("bcode");
    }
    env::temp_dir().join("bcode")
}

fn writable_config_path() -> PathBuf {
    if let Ok(path) = env::var("BCODE_CONFIG") {
        return PathBuf::from(path);
    }
    default_config_dir().join(DEFAULT_CONFIG_FILE_NAME)
}

fn config_to_toml(config: &BcodeConfig) -> String {
    if config.contexts.is_some() {
        return toml::to_string_pretty(config).expect("serializable context configuration");
    }
    let mut output = String::new();
    write_plugins_toml(&mut output, &config.plugins);
    write_tools_toml(&mut output, &config.tools);
    write_model_toml(&mut output, &config.model);
    write_agents_toml(&mut output, &config.agent);
    write_auth_toml(&mut output, &config.auth);
    if config.onboarding != OnboardingConfig::default() {
        output.push_str("[onboarding]\n");
        writeln!(
            output,
            "credential_discovery = {}",
            config.onboarding.credential_discovery
        )
        .expect("write string");
        writeln!(
            output,
            "open_browser = {}\n",
            config.onboarding.open_browser
        )
        .expect("write string");
    }
    write_observability_toml(&mut output, &config.observability);
    write_skills_toml(&mut output, &config.skills);
    write_invariants_toml(&mut output, &config.invariants);
    write_system_prompt_toml(&mut output, &config.system_prompt);
    write_prompt_profile_toml(&mut output, &config.prompt_profile);
    write_presentation_toml(&mut output, &config.presentation);
    write_tui_toml(&mut output, &config.tui);
    write_client_toml(&mut output, &config.client);
    write_state_toml(&mut output, &config.state);
    if config.page != PageConfig::default()
        && let Ok(page) = toml::Value::try_from(&config.page)
    {
        write_domain_toml(&mut output, "page", &page);
    }
    if config.notifications != NotificationsConfig::default()
        && let Ok(notifications) = toml::Value::try_from(config.notifications)
    {
        write_domain_toml(&mut output, "notifications", &notifications);
    }
    write_domain_toml(&mut output, "web_search", &config.web_search);
    output
}

fn write_state_toml(output: &mut String, state: &StateConfig) {
    if state == &StateConfig::default() {
        return;
    }
    output.push_str("[state]\n");
    if let Some(root) = &state.root {
        writeln!(
            output,
            "root = {}",
            toml_string(&root.display().to_string())
        )
        .expect("writing to string should not fail");
    }
    if let Some(sessions_root) = &state.sessions_root {
        writeln!(
            output,
            "sessions_root = {}",
            toml_string(&sessions_root.display().to_string())
        )
        .expect("writing to string should not fail");
    }
    if let Some(default_profile) = &state.default_profile {
        writeln!(output, "default_profile = {}", toml_string(default_profile))
            .expect("writing to string should not fail");
    }
    if !state.readable_profiles.is_empty() {
        let entries = state
            .readable_profiles
            .iter()
            .map(|profile| toml_string(profile))
            .collect::<Vec<_>>()
            .join(", ");
        writeln!(output, "readable_profiles = [{entries}]")
            .expect("writing to string should not fail");
    }
    output.push('\n');
    for (name, profile) in &state.profile {
        writeln!(output, "[state.profile.{}]", toml_table_key(name))
            .expect("writing to string should not fail");
        if let Some(root) = &profile.root {
            writeln!(
                output,
                "root = {}",
                toml_string(&root.display().to_string())
            )
            .expect("writing to string should not fail");
        }
        if let Some(sessions_root) = &profile.sessions_root {
            writeln!(
                output,
                "sessions_root = {}",
                toml_string(&sessions_root.display().to_string())
            )
            .expect("writing to string should not fail");
        }
        output.push('\n');
    }
}

fn write_client_toml(output: &mut String, client: &ClientConfig) {
    if client == &ClientConfig::default() {
        return;
    }
    output.push_str("[client]\n");
    writeln!(
        output,
        "request_timeout_secs = {}",
        client.request_timeout_secs
    )
    .expect("writing to string should not fail");
    output.push('\n');
}

fn write_domain_toml(output: &mut String, section: &str, value: &toml::Value) {
    let Some(table) = value.as_table() else {
        return;
    };
    if table.is_empty() {
        return;
    }
    writeln!(output, "[{}]", toml_table_key(section)).expect("writing to string should not fail");
    for (key, value) in table {
        write_toml_value(output, key, value);
    }
    output.push('\n');
}

fn write_model_compaction_toml(output: &mut String, compaction: &CompactionConfig) {
    if compaction == &CompactionConfig::default() {
        return;
    }
    output.push_str("[model.compaction]\n");
    writeln!(
        output,
        "mode = {}",
        toml_string(compaction_mode_name(compaction.mode))
    )
    .expect("writing to string should not fail");
    writeln!(
        output,
        "backend = {}",
        toml_string(compaction_backend_name(compaction.backend))
    )
    .expect("writing to string should not fail");
    writeln!(
        output,
        "experimental_adaptive_packing = {}",
        compaction.experimental_adaptive_packing
    )
    .expect("writing to string should not fail");
    writeln!(
        output,
        "proactive_threshold_percent = {}",
        compaction.proactive_threshold_percent
    )
    .expect("writing to string should not fail");
    writeln!(
        output,
        "keep_recent_tokens = {}",
        compaction.keep_recent_tokens
    )
    .expect("writing to string should not fail");
    if compaction.context_chars > 0 {
        writeln!(output, "context_chars = {}", compaction.context_chars)
            .expect("writing to string should not fail");
    }
    output.push('\n');
    for (model_id, policy) in &compaction.models {
        writeln!(output, "[model.compaction.models.{}]", toml_key(model_id))
            .expect("writing to string should not fail");
        if let Some(provider_plugin_id) = &policy.provider_plugin_id {
            writeln!(
                output,
                "provider_plugin_id = {}",
                toml_string(provider_plugin_id)
            )
            .expect("writing to string should not fail");
        }
        if let Some(mode) = policy.mode {
            writeln!(output, "mode = {}", toml_string(compaction_mode_name(mode)))
                .expect("writing to string should not fail");
        }
        if let Some(backend) = policy.backend {
            writeln!(
                output,
                "backend = {}",
                toml_string(compaction_backend_name(backend))
            )
            .expect("writing to string should not fail");
        }
        if let Some(enabled) = policy.experimental_adaptive_packing {
            writeln!(output, "experimental_adaptive_packing = {enabled}")
                .expect("writing to string should not fail");
        }
        if let Some(tokens) = policy.proactive_threshold_tokens {
            writeln!(output, "proactive_threshold_tokens = {tokens}")
                .expect("writing to string should not fail");
        }
        if let Some(percent) = policy.proactive_threshold_percent {
            writeln!(output, "proactive_threshold_percent = {percent}")
                .expect("writing to string should not fail");
        }
        if let Some(tokens) = policy.keep_recent_tokens {
            writeln!(output, "keep_recent_tokens = {tokens}")
                .expect("writing to string should not fail");
        }
        output.push('\n');
    }
}

fn write_model_tool_output_toml(output: &mut String, tool_output: &ToolOutputConfig) {
    if tool_output == &ToolOutputConfig::default() {
        return;
    }
    output.push_str("[model.tool_output]\n");
    writeln!(output, "context_chars = {}", tool_output.context_chars)
        .expect("writing to string should not fail");
    writeln!(
        output,
        "fallback_argument_chars = {}",
        tool_output.fallback_argument_chars
    )
    .expect("writing to string should not fail");
    output.push('\n');
}

fn write_model_retry_toml(output: &mut String, retry: &ModelRetryConfig) {
    if retry == &ModelRetryConfig::default() {
        return;
    }
    output.push_str("[model.retry]\n");
    if retry.enabled != default_model_retry_enabled() {
        writeln!(output, "enabled = {}", retry.enabled).expect("writing to string should not fail");
    }
    if retry.overload_enabled != default_overload_retry_enabled() {
        writeln!(output, "overload_enabled = {}", retry.overload_enabled)
            .expect("writing to string should not fail");
    }
    if let Some(retry_forever) = retry.overload_retry_forever {
        writeln!(output, "overload_retry_forever = {retry_forever}")
            .expect("writing to string should not fail");
    }
    if let Some(max_retries) = retry.max_overload_retries {
        writeln!(output, "max_overload_retries = {max_retries}")
            .expect("writing to string should not fail");
    }
    writeln!(
        output,
        "overload_initial_delay_ms = {}",
        retry.overload_initial_delay_ms
    )
    .expect("writing to string should not fail");
    writeln!(
        output,
        "overload_max_delay_ms = {}",
        retry.overload_max_delay_ms
    )
    .expect("writing to string should not fail");
    if retry.no_progress_timeout_enabled != default_no_progress_timeout_retry_enabled() {
        writeln!(
            output,
            "no_progress_timeout_enabled = {}",
            retry.no_progress_timeout_enabled
        )
        .expect("writing to string should not fail");
    }
    if let Some(retry_forever) = retry.no_progress_timeout_retry_forever {
        writeln!(
            output,
            "no_progress_timeout_retry_forever = {retry_forever}"
        )
        .expect("writing to string should not fail");
    }
    if let Some(max_retries) = retry.max_no_progress_timeout_retries {
        writeln!(output, "max_no_progress_timeout_retries = {max_retries}")
            .expect("writing to string should not fail");
    }
    writeln!(
        output,
        "no_progress_timeout_initial_delay_ms = {}",
        retry.no_progress_timeout_initial_delay_ms
    )
    .expect("writing to string should not fail");
    writeln!(
        output,
        "no_progress_timeout_max_delay_ms = {}",
        retry.no_progress_timeout_max_delay_ms
    )
    .expect("writing to string should not fail");
    if retry.remote_catalog_rules_enabled != default_remote_catalog_retry_rules_enabled() {
        writeln!(
            output,
            "remote_catalog_rules_enabled = {}",
            retry.remote_catalog_rules_enabled
        )
        .expect("writing to string should not fail");
    }
    output.push('\n');
    for rule in &retry.rules {
        write_model_retry_rule_toml(output, rule);
    }
}

fn write_model_retry_rule_toml(output: &mut String, rule: &ModelRetryRuleConfig) {
    output.push_str("[[model.retry.rules]]\n");
    writeln!(output, "id = {}", toml_string(&rule.id)).expect("writing to string should not fail");
    if let Some(enabled) = rule.enabled {
        writeln!(output, "enabled = {enabled}").expect("writing to string should not fail");
    }
    write_optional_string(
        output,
        "provider_plugin_id",
        rule.provider_plugin_id.as_ref(),
    );
    write_optional_string(
        output,
        "provider_plugin_id_contains",
        rule.provider_plugin_id_contains.as_ref(),
    );
    write_optional_string(output, "model_id", rule.model_id.as_ref());
    write_optional_string(output, "model_id_contains", rule.model_id_contains.as_ref());
    if let Some(retry_forever) = rule.retry_forever {
        writeln!(output, "retry_forever = {retry_forever}")
            .expect("writing to string should not fail");
    }
    if let Some(max_retries) = rule.max_retries {
        writeln!(output, "max_retries = {max_retries}").expect("writing to string should not fail");
    }
    if let Some(initial_delay_ms) = rule.initial_delay_ms {
        writeln!(output, "initial_delay_ms = {initial_delay_ms}")
            .expect("writing to string should not fail");
    }
    if let Some(max_delay_ms) = rule.max_delay_ms {
        writeln!(output, "max_delay_ms = {max_delay_ms}")
            .expect("writing to string should not fail");
    }
    if let Some(use_provider_retry_hint) = rule.use_provider_retry_hint {
        writeln!(
            output,
            "use_provider_retry_hint = {use_provider_retry_hint}"
        )
        .expect("writing to string should not fail");
    }
    output.push('\n');
    output.push_str("[model.retry.rules.match]\n");
    write_model_retry_rule_match_toml(output, &rule.r#match);
    output.push('\n');
}

fn write_model_retry_rule_match_toml(output: &mut String, matcher: &ModelRetryRuleMatchConfig) {
    if let Some(category) = matcher.category {
        writeln!(
            output,
            "category = {}",
            toml_string(provider_error_category_name(category))
        )
        .expect("writing to string should not fail");
    }
    write_optional_string(output, "code", matcher.code.as_ref());
    write_optional_string(output, "message_equals", matcher.message_equals.as_ref());
    write_optional_string(
        output,
        "message_contains",
        matcher.message_contains.as_ref(),
    );
    write_optional_string(
        output,
        "provider_message_equals",
        matcher.provider_message_equals.as_ref(),
    );
    write_optional_string(
        output,
        "provider_message_contains",
        matcher.provider_message_contains.as_ref(),
    );
}

const fn provider_error_category_name(
    category: bcode_model::ProviderErrorCategory,
) -> &'static str {
    match category {
        bcode_model::ProviderErrorCategory::Auth => "auth",
        bcode_model::ProviderErrorCategory::Config => "config",
        bcode_model::ProviderErrorCategory::InvalidRequest => "invalid_request",
        bcode_model::ProviderErrorCategory::ModelNotFound => "model_not_found",
        bcode_model::ProviderErrorCategory::ContextLength => "context_length",
        bcode_model::ProviderErrorCategory::Network => "network",
        bcode_model::ProviderErrorCategory::Timeout => "timeout",
        bcode_model::ProviderErrorCategory::RateLimit => "rate_limit",
        bcode_model::ProviderErrorCategory::UnsupportedFeature => "unsupported_feature",
        bcode_model::ProviderErrorCategory::ProviderInternal => "provider_internal",
        bcode_model::ProviderErrorCategory::Overloaded => "overloaded",
        bcode_model::ProviderErrorCategory::Cancelled => "cancelled",
    }
}

fn write_optional_string(output: &mut String, key: &str, value: Option<&String>) {
    if let Some(value) = value {
        writeln!(output, "{key} = {}", toml_string(value))
            .expect("writing to string should not fail");
    }
}

fn write_model_streaming_toml(output: &mut String, streaming: &StreamingConfig) {
    if streaming == &StreamingConfig::default() {
        return;
    }
    output.push_str("[model.streaming]\n");
    writeln!(
        output,
        "no_progress_warning_secs = {}",
        streaming.no_progress_warning_secs
    )
    .expect("writing to string should not fail");
    writeln!(
        output,
        "no_progress_timeout_secs = {}",
        streaming.no_progress_timeout_secs
    )
    .expect("writing to string should not fail");
    writeln!(
        output,
        "tool_argument_repetition_window_bytes = {}",
        streaming.tool_argument_repetition_window_bytes
    )
    .expect("writing to string should not fail");
    output.push('\n');
}

fn write_model_toml(output: &mut String, model: &ModelConfig) {
    if model.provider_plugin_id.is_some()
        || model.model_id.is_some()
        || model.default_thinking_level.is_some()
        || model.reasoning != ReasoningConfig::default()
        || model.max_tool_rounds.is_some()
        || model.profile.is_some()
        || !model.aliases.is_empty()
        || !model.metadata.is_empty()
        || model.context_strategy != ContextStrategyConfig::default()
        || model.prompt_cache != PromptCacheConfig::default()
        || model.conversation_reuse != ConversationReuseConfig::default()
        || model.tool_output != ToolOutputConfig::default()
        || model.streaming != StreamingConfig::default()
        || model.retry != ModelRetryConfig::default()
        || model.compaction != CompactionConfig::default()
    {
        output.push_str("[model]\n");
        if let Some(profile) = &model.profile {
            writeln!(output, "profile = {}", toml_string(profile))
                .expect("writing to string should not fail");
        }
        if let Some(provider_plugin_id) = &model.provider_plugin_id {
            writeln!(
                output,
                "provider_plugin_id = {}",
                toml_string(provider_plugin_id)
            )
            .expect("writing to string should not fail");
        }
        if let Some(model_id) = &model.model_id {
            writeln!(output, "model_id = {}", toml_string(model_id))
                .expect("writing to string should not fail");
        }
        if let Some(level) = &model.default_thinking_level {
            writeln!(output, "default_thinking_level = \"{level:?}\"")
                .expect("writing to string should not fail");
        }
        write_reasoning_inline_toml(output, &model.reasoning);
        if let Some(max_tool_rounds) = model.max_tool_rounds {
            writeln!(output, "max_tool_rounds = {max_tool_rounds}")
                .expect("writing to string should not fail");
        }
        output.push('\n');
    }
    if model.context_strategy != ContextStrategyConfig::default() {
        output.push_str("[model.context_strategy]\n");
        writeln!(
            output,
            "mode = {}",
            toml_string(context_strategy_mode_name(model.context_strategy.mode))
        )
        .expect("writing to string should not fail");
        output.push('\n');
    }
    if model.prompt_cache != PromptCacheConfig::default() {
        output.push_str("[model.prompt_cache]\n");
        writeln!(
            output,
            "mode = {}",
            toml_string(prompt_cache_mode_name(model.prompt_cache.mode))
        )
        .expect("writing to string should not fail");
        output.push('\n');
    }
    if model.conversation_reuse != ConversationReuseConfig::default() {
        output.push_str("[model.conversation_reuse]\n");
        writeln!(
            output,
            "mode = {}",
            toml_string(conversation_reuse_mode_name(model.conversation_reuse.mode))
        )
        .expect("writing to string should not fail");
        output.push('\n');
    }
    write_model_tool_output_toml(output, &model.tool_output);
    write_model_streaming_toml(output, &model.streaming);
    write_model_retry_toml(output, &model.retry);
    if model.compaction != CompactionConfig::default() {
        write_model_compaction_toml(output, &model.compaction);
    }
    write_model_profiles_toml(output, &model.profiles);
    write_model_aliases_toml(output, &model.aliases);
    write_model_metadata_toml(output, &model.metadata);
}

fn write_reasoning_inline_toml(output: &mut String, reasoning: &ReasoningConfig) {
    if let Some(effort) = &reasoning.effort {
        writeln!(output, "reasoning_effort = {}", toml_string(effort))
            .expect("writing to string should not fail");
    }
    if let Some(summary) = &reasoning.summary {
        writeln!(output, "reasoning_summary = {}", toml_string(summary))
            .expect("writing to string should not fail");
    }
    if !reasoning.effort_values.is_empty() {
        write_string_array(output, "reasoning_effort_values", &reasoning.effort_values);
    }
    if !reasoning.summary_values.is_empty() {
        write_string_array(
            output,
            "reasoning_summary_values",
            &reasoning.summary_values,
        );
    }
    if let Some(default_effort) = &reasoning.default_effort {
        writeln!(
            output,
            "reasoning_default_effort = {}",
            toml_string(default_effort)
        )
        .expect("writing to string should not fail");
    }
    if let Some(default_summary) = &reasoning.default_summary {
        writeln!(
            output,
            "reasoning_default_summary = {}",
            toml_string(default_summary)
        )
        .expect("writing to string should not fail");
    }
    if let Some(supported) = reasoning.visible_summary_supported {
        writeln!(output, "reasoning_visible_summary_supported = {supported}")
            .expect("writing to string should not fail");
    }
    if let Some(supported) = reasoning.raw_reasoning_supported {
        writeln!(output, "reasoning_raw_supported = {supported}")
            .expect("writing to string should not fail");
    }
}

fn write_string_array(output: &mut String, key: &str, values: &[String]) {
    let rendered = values
        .iter()
        .map(|value| toml_string(value))
        .collect::<Vec<_>>()
        .join(", ");
    writeln!(output, "{key} = [{rendered}]").expect("writing to string should not fail");
}

fn write_model_profiles_toml(output: &mut String, profiles: &BTreeMap<String, ModelProfileConfig>) {
    for (profile_name, profile) in profiles {
        writeln!(output, "[model.profiles.{}]", toml_key(profile_name))
            .expect("writing to string should not fail");
        writeln!(
            output,
            "provider_plugin_id = {}",
            toml_string(&profile.provider_plugin_id)
        )
        .expect("writing to string should not fail");
        if let Some(model_id) = &profile.model_id {
            writeln!(output, "model_id = {}", toml_string(model_id))
                .expect("writing to string should not fail");
        }
        if let Some(auth_profile) = &profile.auth_profile {
            writeln!(output, "auth_profile = {}", toml_string(auth_profile))
                .expect("writing to string should not fail");
        }
        write_reasoning_inline_toml(output, &profile.reasoning);
        output.push('\n');
        write_string_map_table(
            output,
            &format!("model.profiles.{}.settings", toml_key(profile_name)),
            &profile.settings,
        );
        write_json_map_table(
            output,
            &format!("model.profiles.{}.request", toml_key(profile_name)),
            &profile.request,
        );
    }
}

fn write_model_aliases_toml(output: &mut String, aliases: &BTreeMap<String, ModelAliasConfig>) {
    for (alias_name, alias) in aliases {
        writeln!(output, "[model.aliases.{}]", toml_key(alias_name))
            .expect("writing to string should not fail");
        if let Some(provider_plugin_id) = &alias.provider_plugin_id {
            writeln!(
                output,
                "provider_plugin_id = {}",
                toml_string(provider_plugin_id)
            )
            .expect("writing to string should not fail");
        }
        writeln!(output, "model_id = {}", toml_string(&alias.model_id))
            .expect("writing to string should not fail");
        output.push('\n');
        write_json_map_table(
            output,
            &format!("model.aliases.{}.request", toml_key(alias_name)),
            &alias.request,
        );
    }
}

fn write_model_metadata_toml(
    output: &mut String,
    metadata: &BTreeMap<String, ModelMetadataConfig>,
) {
    for (model_id, metadata) in metadata {
        writeln!(output, "[model.metadata.{}]", toml_key(model_id))
            .expect("writing to string should not fail");
        if let Some(provider_plugin_id) = &metadata.provider_plugin_id {
            writeln!(
                output,
                "provider_plugin_id = {}",
                toml_string(provider_plugin_id)
            )
            .expect("writing to string should not fail");
        }
        if let Some(context_window) = metadata.context_window {
            writeln!(output, "context_window = {context_window}")
                .expect("writing to string should not fail");
        }
        if let Some(max_output_tokens) = metadata.max_output_tokens {
            writeln!(output, "max_output_tokens = {max_output_tokens}")
                .expect("writing to string should not fail");
        }
        output.push('\n');
    }
}

fn write_invariants_toml(output: &mut String, invariants: &InvariantsConfig) {
    if invariants == &InvariantsConfig::default() {
        return;
    }
    output.push_str("[invariants]\n");
    if !invariants.enabled {
        output.push_str("enabled = false\n");
    }
    if invariants.mode != InvariantGuidanceMode::Full {
        output.push_str("mode = \"relevant\"\n");
    }
    if invariants.max_selected != default_invariant_max_selected() {
        writeln!(output, "max_selected = {}", invariants.max_selected).expect("write to string");
    }
    if !invariants.include_task_summary {
        output.push_str("include_task_summary = false\n");
    }
    output.push('\n');

    if invariants.selector != InvariantSelectorConfig::default() {
        output.push_str("[invariants.selector]\n");
        if let Some(profile) = &invariants.selector.model_profile {
            writeln!(output, "model_profile = {}", toml_string(profile)).expect("write to string");
        }
        if let Some(timeout) = invariants.selector.initial_timeout_ms {
            writeln!(output, "initial_timeout_ms = {timeout}").expect("write to string");
        }
        if let Some(timeout) = invariants.selector.background_timeout_ms {
            writeln!(output, "background_timeout_ms = {timeout}").expect("write to string");
        }
        if invariants.selector.wait_for_background_on_next_prompt {
            output.push_str("wait_for_background_on_next_prompt = true\n");
        }
        if invariants.selector.cancel_on_timeout {
            output.push_str("cancel_on_timeout = true\n");
        }
        if invariants.selector.cancel_stale {
            output.push_str("cancel_stale = true\n");
        }
        if invariants.selector.on_timeout != InvariantSelectorTimeoutPolicy::Full {
            writeln!(
                output,
                "on_timeout = {}",
                toml_string(match invariants.selector.on_timeout {
                    InvariantSelectorTimeoutPolicy::Full => "full",
                    InvariantSelectorTimeoutPolicy::Previous => "previous",
                    InvariantSelectorTimeoutPolicy::Deterministic => "deterministic",
                    InvariantSelectorTimeoutPolicy::None => "none",
                })
            )
            .expect("write to string");
        }
        output.push('\n');
    }
}

fn write_system_prompt_toml(output: &mut String, system_prompt: &SystemPromptConfig) {
    if system_prompt == &SystemPromptConfig::default() {
        return;
    }
    output.push_str("[system_prompt]\n");
    if system_prompt.mode != SystemPromptMode::Default {
        writeln!(
            output,
            "mode = {}",
            toml_string(system_prompt_mode_name(system_prompt.mode))
        )
        .expect("write to string");
    }
    if let Some(text) = &system_prompt.text {
        writeln!(output, "text = {}", toml_string(text)).expect("write to string");
    }
    if let Some(max_chars) = system_prompt.repository_instructions_max_chars {
        writeln!(output, "repository_instructions_max_chars = {max_chars}")
            .expect("write to string");
    }
    if let Some(max_chars) = system_prompt.repository_invariants_max_chars {
        writeln!(output, "repository_invariants_max_chars = {max_chars}").expect("write to string");
    }
    if let Some(max_chars) = system_prompt.user_instructions_max_chars {
        writeln!(output, "user_instructions_max_chars = {max_chars}").expect("write to string");
    }
    if system_prompt.git_status_max_chars != default_git_status_max_chars() {
        writeln!(
            output,
            "git_status_max_chars = {}",
            system_prompt.git_status_max_chars
        )
        .expect("write to string");
    }
    output.push('\n');
    if system_prompt.sections != SystemPromptSectionsConfig::default() {
        output.push_str("[system_prompt.sections]\n");
        if !system_prompt.sections.current_datetime {
            output.push_str("current_datetime = false\n");
        }
        if !system_prompt.sections.execution_environment {
            output.push_str("execution_environment = false\n");
        }
        if !system_prompt.sections.hosting_environment {
            output.push_str("hosting_environment = false\n");
        }
        if !system_prompt.sections.locale {
            output.push_str("locale = false\n");
        }
        if !system_prompt.sections.git_revision {
            output.push_str("git_revision = false\n");
        }
        if !system_prompt.sections.runtime_mode {
            output.push_str("runtime_mode = false\n");
        }
        if system_prompt.sections.toolchain_context {
            output.push_str("toolchain_context = true\n");
        }
        if !system_prompt.sections.worktree_context {
            output.push_str("worktree_context = false\n");
        }
        if !system_prompt.sections.config_selection {
            output.push_str("config_selection = false\n");
        }
        if !system_prompt.sections.config_profile {
            output.push_str("config_profile = false\n");
        }
        if !system_prompt.sections.repository_invariants {
            output.push_str("repository_invariants = false\n");
        }
        if !system_prompt.sections.repository_context {
            output.push_str("repository_context = false\n");
        }
        if !system_prompt.sections.user_instructions {
            output.push_str("user_instructions = false\n");
        }
        if !system_prompt.sections.dynamic_repository_context {
            output.push_str("dynamic_repository_context = false\n");
        }
        if !system_prompt.sections.agent_suffix {
            output.push_str("agent_suffix = false\n");
        }
        if !system_prompt.sections.user_authority {
            output.push_str("user_authority = false\n");
        }
        if !system_prompt.sections.skill_catalog {
            output.push_str("skill_catalog = false\n");
        }
        if !system_prompt.sections.model_profile {
            output.push_str("model_profile = false\n");
        }
        output.push('\n');
    }
}

fn write_prompt_profile_toml(output: &mut String, profile: &PromptProfileConfig) {
    if profile == &PromptProfileConfig::default() {
        return;
    }
    let encoded = toml::to_string(profile).expect("prompt profile encodes as TOML");
    for line in encoded.lines() {
        if let Some(table) = line
            .strip_prefix('[')
            .and_then(|line| line.strip_suffix(']'))
        {
            writeln!(output, "[prompt_profile.{table}]").expect("write to string");
        } else if !line.is_empty() {
            output.push_str(line);
            output.push('\n');
        }
    }
    output.push('\n');
}

const fn system_prompt_mode_name(mode: SystemPromptMode) -> &'static str {
    match mode {
        SystemPromptMode::Default => "default",
        SystemPromptMode::Replace => "replace",
    }
}

fn write_presentation_toml(output: &mut String, presentation: &PresentationConfig) {
    if *presentation == PresentationConfig::default() {
        return;
    }
    write_presentation_rules_toml(output, &presentation.rules);
    if presentation.completion != CompletionConfig::default() {
        let completion = presentation.completion;
        writeln!(output, "[presentation.completion]").expect("writing to string should not fail");
        let match_mode = match completion.match_mode {
            CompletionMatchMode::Fuzzy => "fuzzy",
            CompletionMatchMode::Prefix => "prefix",
            CompletionMatchMode::Substring => "substring",
        };
        writeln!(output, "match_mode = {}", toml_string(match_mode))
            .expect("writing to string should not fail");
        writeln!(output, "sort_order = {}", toml_string("alphabetical"))
            .expect("writing to string should not fail");
        let filtered_sort_order = match completion.filtered_sort_order {
            CompletionFilteredSortOrder::Relevance => "relevance",
            CompletionFilteredSortOrder::Alphabetical => "alphabetical",
            CompletionFilteredSortOrder::Inherit => "inherit",
        };
        writeln!(
            output,
            "filtered_sort_order = {}",
            toml_string(filtered_sort_order)
        )
        .expect("writing to string should not fail");
        output.push('\n');
    }
    if presentation.streaming == PresentationStreamingConfig::default() {
        return;
    }
    let streaming = presentation.streaming;
    writeln!(output, "[presentation.streaming]").expect("writing to string should not fail");
    writeln!(output, "live = {}", toml_string(streaming.live.name()))
        .expect("writing to string should not fail");
    writeln!(output, "smooth = {}", streaming.smooth).expect("writing to string should not fail");
    writeln!(
        output,
        "curve = {}",
        toml_string(streaming_curve_name(streaming.curve))
    )
    .expect("writing to string should not fail");
    writeln!(
        output,
        "graphemes_per_second = {}",
        streaming.graphemes_per_second
    )
    .expect("writing to string should not fail");
    writeln!(output, "max_lag_ms = {}", streaming.max_lag_ms)
        .expect("writing to string should not fail");
    output.push('\n');
    for (name, kind) in [
        (
            "markdown",
            bcode_session_view_models::StreamingKind::Markdown,
        ),
        (
            "reasoning",
            bcode_session_view_models::StreamingKind::Reasoning,
        ),
        ("pages", bcode_session_view_models::StreamingKind::Pages),
        (
            "tool_previews",
            bcode_session_view_models::StreamingKind::ToolPreviews,
        ),
    ] {
        writeln!(output, "[presentation.streaming.{name}]")
            .expect("writing to string should not fail");
        writeln!(
            output,
            "live = {}",
            toml_string(streaming.kind_live(kind).name())
        )
        .expect("writing to string should not fail");
        if let Some(smooth) = streaming.kind_smooth(kind) {
            writeln!(output, "smooth = {}", smooth.name())
                .expect("writing to string should not fail");
        }
        if kind == bcode_session_view_models::StreamingKind::Pages {
            writeln!(output, "interval_ms = {}", streaming.pages.interval_ms)
                .expect("writing to string should not fail");
        }
        output.push('\n');
    }
}

const fn streaming_curve_name(curve: StreamingInterpolationCurveConfig) -> &'static str {
    match curve {
        StreamingInterpolationCurveConfig::Linear => "linear",
        StreamingInterpolationCurveConfig::EaseIn => "ease_in",
        StreamingInterpolationCurveConfig::EaseOut => "ease_out",
        StreamingInterpolationCurveConfig::EaseInOut => "ease_in_out",
    }
}

fn write_presentation_rules_toml(
    output: &mut String,
    rules: &[bcode_presentation_policy_models::PresentationRule],
) {
    #[derive(Serialize)]
    struct Rules<'a> {
        rules: &'a [bcode_presentation_policy_models::PresentationRule],
    }
    #[derive(Serialize)]
    struct Section<'a> {
        presentation: Rules<'a>,
    }
    if rules.is_empty() {
        return;
    }
    let encoded = toml::to_string(&Section {
        presentation: Rules { rules },
    })
    .expect("presentation rules are TOML-representable");
    output.push_str(&encoded);
    output.push('\n');
}

fn write_tui_toml(output: &mut String, tui: &TuiConfig) {
    write_tui_theme_toml(output, &tui.theme);
    if !tui.keybindings.is_empty() {
        write_tui_keybinding_section(output, "chat", &tui.keybindings.chat);
        write_tui_keybinding_section(output, "permission", &tui.keybindings.permission);
        write_tui_keybinding_section(output, "session_picker", &tui.keybindings.session_picker);
        write_tui_keybinding_section(output, "skill_picker", &tui.keybindings.skill_picker);
        for (scope, bindings) in &tui.keybindings.scopes {
            write_tui_keybinding_section(output, &format!("scopes.{}", toml_key(scope)), bindings);
        }
    }
    write_tui_mouse_toml(output, &tui.mouse);
    write_tui_selection_toml(output, tui.selection);
    write_tui_interactions_toml(output, tui.interactions);
    write_tui_markdown_toml(output, tui.markdown);
    writeln!(output, "[tui.thinking]").expect("writing to string should not fail");
    writeln!(output, "show = {}", tui.thinking.show).expect("writing to string should not fail");
    writeln!(
        output,
        "mode = \"{}\"",
        tui_thinking_mode_name(tui.thinking.mode)
    )
    .expect("writing to string should not fail");
}

fn write_tui_selection_toml(output: &mut String, selection: TuiSelectionConfig) {
    if selection == TuiSelectionConfig::default() {
        return;
    }
    writeln!(output, "[tui.selection]").expect("writing to string should not fail");
    writeln!(
        output,
        "auto_copy_on_mouse_release = {}",
        selection.auto_copy_on_mouse_release
    )
    .expect("writing to string should not fail");
    writeln!(output, "clear_after_copy = {}", selection.clear_after_copy)
        .expect("writing to string should not fail");
    writeln!(output, "clear_delay_ms = {}", selection.clear_delay_ms)
        .expect("writing to string should not fail");
}

fn write_tui_theme_toml(output: &mut String, theme: &TuiThemeConfig) {
    if theme == &TuiThemeConfig::default() {
        return;
    }
    writeln!(output, "[tui.theme]").expect("writing to string should not fail");
    writeln!(output, "name = {}", toml_string(&theme.name))
        .expect("writing to string should not fail");
    if let Some(profile) = &theme.profile {
        writeln!(output, "profile = {}", toml_string(profile))
            .expect("writing to string should not fail");
    }
    if !theme.overlays.is_empty() {
        write!(output, "overlays = [").expect("writing to string should not fail");
        for (index, overlay) in theme.overlays.iter().enumerate() {
            if index > 0 {
                output.push_str(", ");
            }
            output.push_str(&toml_string(overlay));
        }
        output.push_str("]\n");
    }
    writeln!(
        output,
        "variant = {}",
        toml_string(match theme.variant {
            TuiThemeVariant::Auto => "auto",
            TuiThemeVariant::Dark => "dark",
            TuiThemeVariant::Light => "light",
        })
    )
    .expect("writing to string should not fail");
    if !theme.paths.is_empty() {
        write!(output, "paths = [").expect("writing to string should not fail");
        for (index, path) in theme.paths.iter().enumerate() {
            if index > 0 {
                output.push_str(", ");
            }
            output.push_str(&toml_string(&path.to_string_lossy()));
        }
        output.push_str("]\n");
    }
    writeln!(
        output,
        "agent_accent = {}",
        toml_string(match theme.agent_accent {
            TuiAgentAccentPolicy::ThemeOnly => "theme_only",
            TuiAgentAccentPolicy::AgentWithThemeFallback => "agent_with_theme_fallback",
        })
    )
    .expect("writing to string should not fail");
    writeln!(
        output,
        "accent_transition = {}",
        toml_string(match theme.accent_transition {
            TuiAccentTransitionMode::Immediate => "immediate",
            TuiAccentTransitionMode::Transition => "transition",
        })
    )
    .expect("writing to string should not fail");
    if let Some(accent_transition_ms) = theme.accent_transition_ms {
        writeln!(output, "accent_transition_ms = {accent_transition_ms}")
            .expect("writing to string should not fail");
    }
    writeln!(
        output,
        "accent_transition_curve = {}",
        toml_string(match theme.accent_transition_curve {
            TuiAccentTransitionCurve::Linear => "linear",
            TuiAccentTransitionCurve::EaseIn => "ease_in",
            TuiAccentTransitionCurve::EaseOut => "ease_out",
            TuiAccentTransitionCurve::EaseInOut => "ease_in_out",
        })
    )
    .expect("writing to string should not fail");
    if theme.terminal_palette == TuiTerminalPalette::Terminal {
        writeln!(output, "terminal_palette = \"terminal\"")
            .expect("writing to string should not fail");
    }
    write_tui_theme_contrast_toml(output, &theme.contrast_preferences());
    output.push('\n');
}

/// `value` as an inline TOML value.
fn inline_toml(value: &impl Serialize) -> String {
    toml::Value::try_from(value).map_or_else(|_| String::new(), |value| value.to_string())
}

/// Write the non-default contrast and color keys of `[tui.theme]`, with the per-theme overrides as
/// inline tables so they stay inside the section.
fn write_tui_theme_contrast_toml(
    output: &mut String,
    contrast: &bcode_tui_theme_models::ContrastPreferences,
) {
    if !contrast.contrast.is_exact() {
        writeln!(output, "contrast = {}", contrast.contrast.get())
            .expect("writing to string should not fail");
    }
    if contrast.minimum_contrast != bcode_tui_theme_models::MinimumContrast::OFF {
        writeln!(
            output,
            "minimum_contrast = {}",
            inline_toml(&contrast.minimum_contrast)
        )
        .expect("writing to string should not fail");
    }
    if contrast.contrast_parts != bcode_tui_theme_models::ContrastParts::ALL {
        writeln!(
            output,
            "contrast_parts = {}",
            inline_toml(&contrast.contrast_parts)
        )
        .expect("writing to string should not fail");
    }
    if !contrast.vibrance.is_exact() {
        writeln!(output, "vibrance = {}", contrast.vibrance.get())
            .expect("writing to string should not fail");
    }
    if !contrast.richness.is_exact() {
        writeln!(output, "richness = {}", contrast.richness.get())
            .expect("writing to string should not fail");
    }
    if !contrast.background_tint.is_exact() {
        writeln!(
            output,
            "background_tint = {}",
            contrast.background_tint.get()
        )
        .expect("writing to string should not fail");
    }
    if contrast.color_parts != bcode_tui_theme_models::ColorParts::ALL {
        writeln!(
            output,
            "color_parts = {}",
            inline_toml(&contrast.color_parts)
        )
        .expect("writing to string should not fail");
    }
    if !contrast.overrides.is_empty() {
        write!(output, "overrides = {{ ").expect("writing to string should not fail");
        for (index, (theme, values)) in contrast.overrides.iter().enumerate() {
            if index > 0 {
                output.push_str(", ");
            }
            write!(output, "{} = {}", toml_string(theme), inline_toml(values))
                .expect("writing to string should not fail");
        }
        output.push_str(" }\n");
    }
}

const fn tui_thinking_mode_name(mode: TuiThinkingMode) -> &'static str {
    match mode {
        TuiThinkingMode::All => "all",
        TuiThinkingMode::Summary => "summary",
        TuiThinkingMode::Raw => "raw",
    }
}

fn write_tui_interactions_toml(output: &mut String, interactions: TuiInteractionConfig) {
    if interactions == TuiInteractionConfig::default() {
        return;
    }
    writeln!(output, "[tui.interactions]").expect("writing to string should not fail");
    writeln!(
        output,
        "placement = {}",
        toml_string(match interactions.placement {
            TuiInteractionPlacement::Transcript => "transcript",
            TuiInteractionPlacement::Pinned => "pinned",
        })
    )
    .expect("writing to string should not fail");
    writeln!(
        output,
        "offscreen_focus = {}",
        toml_string(match interactions.offscreen_focus {
            TuiInteractionOffscreenFocus::Retain => "retain",
            TuiInteractionOffscreenFocus::Suspend => "suspend",
        })
    )
    .expect("writing to string should not fail");
    output.push('\n');
}

fn write_tui_markdown_toml(output: &mut String, markdown: TuiMarkdownConfig) {
    if markdown == TuiMarkdownConfig::default() {
        return;
    }
    writeln!(output, "[tui.markdown]").expect("writing to string should not fail");
    writeln!(output, "network_images = {}", markdown.network_images)
        .expect("writing to string should not fail");
    writeln!(output, "mermaid = {}", markdown.mermaid).expect("writing to string should not fail");
    writeln!(output, "html = \"{}\"", markdown.html.as_str())
        .expect("writing to string should not fail");
}

fn write_tui_mouse_toml(output: &mut String, mouse: &TuiMouseConfig) {
    if mouse == &TuiMouseConfig::default() {
        return;
    }
    writeln!(output, "[tui.mouse]").expect("writing to string should not fail");
    writeln!(
        output,
        "selection_autoscroll = {}",
        mouse.selection_autoscroll
    )
    .expect("writing to string should not fail");
    writeln!(output, "scroll_rows = {}", mouse.scroll_rows)
        .expect("writing to string should not fail");
    writeln!(output, "multi_click_ms = {}", mouse.multi_click_ms)
        .expect("writing to string should not fail");
    writeln!(
        output,
        "multi_click_max_distance = {}",
        mouse.multi_click_max_distance
    )
    .expect("writing to string should not fail");
    writeln!(
        output,
        "double_click_select = {}",
        toml_string(tui_mouse_click_selection_name(mouse.double_click_select))
    )
    .expect("writing to string should not fail");
    writeln!(
        output,
        "triple_click_select = {}",
        toml_string(tui_mouse_click_selection_name(mouse.triple_click_select))
    )
    .expect("writing to string should not fail");
    output.push('\n');
}

const fn tui_mouse_click_selection_name(selection: TuiMouseClickSelection) -> &'static str {
    match selection {
        TuiMouseClickSelection::Disabled => "disabled",
        TuiMouseClickSelection::Word => "word",
        TuiMouseClickSelection::Line => "line",
        TuiMouseClickSelection::All => "all",
    }
}

fn write_tui_keybinding_section(
    output: &mut String,
    section: &str,
    bindings: &BTreeMap<String, String>,
) {
    if bindings.is_empty() {
        return;
    }
    writeln!(output, "[tui.keybindings.{section}]").expect("writing to string should not fail");
    for (key, action) in bindings {
        writeln!(output, "{} = {}", toml_string(key), toml_string(action))
            .expect("writing to string should not fail");
    }
    output.push('\n');
}

fn write_agents_toml(
    output: &mut String,
    agents: &BTreeMap<String, bcode_agent_policy_models::AgentConfig>,
) {
    for (agent_id, agent) in agents {
        if !agent.tools.is_empty() {
            writeln!(output, "[agent.{}.tools]", toml_table_key(agent_id))
                .expect("writing to string should not fail");
            for (tool, enabled) in &agent.tools {
                writeln!(output, "{} = {}", toml_string(tool), enabled)
                    .expect("writing to string should not fail");
            }
            output.push('\n');
        }

        let permission = &agent.permission;
        let has_permission = !permission.command.is_empty()
            || !permission.command_patterns.is_empty()
            || permission.command_policy.is_some()
            || !permission.tools.is_empty()
            || !permission.read.is_empty()
            || !permission.write.is_empty()
            || !permission.edit.is_empty()
            || !permission.web.is_empty()
            || permission.external_directory
                != bcode_agent_policy_models::default_external_directory_action();
        if !has_permission {
            continue;
        }

        writeln!(output, "[agent.{}.permission]", toml_table_key(agent_id))
            .expect("writing to string should not fail");
        if permission.external_directory
            != bcode_agent_policy_models::default_external_directory_action()
        {
            writeln!(
                output,
                "external_directory = {}",
                toml_string(action_name(permission.external_directory))
            )
            .expect("writing to string should not fail");
        }
        write_action_map(output, "command", &permission.command);
        write_action_map(output, "command_patterns", &permission.command_patterns);
        write_action_map(output, "tools", &permission.tools);
        if let Some(policy) = &permission.command_policy {
            let value = toml::Value::try_from(policy).expect("command policy is TOML serializable");
            writeln!(output, "command_policy = {value}")
                .expect("writing to string should not fail");
        }
        write_action_map(output, "read", &permission.read);
        write_action_map(output, "write", &permission.write);
        write_action_map(output, "edit", &permission.edit);
        write_action_map(output, "web", &permission.web);
        output.push('\n');
    }
}

fn write_action_map(
    output: &mut String,
    name: &str,
    map: &BTreeMap<String, bcode_agent_policy_models::Action>,
) {
    if map.is_empty() {
        return;
    }
    output.push_str(name);
    output.push_str(" = { ");
    let mut first = true;
    for (pattern, action) in map {
        if !first {
            output.push_str(", ");
        }
        first = false;
        write!(
            output,
            "{} = {}",
            toml_string(pattern),
            toml_string(action_name(*action))
        )
        .expect("writing to string should not fail");
    }
    output.push_str(" }\n");
}

const fn context_strategy_mode_name(mode: ContextStrategyMode) -> &'static str {
    match mode {
        ContextStrategyMode::ProviderReuse => "provider_reuse",
        ContextStrategyMode::ExplicitCachedTranscript => "explicit_cached_transcript",
    }
}

const fn prompt_cache_mode_name(mode: bcode_model::PromptCacheMode) -> &'static str {
    match mode {
        bcode_model::PromptCacheMode::Off => "off",
        bcode_model::PromptCacheMode::Auto => "auto",
        bcode_model::PromptCacheMode::Aggressive => "aggressive",
    }
}

const fn conversation_reuse_mode_name(mode: bcode_model::ConversationReuseMode) -> &'static str {
    match mode {
        bcode_model::ConversationReuseMode::Off => "off",
        bcode_model::ConversationReuseMode::Auto => "auto",
    }
}

const fn compaction_backend_name(backend: CompactionBackend) -> &'static str {
    match backend {
        CompactionBackend::Auto => "auto",
        CompactionBackend::ProviderNative => "provider_native",
        CompactionBackend::Local => "local",
    }
}

const fn compaction_mode_name(mode: CompactionMode) -> &'static str {
    match mode {
        CompactionMode::Off => "off",
        CompactionMode::OnOverflow => "on_overflow",
        CompactionMode::Proactive => "proactive",
        CompactionMode::ProactiveAndOverflow => "proactive_and_overflow",
        CompactionMode::Auto => "auto",
    }
}

const fn action_name(action: bcode_agent_policy_models::Action) -> &'static str {
    match action {
        bcode_agent_policy_models::Action::Allow => "allow",
        bcode_agent_policy_models::Action::Ask => "ask",
        bcode_agent_policy_models::Action::Deny => "deny",
    }
}

fn toml_table_key(key: &str) -> String {
    let needs_quoting = key.is_empty()
        || !key
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
    if needs_quoting {
        toml_string(key)
    } else {
        key.to_string()
    }
}

fn write_auth_toml(output: &mut String, auth: &AuthConfig) {
    if let Some(openai) = &auth.openai {
        output.push_str("[auth.openai]\n");
        writeln!(output, "backend = {}", toml_string(&openai.backend))
            .expect("writing to string should not fail");
        writeln!(
            output,
            "mode = {}",
            toml_string(auth_mode_name(&openai.mode))
        )
        .expect("writing to string should not fail");
        writeln!(output, "profile = {}", toml_string(&openai.profile))
            .expect("writing to string should not fail");
        if let Some(vault) = &openai.vault {
            writeln!(
                output,
                "vault = {}",
                toml_string(&vault.display().to_string())
            )
            .expect("writing to string should not fail");
        }
        output.push('\n');
    }
    for (profile_name, profile) in &auth.profiles {
        writeln!(output, "[auth.profiles.{}]", toml_key(profile_name))
            .expect("writing to string should not fail");
        writeln!(output, "backend = {}", toml_string(&profile.backend))
            .expect("writing to string should not fail");
        if let Some(provider_id) = &profile.provider_id {
            writeln!(output, "provider_id = {}", toml_string(provider_id))
                .expect("writing to string should not fail");
        }
        if let Some(owner_plugin_id) = &profile.owner_plugin_id {
            writeln!(output, "owner_plugin_id = {}", toml_string(owner_plugin_id))
                .expect("writing to string should not fail");
        }
        if let Some(scheme) = &profile.scheme {
            writeln!(output, "scheme = {}", toml_string(scheme))
                .expect("writing to string should not fail");
        }
        output.push('\n');
        write_auth_mapping_tables(output, profile_name, &profile.map);
        write_string_map_table(
            output,
            &format!("auth.profiles.{}.settings", toml_key(profile_name)),
            &profile.settings,
        );
    }
}

const fn auth_mode_name(mode: &AuthMode) -> &'static str {
    match mode {
        AuthMode::ApiKey => "api_key",
        AuthMode::ChatGpt => "chatgpt",
    }
}

fn write_skills_toml(output: &mut String, skills: &SkillsConfig) {
    if skills == &SkillsConfig::default() {
        return;
    }
    output.push_str("[skills]\n");
    if !skills.enabled {
        output.push_str("enabled = false\n");
    }
    if skills.auto_activate != SkillAutoActivateMode::Suggest {
        writeln!(
            output,
            "auto_activate = {}",
            toml_string(skill_auto_activate_mode_name(skills.auto_activate))
        )
        .expect("write to string");
    }
    if !skills.include_repo_skills {
        output.push_str("include_repo_skills = false\n");
    }
    if !skills.include_generic_repo_skills {
        output.push_str("include_generic_repo_skills = false\n");
    }
    if !skills.include_user_skills {
        output.push_str("include_user_skills = false\n");
    }
    if !skills.include_compat_claude_skills {
        output.push_str("include_compat_claude_skills = false\n");
    }
    if let Some(max_context_bytes) = skills.max_context_bytes {
        writeln!(output, "max_context_bytes = {max_context_bytes}").expect("write to string");
    }
    if skills.max_skill_file_bytes != default_skill_file_bytes() {
        writeln!(
            output,
            "max_skill_file_bytes = {}",
            skills.max_skill_file_bytes
        )
        .expect("write to string");
    }
    if skills.preview_max_chars != default_skill_preview_chars() {
        writeln!(output, "preview_max_chars = {}", skills.preview_max_chars)
            .expect("write to string");
    }
    if !skills.follow_symlinks {
        output.push_str("follow_symlinks = false\n");
    }
    output.push('\n');

    if skills.prompt != SkillPromptConfig::default() {
        output.push_str("[skills.prompt]\n");
        if skills.prompt.catalog != SkillPromptCatalogMode::Summary {
            writeln!(
                output,
                "catalog = {}",
                toml_string(skill_prompt_catalog_mode_name(skills.prompt.catalog))
            )
            .expect("write to string");
        }
        if let Some(max_bytes) = skills.prompt.max_bytes {
            writeln!(output, "max_bytes = {max_bytes}").expect("write to string");
        }
        if let Some(max_description_chars) = skills.prompt.max_description_chars {
            writeln!(output, "max_description_chars = {max_description_chars}")
                .expect("write to string");
        }
        if !skills.prompt.include_sources {
            output.push_str("include_sources = false\n");
        }
        if skills.prompt.include_keywords {
            output.push_str("include_keywords = true\n");
        }
        output.push('\n');
    }

    if !skills.sources.paths.is_empty() {
        output.push_str("[skills.sources]\npaths = [");
        for (index, path) in skills.sources.paths.iter().enumerate() {
            if index > 0 {
                output.push_str(", ");
            }
            output.push_str(&toml_string(&path.to_string_lossy()));
        }
        output.push_str("]\n\n");
    }

    if !skills.disabled.ids.is_empty() {
        output.push_str("[skills.disabled]\n");
        write_string_set(output, "ids", &skills.disabled.ids);
        output.push('\n');
    }
}

const fn skill_auto_activate_mode_name(mode: SkillAutoActivateMode) -> &'static str {
    match mode {
        SkillAutoActivateMode::Off => "off",
        SkillAutoActivateMode::Suggest => "suggest",
        SkillAutoActivateMode::On => "on",
    }
}

const fn skill_prompt_catalog_mode_name(mode: SkillPromptCatalogMode) -> &'static str {
    match mode {
        SkillPromptCatalogMode::Off => "off",
        SkillPromptCatalogMode::NamesOnly => "names_only",
        SkillPromptCatalogMode::Summary => "summary",
    }
}

fn write_observability_toml(output: &mut String, observability: &ObservabilityConfig) {
    if observability == &ObservabilityConfig::default() {
        return;
    }
    output.push_str("[observability]\n");
    writeln!(
        output,
        "level = {}",
        toml_string(observability_level_name(observability.level))
    )
    .expect("writing to string should not fail");
    if observability.persist_model_requests {
        output.push_str("persist_model_requests = true\n");
    }
    if !observability.persist_tool_io {
        output.push_str("persist_tool_io = false\n");
    }
    if observability.max_blob_bytes != default_max_trace_blob_bytes() {
        writeln!(output, "max_blob_bytes = {}", observability.max_blob_bytes)
            .expect("writing to string should not fail");
    }
    output.push('\n');
}

const fn observability_level_name(level: ObservabilityLevel) -> &'static str {
    match level {
        ObservabilityLevel::Off => "off",
        ObservabilityLevel::Standard => "standard",
        ObservabilityLevel::Debug => "debug",
        ObservabilityLevel::Raw => "raw",
    }
}

fn write_plugins_toml(output: &mut String, plugins: &PluginConfig) {
    if plugins == &PluginConfig::default() {
        return;
    }
    output.push_str("[plugins]\n");
    if plugins.default != PluginDefaultMode::Bundled {
        writeln!(
            output,
            "default = {}",
            toml_string(plugin_default_mode_name(plugins.default))
        )
        .expect("writing to string should not fail");
    }
    write_string_set(output, "enabled", &plugins.enabled);
    write_string_set(output, "disabled", &plugins.disabled);
    output.push('\n');
    for (plugin_id, source) in &plugins.sources {
        writeln!(output, "[plugins.sources.{}]", toml_table_key(plugin_id))
            .expect("writing to string should not fail");
        match source {
            PluginSourceOverride::Bundled => output.push_str("kind = \"bundled\"\n"),
            PluginSourceOverride::Dynamic { path } => {
                output.push_str("kind = \"dynamic\"\n");
                writeln!(output, "path = {}", toml_string(&path.to_string_lossy()))
                    .expect("writing to string should not fail");
            }
        }
        output.push('\n');
    }
    for (plugin_id, value) in &plugins.config {
        if let Some(table) = value.as_table() {
            writeln!(output, "[plugins.config.{}]", toml_table_key(plugin_id))
                .expect("writing to string should not fail");
            for (key, value) in table {
                write_toml_value(output, key, value);
            }
            output.push('\n');
        }
    }
}

fn write_tools_toml(output: &mut String, tools: &ToolsConfig) {
    if tools == &ToolsConfig::default() {
        return;
    }
    output.push_str("[tools]\n");
    if tools.default != ToolDefaultMode::Agent {
        writeln!(
            output,
            "default = {}",
            toml_string(tool_default_mode_name(tools.default))
        )
        .expect("writing to string should not fail");
    }
    write_string_set(output, "enabled", &tools.enabled);
    write_string_set(output, "disabled", &tools.disabled);
    output.push('\n');
}

const fn plugin_default_mode_name(mode: PluginDefaultMode) -> &'static str {
    match mode {
        PluginDefaultMode::Bundled => "bundled",
        PluginDefaultMode::None => "none",
        PluginDefaultMode::All => "all",
    }
}

const fn tool_default_mode_name(mode: ToolDefaultMode) -> &'static str {
    match mode {
        ToolDefaultMode::Agent => "agent",
        ToolDefaultMode::None => "none",
        ToolDefaultMode::All => "all",
    }
}

fn write_toml_value(output: &mut String, key: &str, value: &toml::Value) {
    let encoded = toml_value_literal(value);
    writeln!(output, "{} = {}", toml_key(key), encoded.trim())
        .expect("writing to string should not fail");
}

fn toml_value_literal(value: &toml::Value) -> String {
    match value {
        toml::Value::String(value) => toml_string(value),
        toml::Value::Integer(value) => value.to_string(),
        toml::Value::Float(value) => value.to_string(),
        toml::Value::Boolean(value) => value.to_string(),
        toml::Value::Datetime(value) => value.to_string(),
        toml::Value::Array(values) => {
            let values = values
                .iter()
                .map(toml_value_literal)
                .collect::<Vec<_>>()
                .join(", ");
            format!("[{values}]")
        }
        toml::Value::Table(_) => "{}".to_string(),
    }
}

fn write_string_set(output: &mut String, key: &str, values: &BTreeSet<String>) {
    if values.is_empty() {
        return;
    }
    let values = values
        .iter()
        .map(|value| toml_string(value))
        .collect::<Vec<_>>()
        .join(", ");
    writeln!(output, "{key} = [{values}]").expect("writing to string should not fail");
}

fn write_auth_mapping_tables(
    output: &mut String,
    profile_name: &str,
    values: &BTreeMap<String, AuthCredentialMapping>,
) {
    if values.is_empty() {
        return;
    }
    for (credential, mapping) in values {
        writeln!(
            output,
            "[auth.profiles.{}.map.{}]",
            toml_key(profile_name),
            toml_key(credential)
        )
        .expect("writing to string should not fail");
        if let Some(env) = &mapping.env {
            writeln!(output, "env = {}", toml_string(env))
                .expect("writing to string should not fail");
        }
        if let Some(key) = &mapping.key {
            writeln!(output, "key = {}", toml_string(key))
                .expect("writing to string should not fail");
        }
        output.push('\n');
    }
}

fn write_string_map_table(output: &mut String, table: &str, values: &BTreeMap<String, String>) {
    if values.is_empty() {
        return;
    }
    writeln!(output, "[{table}]").expect("writing to string should not fail");
    for (key, value) in values {
        writeln!(output, "{} = {}", toml_key(key), toml_string(value))
            .expect("writing to string should not fail");
    }
    output.push('\n');
}

fn write_json_map_table(
    output: &mut String,
    table: &str,
    values: &BTreeMap<String, serde_json::Value>,
) {
    if values.is_empty() {
        return;
    }
    writeln!(output, "[{table}]").expect("writing to string should not fail");
    for (key, value) in values {
        write_json_toml_value(output, table, key, value);
    }
    output.push('\n');
}

fn write_json_toml_value(output: &mut String, table: &str, key: &str, value: &serde_json::Value) {
    match value {
        serde_json::Value::Object(values) => {
            output.push('\n');
            writeln!(output, "[{table}.{}]", toml_key(key))
                .expect("writing to string should not fail");
            for (child_key, child_value) in values {
                write_json_toml_value(
                    output,
                    &format!("{table}.{}", toml_key(key)),
                    child_key,
                    child_value,
                );
            }
        }
        serde_json::Value::Array(values) => {
            let values = values
                .iter()
                .map(json_toml_inline_value)
                .collect::<Vec<_>>()
                .join(", ");
            writeln!(output, "{} = [{values}]", toml_key(key))
                .expect("writing to string should not fail");
        }
        _ => writeln!(
            output,
            "{} = {}",
            toml_key(key),
            json_toml_inline_value(value)
        )
        .expect("writing to string should not fail"),
    }
}

fn json_toml_inline_value(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::Null => "\"\"".to_string(),
        serde_json::Value::Bool(value) => value.to_string(),
        serde_json::Value::Number(value) => value.to_string(),
        serde_json::Value::String(value) => toml_string(value),
        serde_json::Value::Array(values) => format!(
            "[{}]",
            values
                .iter()
                .map(json_toml_inline_value)
                .collect::<Vec<_>>()
                .join(", ")
        ),
        serde_json::Value::Object(_) => toml_string(&value.to_string()),
    }
}

fn toml_key(value: &str) -> String {
    if value
        .chars()
        .all(|character| character.is_ascii_alphanumeric() || matches!(character, '_' | '-'))
    {
        value.to_string()
    } else {
        toml_string(value)
    }
}

fn toml_string(value: &str) -> String {
    bcode_config_layers::toml_basic_string(value)
}

/// Load configuration from default paths.
///
/// # Errors
///
/// Returns an error if an existing config layer cannot be read, parsed, or composed.
pub fn load_config() -> Result<BcodeConfig, ConfigError> {
    load_config_with_environment(&ProcessConfigEnvironment)
}

/// Load configuration from default paths for an explicit environment.
///
/// # Errors
///
/// Returns an error if an existing config layer cannot be read, parsed, or composed.
pub fn load_config_with_environment(
    environment: &impl ConfigEnvironment,
) -> Result<BcodeConfig, ConfigError> {
    let overrides = effective_config_overrides(environment);
    load_config_from_paths_with_overrides_and_environment(
        &default_config_paths_with_environment(environment),
        &overrides,
        environment,
    )
}

/// Load configuration from default paths with explicit overrides.
///
/// # Errors
///
/// Returns an error if an existing config layer cannot be read, parsed, or composed.
pub fn load_config_with_overrides(
    overrides: &ConfigLoadOverrides,
) -> Result<BcodeConfig, ConfigError> {
    load_config_with_environment_and_overrides(&ProcessConfigEnvironment, overrides)
}

/// Load configuration from default paths with explicit environment and overrides.
///
/// # Errors
///
/// Returns an error if an existing config layer cannot be read, parsed, or composed.
pub fn load_config_with_environment_and_overrides(
    environment: &impl ConfigEnvironment,
    overrides: &ConfigLoadOverrides,
) -> Result<BcodeConfig, ConfigError> {
    load_config_from_paths_with_overrides_and_environment(
        &default_config_paths_with_environment(environment),
        overrides,
        environment,
    )
}

/// Load and merge configuration from the provided paths.
///
/// Missing paths are ignored. Existing files are merged in the order provided.
/// Process-scoped overrides are honored when present; `BCODE_CONFIG`, `BCODE_CONFIG_TOML` and
/// `BCODE_MODEL_PROFILE` are not read.
///
/// # Errors
///
/// Returns an error if an existing config layer cannot be read, parsed, or composed.
pub fn load_config_from_paths(paths: &[PathBuf]) -> Result<BcodeConfig, ConfigError> {
    load_config_from_paths_with_environment(paths, &ProcessConfigEnvironment)
}

/// Load and merge configuration from paths with an explicit environment.
///
/// Missing paths are ignored. Existing files are merged in the order provided.
/// Process-scoped overrides are honored when present; `BCODE_CONFIG`, `BCODE_CONFIG_TOML` and
/// `BCODE_MODEL_PROFILE` are not read.
///
/// # Errors
///
/// Returns an error if an existing config layer cannot be read, parsed, or composed.
pub fn load_config_from_paths_with_environment(
    paths: &[PathBuf],
    environment: &impl ConfigEnvironment,
) -> Result<BcodeConfig, ConfigError> {
    let process_overrides = process_config_overrides()
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    process_overrides.as_ref().map_or_else(
        || {
            load_config_from_paths_with_overrides_and_environment(
                paths,
                &ConfigLoadOverrides::default(),
                environment,
            )
        },
        |overrides| {
            load_config_from_paths_with_overrides_and_environment(paths, overrides, environment)
        },
    )
}

fn effective_config_overrides(environment: &impl ConfigEnvironment) -> ConfigLoadOverrides {
    process_config_overrides()
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
        .unwrap_or_else(|| {
            ConfigLoadOverrides::from_config_environment_with_cli(environment, None, None)
        })
}

/// Load composed raw configuration from default paths.
///
/// # Errors
///
/// Returns an error if an existing config layer cannot be read, parsed, or composed.
pub fn load_composed_config_value() -> Result<toml::Value, ConfigError> {
    let overrides = effective_config_overrides(&ProcessConfigEnvironment);
    load_composed_config_value_with_overrides(&overrides)
}

/// Load composed raw configuration from default paths with explicit overrides.
///
/// # Errors
///
/// Returns an error if an existing config layer cannot be read, parsed, or composed.
pub fn load_composed_config_value_with_overrides(
    overrides: &ConfigLoadOverrides,
) -> Result<toml::Value, ConfigError> {
    let raw = merged_raw_config_value_with_overrides(&default_config_paths(), overrides)?;
    let (mut resolved, _resolution) = resolve_composed_config_value(&raw)?;
    contexts::apply_profile_override(&mut resolved, overrides)?;
    invocation_selection::apply(&mut resolved, overrides)?;
    Ok(resolved)
}

/// Encode a fully resolved configuration for transport across a process boundary.
///
/// # Errors
///
/// Returns an error when the configuration cannot be serialized as TOML.
pub fn encode_effective_config(config: &BcodeConfig) -> Result<String, ConfigError> {
    toml::to_string(config).map_err(|source| ConfigError::Composition {
        message: format!("failed to encode effective config: {source}"),
    })
}

/// Decode a fully resolved configuration received from a trusted local client.
///
/// # Errors
///
/// Returns an error when the TOML is invalid or fails configuration validation.
pub fn decode_effective_config(contents: &str) -> Result<BcodeConfig, ConfigError> {
    let value = parse_raw_toml_config(contents, "client effective config")?;
    let config = validate_config_value(value, "client effective config")?;
    contexts::validate_effective(&config)?;
    Ok(config)
}

/// Load and merge configuration from paths with explicit override layers.
///
/// Precedence is: base config, provided paths, env config file, env raw TOML,
/// CLI config file, CLI raw TOML.
///
/// # Errors
///
/// Returns an error if an existing config layer cannot be read, parsed, or composed.
pub fn load_config_from_paths_with_overrides(
    paths: &[PathBuf],
    overrides: &ConfigLoadOverrides,
) -> Result<BcodeConfig, ConfigError> {
    load_config_from_paths_with_overrides_and_environment(
        paths,
        overrides,
        &ProcessConfigEnvironment,
    )
}

fn load_config_from_paths_with_overrides_and_environment(
    paths: &[PathBuf],
    overrides: &ConfigLoadOverrides,
    environment: &impl ConfigEnvironment,
) -> Result<BcodeConfig, ConfigError> {
    load_config_reporting_startup_fallback(paths, overrides, environment).map(|(config, _)| config)
}

/// Load like `load_config_from_paths_with_overrides_and_environment`, also returning the
/// remembered startup selection when it supplied the model fallback.
fn load_config_reporting_startup_fallback(
    paths: &[PathBuf],
    overrides: &ConfigLoadOverrides,
    environment: &impl ConfigEnvironment,
) -> Result<(BcodeConfig, Option<startup::StartupSelection>), ConfigError> {
    let result = (|| {
        let raw = merged_raw_config_value_with_overrides(paths, overrides)?;
        let (mut resolved, _resolution) = resolve_composed_config_value(&raw)?;
        contexts::apply_profile_override(&mut resolved, overrides)?;
        let invocation = invocation_selection::apply(&mut resolved, overrides)?;
        let mut config = validate_config_value(resolved, "composed config")?;
        if let Some(selection) = invocation {
            selection.validate(&config, environment)?;
        }
        // Optional domain damage does not block core startup. Onboarding inspects the typed
        // startup::load API and must obtain explicit repair before replacing invalid bytes.
        let applied = preferences::apply(&mut config, overrides, environment);
        Ok((config, applied))
    })();
    if overrides.exclusive_config_path.is_some() {
        // Parser and schema errors can contain credential values or source excerpts.
        // Exclusive configuration is commonly generated with CI credentials; never
        // carry those errors (including their Debug representation) to callers.
        result.map_err(|_| ConfigError::Composition {
            message: "invalid exclusive configuration: supply a readable regular file with valid configuration".to_owned(),
        })
    } else {
        result
    }
}

fn merged_raw_config_value_with_overrides(
    paths: &[PathBuf],
    overrides: &ConfigLoadOverrides,
) -> Result<toml::Value, ConfigError> {
    // File-relative shared pool references are product policy applied per file.
    bcode_config_layers::load_raw_layers(paths, overrides, |path, value| {
        shared_pools::expand(value, path)
    })
    .map(|raw| raw.value)
}

impl From<bcode_config_layers::LayersError> for ConfigError {
    fn from(error: bcode_config_layers::LayersError) -> Self {
        match error {
            bcode_config_layers::LayersError::Io { path, source } => Self::Io { path, source },
            bcode_config_layers::LayersError::Composition { message } => {
                Self::Composition { message }
            }
        }
    }
}

impl From<bmux_config_composition::Error> for ConfigError {
    fn from(error: bmux_config_composition::Error) -> Self {
        composition_error(error)
    }
}

fn composition_error(error: bmux_config_composition::Error) -> ConfigError {
    ConfigError::Composition {
        message: error.to_string(),
    }
}

fn parse_raw_toml_config(raw: &str, source_name: &str) -> Result<toml::Value, ConfigError> {
    use bmux_config_composition::TomlCodec;
    TomlCodec::parse(raw)
        .and_then(|value| TomlCodec::to_toml(&value))
        .map_err(|error| ConfigError::Composition {
            message: format!("invalid {source_name} TOML: {error}"),
        })
}

fn load_toml_file(path: &Path) -> Result<toml::Value, ConfigError> {
    merged_raw_config_value_with_overrides(
        &[],
        &ConfigLoadOverrides {
            exclusive_config_path: Some(path.to_owned()),
            ..ConfigLoadOverrides::default()
        },
    )
}

fn read_config(path: &Path) -> Result<BcodeConfig, ConfigError> {
    let raw = load_toml_file(path)?;
    let (resolved, _resolution) = resolve_composed_config_value(&raw)?;
    let context = format!("config {}", display_from_current_dir(path));
    validate_config_value(resolved, &context)
}

#[cfg(test)]
mod tests {
    #[test]
    fn shell_env_fallback_defaults_and_explicit_policy_round_trip() {
        use super::{ShellToolEnvAutoFallback, ShellToolEnvConfig};
        assert_eq!(
            ShellToolEnvConfig::default().auto_fallback,
            ShellToolEnvAutoFallback::Inherit
        );
        let omitted: ShellToolEnvConfig = toml::from_str("").unwrap();
        assert_eq!(omitted.auto_fallback, ShellToolEnvAutoFallback::Inherit);
        for (value, expected) in [
            ("inherit", ShellToolEnvAutoFallback::Inherit),
            ("error", ShellToolEnvAutoFallback::Error),
        ] {
            let config: ShellToolEnvConfig =
                toml::from_str(&format!("auto_fallback = {value:?}")).unwrap();
            assert_eq!(config.auto_fallback, expected);
            let decoded: ShellToolEnvConfig =
                toml::from_str(&toml::to_string(&config).unwrap()).unwrap();
            assert_eq!(decoded, config);
        }
        assert!(toml::from_str::<ShellToolEnvConfig>("auto_fallback = 'unknown'").is_err());
    }
    #[test]
    fn ordered_policy_settings_roundtrip_and_identity_preserve_order() {
        let raw = r#"
[agent.build.permission]
command_patterns = { "git ..." = "ask" }
command_policy = { version = 1, layers = [ { command = { "git *" = "deny" } }, { command_patterns = { "git status" = "allow" } } ] }
"#;
        let config: super::BcodeConfig = toml::from_str(raw).unwrap();
        let encoded = super::config_to_toml(&config);
        let decoded: super::BcodeConfig = toml::from_str(&encoded).unwrap();
        assert_eq!(decoded.agent, config.agent);
        let mut state = String::new();
        super::write_agents_toml(&mut state, &config.agent);
        let decoded: bcode_agent_policy_models::AgentPermissionConfig =
            toml::from_str(&state).unwrap();
        assert_eq!(decoded.agent, config.agent);
        let mut reversed = config.agent["build"].clone();
        reversed
            .permission
            .command_policy
            .as_mut()
            .unwrap()
            .layers
            .reverse();
        assert_ne!(
            serde_json::to_vec(&reversed).unwrap(),
            serde_json::to_vec(&config.agent["build"]).unwrap()
        );
        let legacy = bcode_agent_policy_models::PermissionConfig::default();
        let serialized = serde_json::to_value(&legacy).unwrap();
        assert!(serialized.get("command_policy").is_none());
        assert_eq!(serialized.as_object().unwrap().len(), 8);
        assert_eq!(
            serde_json::from_value::<bcode_agent_policy_models::PermissionConfig>(serialized)
                .unwrap(),
            legacy
        );
    }

    #[test]
    fn ordered_policy_composition_replaces_layer_vector_without_reordering() {
        let mut base: toml::Value = toml::from_str(
            r#"
[agent.build.permission]
command_policy = { version = 1, layers = [{ command = { base = "deny" } }] }
"#,
        )
        .unwrap();
        let overlay: toml::Value = toml::from_str(r#"
[agent.build.permission]
command_policy = { version = 1, layers = [{ command = { z = "deny" } }, { command = { a = "allow" } }] }
"#).unwrap();
        super::merge_config_values(&mut base, overlay);
        let config: super::BcodeConfig = base.try_into().unwrap();
        let policy = config.agent["build"]
            .permission
            .command_policy
            .as_ref()
            .unwrap();
        assert_eq!(policy.layers.len(), 2);
        assert!(policy.layers[0].command.contains_key("z"));
        assert!(policy.layers[1].command.contains_key("a"));
    }

    #[test]
    fn ordered_policy_rejects_unknown_version_fields_and_missing_shape() {
        for policy in [
            "{ version = 2, layers = [] }",
            "{ version = 1 }",
            "{ layers = [] }",
            "{ version = 1, layers = [], future = true }",
            "{ version = 1, layers = [{ commands = {} }] }",
            "{ version = 1, layers = [{ command = { x = 'permit' } }] }",
        ] {
            let raw = format!("[agent.build.permission]\ncommand_policy = {policy}\n");
            assert!(
                toml::from_str::<super::BcodeConfig>(&raw).is_err(),
                "{policy}"
            );
        }
    }

    #[test]
    fn config_serialization_preserves_credential_discovery_opt_out() {
        let config = super::BcodeConfig {
            onboarding: super::OnboardingConfig {
                credential_discovery: false,
                ..super::OnboardingConfig::default()
            },
            ..super::BcodeConfig::default()
        };
        let encoded = super::config_to_toml(&config);
        let decoded: super::BcodeConfig = toml::from_str(&encoded).expect("config parses");
        assert!(!decoded.onboarding.credential_discovery);
    }

    #[test]
    fn headless_sessions_are_ssh_without_display_or_displayless_desktops() {
        let mut environment = super::ConfigEnvironmentSnapshot::isolated("/tmp/headless-policy");
        assert!(!super::headless_session_for(&environment, false));
        assert!(super::headless_session_for(&environment, true));
        environment.set_var("SSH_CONNECTION", "10.0.0.2 50000 10.0.0.1 22");
        assert!(super::headless_session_for(&environment, false));
        environment.set_var("DISPLAY", "localhost:10.0");
        assert!(!super::headless_session_for(&environment, false));
        assert!(!super::headless_session_for(&environment, true));
        environment.set_var("DISPLAY", "");
        assert!(super::headless_session_for(&environment, false));
        environment.set_var("WAYLAND_DISPLAY", "wayland-0");
        assert!(!super::headless_session_for(&environment, true));
    }

    #[test]
    fn headless_sessions_skip_the_browser_unless_explicitly_forced() {
        let mut config = super::BcodeConfig::default();
        let mut environment = super::ConfigEnvironmentSnapshot::isolated("/tmp/browser-ssh");
        environment.set_var("SSH_TTY", "/dev/pts/3");
        assert!(!config.onboarding.browser_opening_enabled(&environment));
        environment.set_var("BCODE_NO_BROWSER", "0");
        assert!(config.onboarding.browser_opening_enabled(&environment));
        config.onboarding.open_browser = false;
        assert!(!config.onboarding.browser_opening_enabled(&environment));
    }

    #[test]
    fn browser_opt_out_survives_config_serialization() {
        let mut config = super::BcodeConfig::default();
        let mut environment = super::ConfigEnvironmentSnapshot::isolated("/tmp/browser-policy");
        // A local graphical session on every platform.
        environment.set_var("DISPLAY", ":0");
        assert!(config.onboarding.browser_opening_enabled(&environment));
        environment.set_var("BCODE_NO_BROWSER", "1");
        assert!(!config.onboarding.browser_opening_enabled(&environment));
        environment.set_var("BCODE_NO_BROWSER", "0");
        config.onboarding.open_browser = false;
        assert!(!config.onboarding.browser_opening_enabled(&environment));
        let decoded: super::BcodeConfig =
            toml::from_str(&super::config_to_toml(&config)).expect("config");
        assert!(!decoded.onboarding.open_browser);
    }

    #[test]
    fn credential_discovery_opt_out_is_disable_wins() {
        let mut environment =
            super::ConfigEnvironmentSnapshot::isolated("/tmp/bcode-discovery-test");
        let mut config = super::OnboardingConfig::default();
        assert!(config.credential_discovery_enabled(false, &environment));
        assert!(!config.credential_discovery_enabled(true, &environment));
        for value in ["1", "true", "", "unknown"] {
            environment.set_var("BCODE_NO_CREDENTIAL_DISCOVERY", value);
            assert!(!config.credential_discovery_enabled(false, &environment));
        }
        for value in ["0", "false"] {
            environment.set_var("BCODE_NO_CREDENTIAL_DISCOVERY", value);
            assert!(config.credential_discovery_enabled(false, &environment));
            assert!(!config.credential_discovery_enabled(true, &environment));
        }
        config.credential_discovery = false;
        assert!(!config.credential_discovery_enabled(false, &environment));
        environment.remove_var("BCODE_NO_CREDENTIAL_DISCOVERY");
        assert!(!config.credential_discovery_enabled(false, &environment));
        let parsed: super::BcodeConfig =
            toml::from_str("[onboarding]\ncredential_discovery = false\n")
                .expect("onboarding config parses");
        assert!(!parsed.onboarding.credential_discovery);
        let defaults: super::BcodeConfig = toml::from_str("").expect("empty config parses");
        assert!(defaults.onboarding.credential_discovery);
    }

    #[test]
    fn auth_registry_updates_reject_unknown_fields_without_rewriting() {
        let temp = tempfile::tempdir().expect("temporary directory");
        let path = temp.path().join("subscriptions.json");
        for bytes in [
            r#"{"version":999,"pools":{}}"#,
            r#"{"pools":{"pool":{"future_policy":true}}}"#,
        ] {
            std::fs::write(&path, bytes).expect("future fixture");
            assert!(super::read_auth_subscriptions_for_update(&path).is_err());
            assert_eq!(std::fs::read_to_string(&path).expect("preserved"), bytes);
        }
        std::fs::write(&path, "{}").expect("defaulted current registry");
        assert!(super::read_auth_subscriptions_for_update(&path).is_ok());
    }

    #[test]
    fn auth_registry_reads_are_bounded_non_mutating_and_secret_safe() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("subscriptions.json");
        assert_eq!(
            super::read_auth_subscriptions_for_update(&path).unwrap(),
            super::RuntimeAuthSubscriptions::default()
        );
        assert!(!path.exists());
        assert!(!path.with_extension("lock").exists());
        for bytes in [
            b"{secret-token-123".to_vec(),
            br#"{"future_version":42}"#.to_vec(),
            vec![b' '; 8 * 1024 * 1024 + 1],
        ] {
            std::fs::write(&path, &bytes).unwrap();
            let error = super::read_auth_subscriptions_for_update(&path).unwrap_err();
            assert!(!error.to_string().contains("secret-token-123"));
            assert_eq!(std::fs::read(&path).unwrap(), bytes);
            assert!(!path.with_extension("lock").exists());
        }
        assert!(super::read_auth_subscriptions_for_update(temp.path()).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn auth_registry_dangling_link_is_not_an_unenrolled_installation() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("subscriptions.json");
        let target = temp.path().join("missing.json");
        std::os::unix::fs::symlink(&target, &path).unwrap();
        assert!(super::read_auth_subscriptions_for_update(&path).is_err());
        assert_eq!(std::fs::read_link(path).unwrap(), target);
        assert!(!target.exists());
    }

    #[test]
    fn auth_registry_mutation_lock_and_damage_are_fail_closed() {
        let temp = tempfile::tempdir().expect("temporary directory");
        let path = temp.path().join("subscriptions.json");
        let lock = super::lock_auth_subscriptions(&path).expect("first owner");
        assert!(super::lock_auth_subscriptions(&path).is_err());
        std::fs::write(&path, b"invalid registry").expect("damage fixture");
        assert!(super::read_auth_subscriptions_for_update(&path).is_err());
        assert_eq!(
            std::fs::read(&path).expect("preserved bytes"),
            b"invalid registry"
        );
        drop(lock);
        let next = super::lock_auth_subscriptions(&path).expect("released owner");
        drop(next);
    }

    #[test]
    fn model_ignore_parse_errors_do_not_echo_file_contents() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("ignores.toml");
        for contents in [
            "secret-token-123 = [",
            "[providers.first]\nmodels = [\"secret-token-123\", 42]",
        ] {
            std::fs::write(&path, contents).unwrap();
            let error = super::load_model_ignores_state_from(&path).unwrap_err();
            assert!(!error.to_string().contains("secret-token-123"));
            assert!(!format!("{error:?}").contains("secret-token-123"));
            assert!(
                error
                    .to_string()
                    .contains("invalid TOML or ignore-rule schema")
            );
            assert_eq!(std::fs::read_to_string(&path).unwrap(), contents);
        }
    }

    #[test]
    fn model_ignore_state_only_defaults_when_missing() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("ignores.toml");
        assert!(
            super::load_model_ignores_state_from(&path)
                .unwrap()
                .is_empty()
        );
        std::fs::write(&path, "invalid [toml").unwrap();
        assert!(super::load_model_ignores_state_from(&path).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "invalid [toml");
        assert!(super::load_model_ignores_state_from(root.path()).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn model_ignore_state_rejects_dangling_symlinks() {
        let root = tempfile::tempdir().unwrap();
        let target = root.path().join("missing.toml");
        let link = root.path().join("ignores.toml");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(super::load_model_ignores_state_from(&link).is_err());
        assert!(!target.exists());
        assert_eq!(std::fs::read_link(link).unwrap(), target);
    }

    #[test]
    fn model_ignore_state_round_trips_toml_special_characters() {
        for value in [
            "plain",
            "back\\slash",
            "quoted\"name",
            "new\nline",
            "tab\tname",
            "unicode-λ",
            "control\u{0001}",
        ] {
            let providers = std::collections::BTreeMap::from([(
                value.to_owned(),
                super::ModelIgnoreConfig {
                    models: std::collections::BTreeSet::from([value.to_owned()]),
                    patterns: vec![format!("{value}*")],
                },
            )]);
            let encoded = super::model_ignores_state_to_toml(&providers);
            let decoded: super::ModelIgnoresState = toml::from_str(&encoded).expect("valid TOML");
            assert_eq!(decoded.providers, providers);
        }
    }

    use super::{
        AuthConfig, AuthPoolConfig, BCODE_CONFIG_ENV, BcodeConfig, CompactionBackend,
        CompactionMode, ConfigDocSchema, ConfigEnvironmentSnapshot, ConfigError,
        ConfigLoadOverrides, ContextStrategyMode, FieldDoc, InvariantGuidanceMode,
        InvariantSelectorTimeoutPolicy, InvariantsConfig, NestedFieldDoc,
        PresentationStreamingConfig, ProactiveCompactionThreshold, PromptProfileLayerConfig,
        PromptProfileTextMode, RuntimeAuthSubscriptionPool, RuntimeAuthSubscriptions,
        StreamingInterpolationCurveConfig, StreamingKindLiveConfig, StreamingKindOverride,
        StreamingKindSmoothConfig, StreamingLiveModeConfig, StreamingPresentationOverride,
        ToolDescriptionOverrideConfig, TuiAccentTransitionCurve, TuiAgentAccentPolicy,
        TuiInteractionOffscreenFocus, TuiInteractionPlacement, TuiMarkdownHtmlMode, TuiMouseConfig,
        TuiRenderConfig, TuiThemeVariant, TuiVisualAdapterConfig,
        clear_tui_streaming_presentation_override, clear_tui_theme_selection,
        default_config_paths_from, default_permissions_state_path,
        effective_streaming_presentation, load_config_from_paths,
        load_config_from_paths_with_overrides, load_permissions_state_from,
        load_runtime_auth_subscriptions, load_tui_streaming_presentation_override_from,
        load_tui_theme_selection_from, merge_config_values,
        plugin_selection_with_default_plugin_ids, push_process_config_overrides, recovery,
        register_runtime_auth_profile, register_runtime_auth_subscription,
        set_openai_compatible_sshenv_auth_method, set_tui_streaming_presentation_override,
        set_tui_streaming_presentation_override_at, set_tui_theme_selection,
        upsert_agent_permission_rule, validate_config,
    };
    use bcode_agent_policy_models::Action;
    use bcode_plugin_models::{PluginSelection, PluginSelectionMode};
    use std::collections::{BTreeMap, BTreeSet};
    use std::path::PathBuf;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn contributor_keymap_scopes_round_trip() {
        let config: BcodeConfig = toml::from_str(
            r#"
[tui.keybindings.skill_picker]
"ctrl+i" = "tui.skill.invoke"
[tui.keybindings.scopes."metrics-dashboard"]
"ctrl+x" = "bcode.metrics.close"
"q" = ""
"f10" = "external.plugin.action"
"#,
        )
        .expect("contributor keybindings parse");
        let serialized = toml::to_string(&config).expect("serialize config");
        let restored: BcodeConfig = toml::from_str(&serialized).expect("parse serialized config");
        assert_eq!(restored.tui.keybindings, config.tui.keybindings);
        let mut rendered = String::new();
        super::write_tui_toml(&mut rendered, &config.tui);
        let restored: BcodeConfig = toml::from_str(&rendered).expect("parse rendered config");
        assert_eq!(restored.tui.keybindings, config.tui.keybindings);
    }

    #[test]
    fn interaction_presentation_defaults_parse_and_serialize() {
        let default = BcodeConfig::default().tui.interactions;
        assert_eq!(default.placement, TuiInteractionPlacement::Transcript);
        assert_eq!(
            default.offscreen_focus,
            TuiInteractionOffscreenFocus::Retain
        );

        let configured: BcodeConfig = toml::from_str(
            "[tui.interactions]\nplacement = \"pinned\"\noffscreen_focus = \"suspend\"\n",
        )
        .expect("interaction presentation config parses");
        assert_eq!(
            configured.tui.interactions.placement,
            TuiInteractionPlacement::Pinned
        );
        assert_eq!(
            configured.tui.interactions.offscreen_focus,
            TuiInteractionOffscreenFocus::Suspend
        );

        let rendered = super::config_to_toml(&configured);
        assert!(rendered.contains("[tui.interactions]"), "{rendered}");
        assert!(rendered.contains("placement = \"pinned\""), "{rendered}");
        assert!(
            rendered.contains("offscreen_focus = \"suspend\""),
            "{rendered}"
        );
        let round_trip: BcodeConfig = toml::from_str(&rendered).expect("rendered config parses");
        assert_eq!(round_trip.tui.interactions, configured.tui.interactions);

        assert!(
            toml::from_str::<BcodeConfig>("[tui.interactions]\nplacement = \"floating\"\n")
                .is_err()
        );
        assert!(
            toml::from_str::<BcodeConfig>("[tui.interactions]\noffscreen_focus = \"guess\"\n")
                .is_err()
        );
    }

    #[test]
    fn compatible_provider_configuration_matrix_preserves_provider_settings() {
        let _guard = ENV_LOCK.lock().expect("environment lock");
        let temp = tempfile::tempdir().expect("tempdir");
        let config_path = temp.path().join("bcode.toml");
        let previous = std::env::var_os("BCODE_CONFIG");
        unsafe {
            std::env::set_var("BCODE_CONFIG", &config_path);
        }

        set_openai_compatible_sshenv_auth_method(super::OpenAiCompatibleAuthConfigUpdate {
            provider: "openai",
            profile: "openai".to_owned(),
            vault: temp.path().join("vault"),
            model_id: Some("gpt-5".to_owned()),
            mode: super::AuthMode::ApiKey,
            method: "api_key",
            base_url: Some("https://openai.example/v1"),
        })
        .expect("write OpenAI compatibility configuration");
        let openai = super::read_config(&config_path).expect("read OpenAI configuration");
        let profile = &openai.auth.profiles["openai"];
        assert_eq!(profile.provider_id.as_deref(), Some("openai"));
        assert_eq!(
            profile.owner_plugin_id.as_deref(),
            Some("bcode.openai-compatible")
        );
        assert_eq!(profile.scheme.as_deref(), Some("api_key"));
        assert_eq!(
            profile.settings.get("base_url").map(String::as_str),
            Some("https://openai.example/v1")
        );
        assert_eq!(openai.model.model_id.as_deref(), Some("gpt-5"));
        assert_eq!(
            openai
                .auth
                .openai
                .as_ref()
                .map(|auth| auth.profile.as_str()),
            Some("openai")
        );

        set_openai_compatible_sshenv_auth_method(super::OpenAiCompatibleAuthConfigUpdate {
            provider: "xai",
            profile: "xai-work".to_owned(),
            vault: temp.path().join("vault"),
            model_id: Some("grok-4".to_owned()),
            mode: super::AuthMode::ApiKey,
            method: "api_key",
            base_url: Some("https://api.x.ai/v1"),
        })
        .expect("write xAI compatibility configuration");
        let xai = super::read_config(&config_path).expect("read xAI configuration");
        let profile = &xai.auth.profiles["xai-work"];
        assert_eq!(profile.provider_id.as_deref(), Some("xai"));
        assert_eq!(
            profile.owner_plugin_id.as_deref(),
            Some("bcode.openai-compatible")
        );
        assert_eq!(profile.scheme.as_deref(), Some("api_key"));
        assert_eq!(
            profile.settings.get("base_url").map(String::as_str),
            Some("https://api.x.ai/v1")
        );
        assert_eq!(xai.model.model_id.as_deref(), Some("grok-4"));
        assert_eq!(
            xai.auth.openai.as_ref().map(|auth| auth.profile.as_str()),
            Some("openai")
        );

        restore_env("BCODE_CONFIG", previous);
    }

    #[test]
    fn compatible_device_login_persists_registered_method_scheme() {
        let _guard = ENV_LOCK.lock().expect("environment lock");
        let temp = tempfile::tempdir().expect("tempdir");
        let config_path = temp.path().join("bcode.toml");
        let previous = std::env::var_os("BCODE_CONFIG");
        unsafe {
            std::env::set_var("BCODE_CONFIG", &config_path);
        }
        set_openai_compatible_sshenv_auth_method(super::OpenAiCompatibleAuthConfigUpdate {
            provider: "openai",
            profile: "openai".to_owned(),
            vault: temp.path().join("vault"),
            model_id: Some("gpt-5".to_owned()),
            mode: super::AuthMode::ChatGpt,
            method: "device",
            base_url: None,
        })
        .expect("write compatibility configuration");
        let config = super::read_config(&config_path).expect("read compatibility configuration");
        let profile = &config.auth.profiles["openai"];
        assert_eq!(profile.scheme.as_deref(), Some("device"));
        assert_eq!(
            profile.settings.get("mode").map(String::as_str),
            Some("chatgpt")
        );
        assert_eq!(config.model.model_id.as_deref(), Some("gpt-5"));
        restore_env("BCODE_CONFIG", previous);
    }

    #[test]
    fn interactive_auth_pool_preference_wins_and_preserves_remaining_order() {
        let config = BcodeConfig {
            auth: AuthConfig {
                pools: BTreeMap::from([(
                    "provider".to_owned(),
                    AuthPoolConfig {
                        profiles: vec!["one".to_owned(), "two".to_owned(), "three".to_owned()],
                        preferred_profile: Some("two".to_owned()),
                        ..AuthPoolConfig::default()
                    },
                )]),
                ..AuthConfig::default()
            },
            ..BcodeConfig::default()
        };
        let runtime = RuntimeAuthSubscriptions {
            pools: BTreeMap::from([(
                "provider".to_owned(),
                RuntimeAuthSubscriptionPool {
                    preferred_profile: Some("three".to_owned()),
                    ..RuntimeAuthSubscriptionPool::default()
                },
            )]),
            ..RuntimeAuthSubscriptions::default()
        };

        let order = super::effective_auth_pool_order(&config, &runtime, "provider", Some("one"));

        assert_eq!(order.profiles, vec!["three", "one", "two"]);
        assert_eq!(order.preferred_profile.as_deref(), Some("three"));
        assert_eq!(
            order.preference_source.as_deref(),
            Some("interactive_state")
        );
    }

    #[test]
    fn stale_interactive_auth_pool_preference_falls_back_and_is_reported() {
        let config: BcodeConfig = toml::from_str(
            r#"
[auth.pools.provider]
profiles = ["one", "two"]
preferred_profile = "two"
"#,
        )
        .expect("config should parse");
        let runtime = RuntimeAuthSubscriptions {
            pools: BTreeMap::from([(
                "provider".to_owned(),
                RuntimeAuthSubscriptionPool {
                    preferred_profile: Some("removed".to_owned()),
                    ..RuntimeAuthSubscriptionPool::default()
                },
            )]),
            ..RuntimeAuthSubscriptions::default()
        };

        let order = super::effective_auth_pool_order(&config, &runtime, "provider", None);

        assert_eq!(order.profiles, vec!["two", "one"]);
        assert_eq!(order.preferred_profile.as_deref(), Some("two"));
        assert_eq!(order.preference_source.as_deref(), Some("declarative"));
        assert!(
            order
                .degraded_reason
                .is_some_and(|reason| reason.contains("removed"))
        );
    }

    #[test]
    fn model_ignore_rules_match_exact_ids_and_substring_patterns() {
        let rules = super::EffectiveModelIgnoreRules {
            config: super::ModelIgnoreConfig {
                patterns: vec!["preview".to_owned()],
                ..super::ModelIgnoreConfig::default()
            },
            state: super::ModelIgnoreConfig {
                models: BTreeSet::from(["base".to_owned(), "base-preview".to_owned()]),
                ..super::ModelIgnoreConfig::default()
            },
        };
        for (model_id, expected) in [
            ("base", Some(super::ModelIgnoreSource::State)),
            ("other-preview-2", Some(super::ModelIgnoreSource::Config)),
            ("base-preview", Some(super::ModelIgnoreSource::Both)),
            ("base-2", None),
        ] {
            assert_eq!(
                rules.is_ignored(model_id).map(|matched| matched.source),
                expected,
                "{model_id}"
            );
        }
    }

    #[test]
    fn remove_runtime_auth_profile_forgets_owned_metadata_only() {
        let member = |name: &str, owner: Option<&str>| super::RuntimeAuthSubscriptionProfile {
            auth_profile: name.to_owned(),
            storage_profile: name.to_owned(),
            vault: PathBuf::from("/tmp/vault"),
            provider: "openai".to_owned(),
            scheme: "chatgpt".to_owned(),
            owner_plugin_id: owner.map(str::to_owned),
            map: BTreeMap::new(),
            device_seal: None,
        };
        let mut registry = RuntimeAuthSubscriptions {
            pools: BTreeMap::from([
                (
                    "openai".to_owned(),
                    RuntimeAuthSubscriptionPool {
                        provider_plugin_id: Some("bcode.openai-compatible".to_owned()),
                        preferred_profile: Some("openai-2".to_owned()),
                        profiles: vec![member("openai-2", None), member("openai-3", None)],
                        ..RuntimeAuthSubscriptionPool::default()
                    },
                ),
                (
                    "foreign".to_owned(),
                    RuntimeAuthSubscriptionPool {
                        provider_plugin_id: Some("bcode.other".to_owned()),
                        profiles: vec![member("openai-2", None)],
                        ..RuntimeAuthSubscriptionPool::default()
                    },
                ),
            ]),
            bindings: BTreeMap::from([(
                "openai".to_owned(),
                super::RuntimeAuthBinding {
                    profile: "openai-2".to_owned(),
                    owner_plugin_id: "bcode.openai-compatible".to_owned(),
                },
            )]),
            profiles: BTreeMap::from([(
                "openai-2".to_owned(),
                super::RuntimeAuthProfile {
                    provider_id: "openai".to_owned(),
                    owner_plugin_id: "bcode.openai-compatible".to_owned(),
                    backend: "sshenv".to_owned(),
                    scheme: "chatgpt".to_owned(),
                    storage_profile: "openai-2".to_owned(),
                    vault: PathBuf::from("/tmp/vault"),
                    map: BTreeMap::new(),
                    device_seal: None,
                },
            )]),
        };

        let removal = super::remove_runtime_auth_profile_from(
            &mut registry,
            "openai-2",
            "bcode.openai-compatible",
        );

        assert!(removal.removed_profile);
        assert_eq!(removal.removed_bindings, vec!["openai"]);
        assert_eq!(removal.removed_from_pools, vec!["openai"]);
        assert!(!registry.profiles.contains_key("openai-2"));
        assert!(!registry.bindings.contains_key("openai"));
        let pool = &registry.pools["openai"];
        assert_eq!(pool.preferred_profile, None);
        assert_eq!(pool.profiles.len(), 1);
        assert_eq!(pool.profiles[0].auth_profile, "openai-3");
        // Another plugin's pool membership under the same name is left alone.
        assert_eq!(registry.pools["foreign"].profiles.len(), 1);

        // Removing the last member drops the pool entirely.
        let removal = super::remove_runtime_auth_profile_from(
            &mut registry,
            "openai-3",
            "bcode.openai-compatible",
        );
        assert_eq!(removal.removed_from_pools, vec!["openai"]);
        assert!(!registry.pools.contains_key("openai"));

        // Nothing owned: reports unchanged.
        let removal =
            super::remove_runtime_auth_profile_from(&mut registry, "openai-2", "bcode.nobody");
        assert!(!removal.changed());
    }

    #[test]
    fn runtime_subscription_persists_owned_profile_without_rebinding_primary() {
        let _guard = ENV_LOCK.lock().expect("environment lock");
        let temp = tempfile::tempdir().expect("tempdir");
        let runtime_path = temp.path().join("auth-runtime.json");
        let previous = std::env::var_os("BCODE_AUTH_SUBSCRIPTIONS");
        unsafe {
            std::env::set_var("BCODE_AUTH_SUBSCRIPTIONS", &runtime_path);
        }
        register_runtime_auth_profile(
            "openai",
            super::RuntimeAuthProfile {
                provider_id: "openai".to_owned(),
                owner_plugin_id: "bcode.openai-compatible".to_owned(),
                backend: "sshenv".to_owned(),
                scheme: "chatgpt".to_owned(),
                storage_profile: "openai".to_owned(),
                vault: temp.path().join("vault"),
                map: BTreeMap::new(),
                device_seal: None,
            },
        )
        .expect("primary profile");
        let map = BTreeMap::from([(
            "access_token".to_owned(),
            super::AuthCredentialMapping {
                env: None,
                key: Some("BCODE_OPENAI_CODEX_ACCESS_TOKEN".to_owned()),
            },
        )]);
        register_runtime_auth_subscription(
            "openai",
            super::RuntimeAuthSubscriptionProfile {
                auth_profile: "openai-2".to_owned(),
                storage_profile: "openai-2".to_owned(),
                vault: temp.path().join("vault"),
                provider: "openai".to_owned(),
                scheme: "chatgpt".to_owned(),
                owner_plugin_id: Some("bcode.openai-compatible".to_owned()),
                map: map.clone(),
                device_seal: Some("off".to_owned()),
            },
        )
        .expect("secondary subscription");
        let registry = load_runtime_auth_subscriptions();
        assert_eq!(registry.bindings["openai"].profile, "openai");
        assert_eq!(registry.profiles["openai-2"].map, map);
        assert_eq!(
            registry.profiles["openai-2"].device_seal.as_deref(),
            Some("off")
        );
        assert_eq!(registry.pools["openai"].profiles.len(), 1);
        restore_env("BCODE_AUTH_SUBSCRIPTIONS", previous);
    }

    #[test]
    fn runtime_auth_profile_persistence_is_non_secret_and_does_not_mutate_declarative_config() {
        let _guard = ENV_LOCK.lock().expect("environment lock");
        let temp = tempfile::tempdir().expect("tempdir");
        let runtime_path = temp.path().join("auth-runtime.json");
        let declarative_path = temp.path().join("bcode.toml");
        let declarative = r#"
[auth.profiles.exa]
backend = "sshenv"
provider_id = "exa"
owner_plugin_id = "bcode.web-search"
scheme = "api_key"
"#;
        std::fs::write(&declarative_path, declarative).expect("write declarative config");
        unsafe {
            std::env::set_var("BCODE_AUTH_SUBSCRIPTIONS", &runtime_path);
        }
        let profile = super::RuntimeAuthProfile {
            provider_id: "exa".to_owned(),
            owner_plugin_id: "bcode.web-search".to_owned(),
            backend: "sshenv".to_owned(),
            scheme: "api_key".to_owned(),
            storage_profile: "exa".to_owned(),
            vault: temp.path().join("vault"),
            map: BTreeMap::from([(
                "api_key".to_owned(),
                super::AuthCredentialMapping {
                    env: None,
                    key: Some("TEST_PROVIDER_API_KEY".to_owned()),
                },
            )]),
            device_seal: None,
        };
        register_runtime_auth_profile("exa", profile).expect("persist runtime profile");
        let loaded = load_runtime_auth_subscriptions();
        unsafe {
            std::env::remove_var("BCODE_AUTH_SUBSCRIPTIONS");
        }

        assert_eq!(loaded.bindings["exa"].profile, "exa");
        assert_eq!(loaded.profiles["exa"].owner_plugin_id, "bcode.web-search");
        let runtime_json = std::fs::read_to_string(&runtime_path).expect("runtime JSON");
        assert!(!runtime_json.contains("secret-value"));
        assert_eq!(
            std::fs::read_to_string(&declarative_path).expect("declarative config"),
            declarative
        );
    }

    #[test]
    fn additional_runtime_account_preserves_primary_binding_and_other_credentials() {
        let _guard = ENV_LOCK.lock().expect("environment lock");
        let temp = tempfile::tempdir().expect("tempdir");
        let runtime_path = temp.path().join("auth-runtime.json");
        unsafe {
            std::env::set_var("BCODE_AUTH_SUBSCRIPTIONS", &runtime_path);
        }
        let first = super::RuntimeAuthProfile {
            provider_id: "example".to_owned(),
            owner_plugin_id: "bcode.example".to_owned(),
            backend: "sshenv".to_owned(),
            scheme: "oauth".to_owned(),
            storage_profile: "first-account".to_owned(),
            vault: temp.path().join("vault"),
            map: BTreeMap::new(),
            device_seal: None,
        };
        register_runtime_auth_profile("example", first.clone()).expect("first account");
        let mut second = first.clone();
        second.storage_profile = "second-account".to_owned();
        register_runtime_auth_profile("example-2", second.clone()).expect("additional account");
        register_runtime_auth_profile("example-2", second.clone()).expect("idempotent publication");
        let loaded = load_runtime_auth_subscriptions();
        let before_conflict = std::fs::read(&runtime_path).expect("registered metadata");
        let mut redirected = second.clone();
        redirected.storage_profile = "redirected-account".to_owned();
        assert!(register_runtime_auth_profile("example-2", redirected).is_err());
        assert_eq!(std::fs::read(&runtime_path).unwrap(), before_conflict);
        let mut foreign = second.clone();
        foreign.owner_plugin_id = "bcode.foreign".to_owned();
        let conflict = register_runtime_auth_profile("example-3", foreign);
        unsafe {
            std::env::remove_var("BCODE_AUTH_SUBSCRIPTIONS");
        }
        assert_eq!(loaded.bindings["example"].profile, "example");
        assert_eq!(loaded.profiles["example"], first);
        assert_eq!(loaded.profiles["example-2"], second);
        assert!(conflict.is_err());
        assert_eq!(std::fs::read(&runtime_path).unwrap(), before_conflict);
    }

    #[test]
    fn runtime_auth_profile_persistence_rejects_owner_conflicts_without_mutation() {
        let _guard = ENV_LOCK.lock().expect("environment lock");
        let temp = tempfile::tempdir().expect("tempdir");
        let runtime_path = temp.path().join("auth-runtime.json");
        unsafe {
            std::env::set_var("BCODE_AUTH_SUBSCRIPTIONS", &runtime_path);
        }
        let profile = super::RuntimeAuthProfile {
            provider_id: "exa".to_owned(),
            owner_plugin_id: "bcode.web-search".to_owned(),
            backend: "sshenv".to_owned(),
            scheme: "api_key".to_owned(),
            storage_profile: "exa".to_owned(),
            vault: temp.path().join("vault"),
            map: BTreeMap::new(),
            device_seal: None,
        };
        register_runtime_auth_profile("exa", profile.clone()).expect("initial persistence");
        let before = std::fs::read(&runtime_path).expect("runtime before");
        let mut conflicting = profile;
        conflicting.owner_plugin_id = "bcode.other".to_owned();
        assert!(register_runtime_auth_profile("exa", conflicting).is_err());
        unsafe {
            std::env::remove_var("BCODE_AUTH_SUBSCRIPTIONS");
        }
        assert_eq!(std::fs::read(&runtime_path).expect("runtime after"), before);
    }

    #[test]
    fn thinking_defaults_to_all_and_preserves_explicit_legacy_modes() {
        let default = BcodeConfig::default();
        assert_eq!(default.tui.thinking.mode, super::TuiThinkingMode::All);
        let rendered = super::config_to_toml(&default);
        assert!(rendered.contains("[tui.thinking]\nshow = true\nmode = \"all\""));

        for (name, expected) in [
            ("summary", super::TuiThinkingMode::Summary),
            ("raw", super::TuiThinkingMode::Raw),
        ] {
            let value: toml::Value =
                toml::from_str(&format!("[tui.thinking]\nshow = true\nmode = \"{name}\"\n"))
                    .expect("thinking config should parse");
            let config = super::validate_config_value(value, "thinking config")
                .expect("thinking config should validate");
            assert_eq!(config.tui.thinking.mode, expected);
        }
    }

    #[test]
    fn tool_execution_concurrency_is_unlimited_by_default_and_optionally_bounded() {
        let default = super::ToolExecutionConfig::default();
        assert_eq!(default.max_concurrency, None);
        assert_eq!(default.runtime_options().max_concurrency, None);
        let omitted: super::ToolExecutionConfig =
            toml::from_str("parallel = true\npreparation_timeout_ms = 30000\n")
                .expect("omitted concurrency should parse as unlimited");
        assert_eq!(omitted.max_concurrency, None);
        let encoded = toml::to_string(&omitted).expect("unlimited config should encode");
        assert!(!encoded.contains("max_concurrency"));

        let configured: super::ToolExecutionConfig = toml::from_str(
            "parallel = true\nmax_concurrency = 8\npreparation_timeout_ms = 30000\n",
        )
        .expect("positive concurrency limit should parse");
        assert_eq!(configured.max_concurrency, std::num::NonZeroUsize::new(8));
        assert_eq!(
            configured.runtime_options().max_concurrency,
            std::num::NonZeroUsize::new(8)
        );

        assert!(
            toml::from_str::<super::ToolExecutionConfig>(
                "parallel = true\nmax_concurrency = 0\npreparation_timeout_ms = 30000\n"
            )
            .is_err()
        );
    }

    #[test]
    fn every_configured_stream_curve_maps_through_normal_config() {
        for (name, expected) in [
            (
                "linear",
                bcode_session_view_models::StreamingInterpolationCurve::Linear,
            ),
            (
                "ease_in",
                bcode_session_view_models::StreamingInterpolationCurve::EaseIn,
            ),
            (
                "ease_out",
                bcode_session_view_models::StreamingInterpolationCurve::EaseOut,
            ),
            (
                "ease_in_out",
                bcode_session_view_models::StreamingInterpolationCurve::EaseInOut,
            ),
        ] {
            let config: BcodeConfig =
                toml::from_str(&format!("[presentation.streaming]\ncurve = \"{name}\"\n"))
                    .expect("configured stream curve parses");
            assert_eq!(config.presentation.streaming.policy().curve, expected);
        }

        let zero: BcodeConfig =
            toml::from_str("[presentation.streaming]\nenabled = true\nmax_lag_ms = 0\n")
                .expect("zero lag parses");
        assert!(zero.presentation.streaming.policy().is_immediate());
    }

    #[test]
    fn streaming_presentation_defaults_and_configuration_round_trip() {
        let default = BcodeConfig::default().presentation.streaming;
        assert!(default.smooth);
        assert_eq!(
            default.curve,
            super::StreamingInterpolationCurveConfig::Linear
        );
        assert_eq!(default.graphemes_per_second, 300);
        assert_eq!(default.max_lag_ms, 40);
        assert_eq!(
            default.policy(),
            bcode_session_view_models::StreamingPresentationPolicy::default()
        );

        let config: BcodeConfig = toml::from_str(
            r#"
[presentation.streaming]
enabled = false
curve = "ease_in_out"
graphemes_per_second = 50000
max_lag_ms = 5000
"#,
        )
        .expect("stream presentation config parses");
        let policy = config.presentation.streaming.policy();
        assert!(!policy.enabled);
        assert_eq!(
            policy.curve,
            bcode_session_view_models::StreamingInterpolationCurve::EaseInOut
        );
        assert_eq!(
            policy.graphemes_per_second,
            bcode_session_view_models::StreamingPresentationPolicy::MAX_GRAPHEMES_PER_SECOND
        );
        assert_eq!(
            policy.max_lag_ms,
            bcode_session_view_models::StreamingPresentationPolicy::MAX_LAG_MS
        );

        let rendered = super::config_to_toml(&config);
        assert!(rendered.contains("[presentation.streaming]"), "{rendered}");
        assert!(rendered.contains("smooth = false"), "{rendered}");
        assert!(rendered.contains("curve = \"ease_in_out\""), "{rendered}");
        assert!(
            rendered.contains("graphemes_per_second = 50000"),
            "{rendered}"
        );
        assert!(rendered.contains("max_lag_ms = 5000"), "{rendered}");
        let reparsed: BcodeConfig = toml::from_str(&rendered).expect("rendered config parses");
        assert_eq!(reparsed.presentation, config.presentation);
    }

    #[test]
    fn completion_configuration_defaults_and_round_trips() {
        assert_eq!(
            BcodeConfig::default().presentation.completion,
            super::CompletionConfig::default()
        );
        for mode in ["fuzzy", "prefix", "substring"] {
            for order in ["relevance", "alphabetical", "inherit"] {
                let input = format!(
                    "[presentation.completion]\nmatch_mode = {mode:?}\nsort_order = \"alphabetical\"\nfiltered_sort_order = {order:?}\n"
                );
                let config: BcodeConfig = toml::from_str(&input).expect("completion config parses");
                let rendered = super::config_to_toml(&config);
                let reparsed: BcodeConfig = toml::from_str(&rendered).expect("config round trips");
                assert_eq!(reparsed.presentation, config.presentation);
            }
        }
        for input in [
            "[presentation.completion]\nmatch_mode = 'unknown'",
            "[presentation.completion]\nsort_order = 'unknown'",
            "[presentation.completion]\nfiltered_sort_order = 'unknown'",
        ] {
            assert!(toml::from_str::<BcodeConfig>(input).is_err());
        }
    }

    #[test]
    fn composed_configuration_accepts_the_streaming_enabled_alias() {
        let directory = tempfile::tempdir().expect("temporary configuration directory");
        let path = directory.path().join("bcode.toml");
        std::fs::write(&path, "[presentation.streaming]\nenabled = false\n").expect("config");
        let config = super::read_config(&path).expect("alias composes over typed defaults");
        assert!(!config.presentation.streaming.smooth);
        std::fs::write(
            &path,
            "[presentation.streaming]\nenabled = false\nsmooth = true\n",
        )
        .expect("config");
        assert!(super::read_config(&path).is_err());
    }

    #[test]
    fn streaming_presentation_rejects_unknown_curve() {
        assert!(
            toml::from_str::<BcodeConfig>(
                r#"
[presentation.streaming]
curve = "bounce"
"#
            )
            .is_err()
        );
    }

    #[test]
    fn session_storage_resource_limits_load_and_reject_zero_timers() {
        let value = toml::from_str("[session_storage]\nmaintenance_interval_secs = 120\nartifact_timeout_secs = 7\nminimum_saved_bytes = 8192").expect("toml");
        let config = super::validate_config_value(value, "test").expect("validated");
        assert_eq!(config.session_storage.maintenance_interval_secs, 120);
        assert_eq!(config.session_storage.artifact_timeout_secs, 7);
        assert_eq!(config.session_storage.minimum_saved_bytes, 8192);
        for field in ["maintenance_interval_secs", "artifact_timeout_secs"] {
            let value = toml::from_str(&format!("[session_storage]\n{field} = 0")).expect("toml");
            assert!(super::validate_config_value(value, "test").is_err());
        }
    }

    #[test]
    fn session_storage_defaults_and_overrides_are_validated() {
        let defaults = BcodeConfig::default().session_storage;
        assert!(defaults.enabled);
        assert_eq!(
            (defaults.light_after_days, defaults.deep_after_days),
            (5, 30)
        );
        let value = toml::from_str(
            "[session_storage]\nenabled = false\nlight_after_days = 2\ndeep_after_days = 60",
        )
        .expect("toml");
        let config = super::validate_config_value(value, "test").expect("valid");
        assert!(!config.session_storage.enabled);
        assert_eq!(
            (
                config.session_storage.light_after_days,
                config.session_storage.deep_after_days
            ),
            (2, 60)
        );
        for fields in [
            "light_after_days = 0",
            "deep_after_days = 5",
            "deep_after_days = 2",
            "light_after_days = -1",
            "deep_after_days = 4294967296",
            "deep_after_day = 30",
        ] {
            let value = toml::from_str(&format!("[session_storage]\n{fields}")).expect("toml");
            assert!(
                super::validate_config_value(value, "test").is_err(),
                "{fields}"
            );
        }
    }

    #[test]
    fn session_search_global_enablement_defaults_on_and_loads_from_toml() {
        assert!(BcodeConfig::default().session_search.enabled);
        let config: BcodeConfig = toml::from_str(
            r"
[session_search]
enabled = false
",
        )
        .expect("session search config should parse");
        assert!(!config.session_search.enabled);
    }

    #[test]
    fn client_request_timeout_defaults_to_fifteen_seconds() {
        assert_eq!(BcodeConfig::default().client.request_timeout_secs, 15);
    }

    #[test]
    fn client_request_timeout_can_be_configured() {
        let value: toml::Value =
            toml::from_str("[client]\nrequest_timeout_secs = 60\n").expect("config should parse");
        let config =
            super::validate_config_value(value, "test config").expect("config should validate");
        assert_eq!(config.client.request_timeout_secs, 60);
    }

    #[test]
    fn cli_overlay_overrides_client_request_timeout() {
        let root = unique_temp_dir();
        std::fs::create_dir_all(&root).expect("temp root should be created");
        let config_path = root.join("bcode.toml");
        std::fs::write(&config_path, "[client]\nrequest_timeout_secs = 30\n")
            .expect("config should be written");
        let overrides = ConfigLoadOverrides::default()
            .with_cli_config_toml(Some("[client]\nrequest_timeout_secs = 60\n".to_owned()));

        let config = load_config_from_paths_with_overrides(&[config_path], &overrides)
            .expect("overridden config should load");

        assert_eq!(config.client.request_timeout_secs, 60);
    }

    #[test]
    fn tui_theme_selection_uses_state_without_mutating_config() {
        let _guard = ENV_LOCK.lock().expect("environment lock");
        let temp = tempfile::tempdir().expect("temp dir");
        let config_path = temp.path().join("bcode.toml");
        let state_path = temp.path().join("tui.toml");
        std::fs::write(&config_path, "[tui.theme]\nname = \"bcode-dark\"\n")
            .expect("config should be written");
        let original_config = std::fs::read_to_string(&config_path).expect("config should read");
        let previous_config = std::env::var_os(BCODE_CONFIG_ENV);
        let previous_state = std::env::var_os("BCODE_TUI_STATE");
        // SAFETY: tests that mutate process configuration are serialized by ENV_LOCK.
        unsafe {
            std::env::set_var(BCODE_CONFIG_ENV, &config_path);
            std::env::set_var("BCODE_TUI_STATE", &state_path);
        }

        let written = set_tui_theme_selection("bcode-light").expect("theme state should write");

        assert_eq!(written, state_path);
        assert_eq!(
            load_tui_theme_selection_from(&written).expect("theme state should load"),
            Some("bcode-light".to_owned())
        );
        assert_eq!(
            std::fs::read_to_string(&config_path).expect("config should remain readable"),
            original_config
        );
        clear_tui_theme_selection().expect("theme state should clear");
        assert_eq!(
            load_tui_theme_selection_from(&written).expect("cleared state should load"),
            None
        );
        restore_env(BCODE_CONFIG_ENV, previous_config);
        restore_env("BCODE_TUI_STATE", previous_state);
    }

    #[test]
    fn sidebar_state_is_optional_and_preserves_siblings() {
        use super::{
            SavedTuiSidebar, load_tui_sidebar_from, load_tui_state_from, set_tui_sidebar_at,
        };
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("tui.toml");
        assert_eq!(load_tui_sidebar_from(&path).unwrap(), None);
        assert!(!path.exists());
        for width in ["-1", "65536", "'wide'"] {
            std::fs::write(
                &path,
                format!(
                    "[theme]\nname='nord'\n[sidebar]\nfuture=42\nvisible='yes'\nwidth={width}\n"
                ),
            )
            .unwrap();
            assert_eq!(
                load_tui_sidebar_from(&path).unwrap(),
                Some(SavedTuiSidebar::default())
            );
        }
        for sidebar in [
            SavedTuiSidebar {
                visible: true,
                width: 42,
                layout: None,
            },
            SavedTuiSidebar {
                visible: true,
                width: 30,
                layout: Some("{\"root\":{\"Panel\":\"Chat\"}}".to_owned()),
            },
            SavedTuiSidebar::default(),
        ] {
            set_tui_sidebar_at(&path, &sidebar).unwrap();
            assert_eq!(load_tui_sidebar_from(&path).unwrap(), Some(sidebar));
            let state = load_tui_state_from(&path).unwrap();
            assert_eq!(state.theme.name.as_deref(), Some("nord"));
            assert_eq!(state.extra["sidebar"]["future"].as_integer(), Some(42));
        }
        std::fs::write(&path, "[broken").unwrap();
        assert!(set_tui_sidebar_at(&path, &SavedTuiSidebar::default()).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "[broken");
    }

    #[test]
    fn tui_state_updates_preserve_sibling_and_unknown_fields() {
        let _guard = ENV_LOCK.lock().expect("environment lock");
        let temp = tempfile::tempdir().expect("temp dir");
        let state_path = temp.path().join("tui.toml");
        std::fs::write(
            &state_path,
            "future = 'kept'\n[theme]\nname = 'bcode-dark'\naccent = 'kept'\n[presentation]\nfuture = 7\n",
        )
        .expect("state should be written");
        let previous_state = std::env::var_os("BCODE_TUI_STATE");
        // SAFETY: tests that mutate process configuration are serialized by ENV_LOCK.
        unsafe { std::env::set_var("BCODE_TUI_STATE", &state_path) };

        let mut selected = PresentationStreamingConfig {
            curve: StreamingInterpolationCurveConfig::EaseInOut,
            graphemes_per_second: 20_000,
            max_lag_ms: 2_000,
            ..PresentationStreamingConfig::default()
        };
        selected.pages.live = StreamingKindLiveConfig::Hidden;
        let policy = StreamingPresentationOverride::between(
            &PresentationStreamingConfig::default(),
            &selected,
        );
        set_tui_streaming_presentation_override(policy).expect("streaming state should write");
        let normalized = StreamingPresentationOverride {
            graphemes_per_second:
                bcode_session_view_models::StreamingPresentationPolicy::MAX_GRAPHEMES_PER_SECOND,
            max_lag_ms: bcode_session_view_models::StreamingPresentationPolicy::MAX_LAG_MS,
            ..policy
        };
        assert_eq!(
            load_tui_streaming_presentation_override_from(&state_path)
                .expect("streaming state should load"),
            Some(normalized)
        );
        set_tui_theme_selection("bcode-light").expect("theme should update");
        let contents = std::fs::read_to_string(&state_path).expect("state should read");
        assert!(contents.contains("future = \"kept\""), "{contents}");
        assert!(contents.contains("accent = \"kept\""), "{contents}");
        assert!(contents.contains("future = 7"), "{contents}");
        assert_eq!(
            load_tui_streaming_presentation_override_from(&state_path)
                .expect("streaming state should survive theme update"),
            Some(normalized)
        );
        clear_tui_theme_selection().expect("theme should clear");
        assert_eq!(
            load_tui_streaming_presentation_override_from(&state_path)
                .expect("streaming state should survive theme clear"),
            Some(normalized)
        );
        set_tui_theme_selection("bcode-light").expect("theme should update again");

        clear_tui_streaming_presentation_override().expect("streaming state should clear");
        assert_eq!(
            load_tui_theme_selection_from(&state_path).expect("theme should survive clear"),
            Some("bcode-light".to_owned())
        );
        assert_eq!(
            load_tui_streaming_presentation_override_from(&state_path)
                .expect("streaming state should load"),
            None
        );
        restore_env("BCODE_TUI_STATE", previous_state);
    }

    #[test]
    fn streaming_state_updates_never_touch_declarative_config() {
        let _guard = ENV_LOCK.lock().expect("environment lock");
        let temp = tempfile::tempdir().expect("temp dir");
        let config_path = temp.path().join("bcode.toml");
        let state_path = temp.path().join("tui.toml");
        std::fs::write(
            &config_path,
            "[presentation.streaming]\ngraphemes_per_second = 175\n",
        )
        .expect("config should be written");
        let original = std::fs::read_to_string(&config_path).expect("config should read");
        let previous_config = std::env::var_os(BCODE_CONFIG_ENV);
        let previous_state = std::env::var_os("BCODE_TUI_STATE");
        // SAFETY: tests that mutate process configuration are serialized by ENV_LOCK.
        unsafe {
            std::env::set_var(BCODE_CONFIG_ENV, &config_path);
            std::env::set_var("BCODE_TUI_STATE", &state_path);
        }

        set_tui_streaming_presentation_override(StreamingPresentationOverride::between(
            &PresentationStreamingConfig::default(),
            &PresentationStreamingConfig::default(),
        ))
        .expect("override should write");
        assert_eq!(
            std::fs::read_to_string(&config_path).expect("config should remain readable"),
            original
        );
        clear_tui_streaming_presentation_override().expect("override should clear");
        assert_eq!(
            std::fs::read_to_string(&config_path).expect("config should remain readable"),
            original
        );
        restore_env(BCODE_CONFIG_ENV, previous_config);
        restore_env("BCODE_TUI_STATE", previous_state);
    }

    #[test]
    fn streaming_kinds_resolve_against_the_global_values() {
        use bcode_session_view_models::{StreamingKind, StreamingLiveMode};
        let globals = [
            ("render", StreamingLiveMode::Render),
            ("source", StreamingLiveMode::Source),
            ("hidden", StreamingLiveMode::Hidden),
        ];
        let kinds = [
            ("inherit", None),
            ("render", Some(StreamingLiveMode::Render)),
            ("source", Some(StreamingLiveMode::Source)),
            ("hidden", Some(StreamingLiveMode::Hidden)),
        ];
        let smooths = [
            ("\"inherit\"", None),
            ("true", Some(true)),
            ("false", Some(false)),
        ];
        for (global_name, global) in globals {
            for global_smooth in [true, false] {
                for (kind_name, kind_live) in kinds {
                    for (smooth_name, kind_smooth) in smooths {
                        let text = format!(
                            "[presentation.streaming]\nlive = \"{global_name}\"\n\
                             smooth = {global_smooth}\n\
                             [presentation.streaming.markdown]\nlive = \"{kind_name}\"\n\
                             smooth = {smooth_name}\n\
                             [presentation.streaming.pages]\nlive = \"{kind_name}\"\n"
                        );
                        let config: BcodeConfig = toml::from_str(&text).expect("parses");
                        let policy = config.presentation.streaming.policy();
                        let expected_live = kind_live.unwrap_or(global);
                        let expected_smooth = kind_smooth.unwrap_or(global_smooth);
                        assert_eq!(policy.live_mode(StreamingKind::Markdown), expected_live);
                        assert_eq!(policy.live_mode(StreamingKind::Pages), expected_live);
                        assert_eq!(policy.live_mode(StreamingKind::Reasoning), global);
                        assert_eq!(policy.live_mode(StreamingKind::ToolPreviews), global);
                        assert_eq!(policy.smooths(StreamingKind::Markdown), expected_smooth);
                        // Page fences take the Markdown kind's smoothing.
                        assert_eq!(policy.smooths(StreamingKind::Pages), expected_smooth);
                        assert_eq!(policy.smooths(StreamingKind::Reasoning), global_smooth);
                        assert!(!policy.smooths(StreamingKind::ToolPreviews));
                        let rendered = super::config_to_toml(&config);
                        let reparsed: BcodeConfig =
                            toml::from_str(&rendered).expect("rendered config parses");
                        assert_eq!(reparsed.presentation, config.presentation, "{rendered}");
                    }
                }
            }
        }
        let legacy: BcodeConfig =
            toml::from_str("[presentation.streaming]\nenabled = false\n").expect("alias parses");
        assert!(!legacy.presentation.streaming.smooth);
        assert!(legacy.presentation.streaming.policy().is_immediate());
        let unknown = toml::from_str::<BcodeConfig>(
            "[presentation.streaming.reasoning]\nsmooth = \"sometimes\"\n",
        );
        assert!(unknown.is_err());
    }

    #[test]
    fn streaming_override_merges_over_configuration_field_by_field() {
        use bcode_session_view_models::{StreamingKind, StreamingLiveMode};
        let mut declarative = PresentationStreamingConfig::default();
        declarative.pages.live = StreamingKindLiveConfig::Source;
        declarative.reasoning.smooth = StreamingKindSmoothConfig::Off;

        // Flipping the global mode at runtime keeps the kinds set in configuration.
        let mut selected = declarative;
        selected.live = StreamingLiveModeConfig::Hidden;
        let flipped = StreamingPresentationOverride::between(&declarative, &selected);
        assert_eq!(flipped.live, Some(StreamingLiveModeConfig::Hidden));
        assert!(flipped.pages.is_empty() && flipped.reasoning.is_empty());
        let policy = flipped.apply(&declarative).policy();
        assert_eq!(
            policy.live_mode(StreamingKind::Markdown),
            StreamingLiveMode::Hidden
        );
        assert_eq!(
            policy.live_mode(StreamingKind::Pages),
            StreamingLiveMode::Source
        );
        assert!(!policy.smooths(StreamingKind::Reasoning));

        // A later configuration change to an unset field still applies.
        let mut edited = declarative;
        edited.pages.live = StreamingKindLiveConfig::Render;
        assert_eq!(
            flipped
                .apply(&edited)
                .policy()
                .live_mode(StreamingKind::Pages),
            StreamingLiveMode::Render
        );

        // An override can set a kind back to inherit over an explicit configuration value.
        let mut inherit = declarative;
        inherit.pages.live = StreamingKindLiveConfig::Inherit;
        let reset = StreamingPresentationOverride::between(&declarative, &inherit);
        assert_eq!(reset.pages.live, Some(StreamingKindLiveConfig::Inherit));
        assert_eq!(reset.apply(&declarative), inherit);
        assert_eq!(
            effective_streaming_presentation(&declarative, None),
            declarative
        );
    }

    #[test]
    fn streaming_override_state_reads_older_files_and_keeps_unknown_keys() {
        let temp = tempfile::tempdir().expect("temp dir");
        let state_path = temp.path().join("tui.toml");
        std::fs::write(
            &state_path,
            "[presentation.streaming]\nenabled = false\ncurve = 'ease_in'\n\
             graphemes_per_second = 120\nmax_lag_ms = 30\nfuture = 'kept'\n",
        )
        .expect("state should be written");
        let loaded = load_tui_streaming_presentation_override_from(&state_path)
            .expect("older state loads")
            .expect("override present");
        assert!(!loaded.smooth);
        assert_eq!(loaded.curve, StreamingInterpolationCurveConfig::EaseIn);
        assert_eq!(loaded.live, None);
        assert!(loaded.markdown.is_empty());

        let next = StreamingPresentationOverride {
            markdown: StreamingKindOverride {
                live: Some(StreamingKindLiveConfig::Source),
                smooth: Some(StreamingKindSmoothConfig::On),
            },
            ..loaded
        };
        set_tui_streaming_presentation_override_at(&state_path, next).expect("state writes");
        let contents = std::fs::read_to_string(&state_path).expect("state reads");
        assert!(contents.contains("future = \"kept\""), "{contents}");
        // Older builds read the always-set fields under their original names.
        assert!(contents.contains("enabled = false"), "{contents}");
        assert_eq!(
            load_tui_streaming_presentation_override_from(&state_path).expect("state loads"),
            Some(next)
        );
    }

    #[test]
    fn malformed_tui_state_fails_closed() {
        let temp = tempfile::tempdir().expect("temp dir");
        let state_path = temp.path().join("tui.toml");
        std::fs::write(
            &state_path,
            "[presentation.streaming]\ncurve = 'future_curve'\n",
        )
        .expect("state should be written");
        assert!(load_tui_streaming_presentation_override_from(&state_path).is_err());
    }

    #[test]
    fn zero_client_request_timeout_is_rejected() {
        let value: toml::Value =
            toml::from_str("[client]\nrequest_timeout_secs = 0\n").expect("config should parse");
        let error = super::validate_config_value(value, "test config")
            .expect_err("zero timeout should be rejected");
        assert!(error.to_string().contains("must be greater than zero"));
    }

    const TEST_CODE_REVIEW_PLUGIN_ID: &str = "bcode.code_review";
    const TEST_AGENT_PROFILE_PLUGIN_ID: &str = "bcode.default-agents";
    const TEST_PI_SESSION_IMPORT_PLUGIN_ID: &str = "bcode.pi-session-import";
    const TEST_DOCUMENT_PLUGIN_ID: &str = "bcode.example-document";
    const TEST_FILESYSTEM_PLUGIN_ID: &str = "bcode.example-filesystem";
    const TEST_GIT_PLUGIN_ID: &str = "bcode.example-git";
    const TEST_SHELL_PLUGIN_ID: &str = "bcode.example-shell";
    const TEST_WEB_SEARCH_PLUGIN_ID: &str = "bcode.example-web-search";
    const TEST_WORKTREE_PLUGIN_ID: &str = "bcode.example-worktree";
    const TEST_DEFAULT_CORE_PLUGIN_IDS: &[&str] = &[
        TEST_CODE_REVIEW_PLUGIN_ID,
        TEST_DOCUMENT_PLUGIN_ID,
        TEST_FILESYSTEM_PLUGIN_ID,
        TEST_GIT_PLUGIN_ID,
        TEST_SHELL_PLUGIN_ID,
        TEST_WEB_SEARCH_PLUGIN_ID,
        TEST_WORKTREE_PLUGIN_ID,
        TEST_AGENT_PROFILE_PLUGIN_ID,
        TEST_PI_SESSION_IMPORT_PLUGIN_ID,
    ];

    static ENV_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn recovery_current_load_retains_effective_exclusive_context_and_profile() {
        let _lock = ENV_LOCK.lock().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("exclusive.toml");
        std::fs::write(&path, "[contexts.entries.work.model.profiles.fast]\nprovider_plugin_id='owned.provider'\nmodel_id='fast-model'\n").unwrap();
        let overrides = ConfigLoadOverrides {
            exclusive_config_path: Some(path.clone()),
            cli_config_toml: Some(
                "[contexts]\nactive='work'\n[model]\nprofile='fast'\n".to_owned(),
            ),
            ..Default::default()
        };
        let _override = push_process_config_overrides(overrides.clone());
        let (config, launch) = recovery::load_current_config_with_recovery_context().unwrap();
        assert_eq!(config.active_context.as_deref(), Some("work"));
        assert_eq!(config.model.profile.as_deref(), Some("fast"));
        let sources = launch.recovery_sources.as_ref().unwrap();
        assert_eq!(sources.exclusive_config_path.as_ref(), Some(&path));
        assert_eq!(sources.active_context.as_deref(), Some("work"));
        assert_eq!(sources.model_profile.as_deref(), Some("fast"));
        assert!(!sources.inline_overrides);
        let environment = ConfigEnvironmentSnapshot::isolated(dir.path());
        let (deterministic, retained) =
            recovery::load_config_with_recovery_context(&environment, &overrides).unwrap();
        assert_eq!(
            recovery::execution_fingerprint(&config).unwrap(),
            recovery::execution_fingerprint(&deterministic).unwrap()
        );
        assert_eq!(retained.recovery_sources.unwrap().cwd, dir.path());
        recovery::capture_with_sources(&config, sources, &[dir.path().to_owned()]).unwrap();
    }

    #[test]
    fn request_overlay_preserves_launch_layers_and_restores_them() {
        let _lock = ENV_LOCK.lock().unwrap();
        let original = ConfigLoadOverrides {
            cli_config_path: Some(PathBuf::from("selected.toml")),
            cli_config_toml: Some(
                "[observability]\npersist_model_requests = false\n[model]\nprofile = 'sol'".into(),
            ),
            ..Default::default()
        };
        let _selection = crate::push_process_config_overrides(original.clone());
        let overlay = crate::push_process_inline_config_overlay(
            "[observability]\npersist_model_requests = true",
        )
        .unwrap();
        let current = crate::effective_config_overrides(&crate::ProcessConfigEnvironment);
        assert_eq!(current.cli_config_path, original.cli_config_path);
        let value: toml::Value = toml::from_str(&current.cli_config_toml.unwrap()).unwrap();
        assert_eq!(value["model"]["profile"].as_str(), Some("sol"));
        assert_eq!(
            value["observability"]["persist_model_requests"].as_bool(),
            Some(true)
        );
        drop(overlay);
        assert_eq!(
            crate::effective_config_overrides(&crate::ProcessConfigEnvironment),
            original
        );
    }

    #[test]
    fn launch_provenance_and_selection_toggle_are_secret_safe() {
        let _lock = ENV_LOCK.lock().unwrap();
        let _guard = crate::push_process_config_overrides(ConfigLoadOverrides {
            env_config_path: Some(PathBuf::from("providers/sol.toml")),
            env_config_toml: Some("secret-inline-value".into()),
            ..Default::default()
        });
        let launch = crate::config_launch_context(std::path::Path::new("/client"));
        assert_eq!(
            launch.config_files,
            vec![PathBuf::from("/client/providers/sol.toml")]
        );
        assert!(launch.inline_overrides);
        assert!(
            !serde_json::to_string(&launch)
                .unwrap()
                .contains("secret-inline-value")
        );
        let mut config = BcodeConfig::default();
        config.system_prompt.sections.config_selection = false;
        let encoded = crate::encode_effective_config(&config).unwrap();
        let decoded: BcodeConfig = toml::from_str(&encoded).unwrap();
        assert!(!decoded.system_prompt.sections.config_selection);
        assert!(
            BcodeConfig::default()
                .system_prompt
                .sections
                .config_selection
        );
    }

    #[test]
    fn auth_pool_without_priming_round_trips_through_effective_transport() {
        let loaded = crate::validate_config_value(
            toml::from_str("[auth.pools.accounts]\nprofiles = [\"one\"]\n").unwrap(),
            "test",
        )
        .unwrap();
        let empty_table = crate::validate_config_value(
            toml::from_str(
                "[auth.pools.accounts]\nprofiles = [\"one\"]\n[auth.pools.accounts.priming]\n",
            )
            .unwrap(),
            "test",
        )
        .unwrap();
        assert_eq!(loaded, empty_table);
        let transported =
            crate::decode_effective_config(&crate::encode_effective_config(&loaded).unwrap())
                .unwrap();
        assert_eq!(transported, loaded);
        assert_eq!(
            crate::recovery::execution_fingerprint(&transported).unwrap(),
            crate::recovery::execution_fingerprint(&loaded).unwrap()
        );
    }

    #[test]
    fn stable_config_doc_sections_are_derive_backed() {
        for (section, keys) in [
            ("system_prompt", &["mode", "text", "sections"][..]),
            ("skills", &["enabled", "auto_activate", "prompt"]),
            (
                "observability",
                &["level", "persist_tool_io", "max_blob_bytes"],
            ),
            ("client", &["request_timeout_secs"]),
            ("daemon", &["idle_shutdown", "idle_shutdown_after_secs"]),
            ("worktree", &["root", "branch_prefix", "setup"]),
            ("tools", &["shell"]),
            (
                "session_import",
                &["enabled", "auto_discover_on_startup", "pi", "opencode"],
            ),
        ] {
            let root_fields = BcodeConfig::field_docs();
            let field = root_fields
                .iter()
                .find(|field| field.toml_key == section)
                .unwrap_or_else(|| panic!("missing root config doc section: {section}"));
            let Some(NestedFieldDoc::Inline { fields, .. }) = &field.nested else {
                panic!("root config doc section {section} is not inline nested");
            };

            for key in keys {
                assert!(
                    fields.iter().any(|field| field.toml_key == *key),
                    "missing derived key {section}.{key}"
                );
            }
        }

        assert_eq!(
            super::SystemPromptMode::config_doc_values(),
            &["default", "replace"]
        );
        assert_eq!(
            super::SkillAutoActivateMode::config_doc_values(),
            &["off", "suggest", "on"]
        );
        assert_eq!(
            super::ShellToolEnvMode::config_doc_values(),
            &["auto", "inherit", "direnv"]
        );
    }

    #[test]
    fn config_doc_sections_include_real_defaults() {
        let fields = BcodeConfig::field_docs();

        assert_section_defaults(
            &fields,
            "observability",
            &[("level", "standard"), ("persist_tool_io", "true")],
        );
        assert_section_defaults(
            &fields,
            "skills",
            &[("enabled", "true"), ("auto_activate", "suggest")],
        );
        assert_section_defaults(
            &fields,
            "daemon",
            &[
                ("idle_shutdown", "true"),
                ("idle_shutdown_after_secs", "900"),
            ],
        );
        assert_section_defaults(&fields, "model", &[]);
        assert_section_defaults(
            &fields,
            "plugins",
            &[
                ("default", "bundled"),
                ("enabled", "[]"),
                ("disabled", "[]"),
            ],
        );
    }

    #[test]
    fn config_doc_nested_defaults_cover_manual_dynamic_sections() {
        let fields = BcodeConfig::field_docs();

        assert_nested_defaults(
            &fields,
            "model",
            "retry",
            &[
                ("enabled", "true"),
                ("overload_retry_forever", "—"),
                ("max_overload_retries", "—"),
                ("overload_max_delay_ms", "600000"),
                ("no_progress_timeout_retry_forever", "—"),
                ("max_no_progress_timeout_retries", "—"),
                ("no_progress_timeout_max_delay_ms", "600000"),
            ],
        );
        assert_nested_defaults(
            &fields,
            "model",
            "compaction",
            &[
                ("mode", "auto"),
                ("backend", "auto"),
                ("experimental_adaptive_packing", "false"),
                ("proactive_threshold_percent", "90"),
                ("keep_recent_tokens", "20000"),
                ("context_chars", "0"),
            ],
        );
        assert_nested_defaults(
            &fields,
            "tui",
            "mouse",
            &[("scroll_rows", "3"), ("double_click_select", "word")],
        );
        assert_map_value_defaults(
            &fields,
            "auth",
            "pools",
            &[("strategy", "failover"), ("profiles", "[]")],
        );
        assert_map_value_defaults(&fields, "agent", "", &[("tools", "{}")]);
    }

    fn assert_section_defaults(fields: &[FieldDoc], section: &str, expected: &[(&str, &str)]) {
        let section = fields
            .iter()
            .find(|field| field.toml_key == section)
            .unwrap_or_else(|| panic!("missing section {section}"));
        let Some(NestedFieldDoc::Inline { defaults, .. }) = &section.nested else {
            panic!("section {} is not inline nested", section.toml_key);
        };
        assert_defaults(defaults, expected);
    }

    fn assert_nested_defaults(
        fields: &[FieldDoc],
        section: &str,
        nested: &str,
        expected: &[(&str, &str)],
    ) {
        let section = fields
            .iter()
            .find(|field| field.toml_key == section)
            .unwrap_or_else(|| panic!("missing section {section}"));
        let Some(NestedFieldDoc::Inline { fields, .. }) = &section.nested else {
            panic!("section {} is not inline nested", section.toml_key);
        };
        let nested = fields
            .iter()
            .find(|field| field.toml_key == nested)
            .unwrap_or_else(|| panic!("missing nested field {nested}"));
        let Some(NestedFieldDoc::Inline { defaults, .. }) = &nested.nested else {
            panic!("nested field {} is not inline nested", nested.toml_key);
        };
        assert_defaults(defaults, expected);
    }

    fn assert_map_value_defaults(
        fields: &[FieldDoc],
        section: &str,
        map_key: &str,
        expected: &[(&str, &str)],
    ) {
        let section = fields
            .iter()
            .find(|field| field.toml_key == section)
            .unwrap_or_else(|| panic!("missing section {section}"));
        let Some(NestedFieldDoc::Inline { fields, .. }) = &section.nested else {
            panic!("section {} is not inline nested", section.toml_key);
        };
        let map = fields
            .iter()
            .find(|field| field.toml_key == map_key)
            .unwrap_or_else(|| panic!("missing map field {map_key}"));
        let Some(NestedFieldDoc::Map { value_defaults, .. }) = &map.nested else {
            panic!("field {} is not a map", map.toml_key);
        };
        assert_defaults(value_defaults, expected);
    }

    fn assert_dynamic_map_value(
        fields: &[FieldDoc],
        section: &str,
        map_field: &str,
        key_placeholder: &str,
        value_type: &str,
    ) {
        let section_fields = section_fields(fields, section);
        let field = find_field_path(section_fields, map_field)
            .unwrap_or_else(|| panic!("missing dynamic map field {section}.{map_field}"));
        let Some(NestedFieldDoc::MapValue {
            key_placeholder: actual_key,
            value_type_display,
            ..
        }) = &field.nested
        else {
            panic!("field {section}.{map_field} is not a dynamic map value");
        };
        assert_eq!(
            (*actual_key, *value_type_display),
            (key_placeholder, value_type)
        );
    }

    fn assert_nested_dynamic_map_value(
        fields: &[FieldDoc],
        section: &str,
        map_field: &str,
        nested_field: &str,
        key_placeholder: &str,
        value_type: &str,
    ) {
        let fields = nested_map_fields(fields, section, map_field);
        let field = find_field_path(fields, nested_field).unwrap_or_else(|| {
            panic!("missing nested dynamic map field {section}.{map_field}.{nested_field}")
        });
        let Some(NestedFieldDoc::MapValue {
            key_placeholder: actual_key,
            value_type_display,
            ..
        }) = &field.nested
        else {
            panic!("field {section}.{map_field}.{nested_field} is not a dynamic map value");
        };
        assert_eq!(
            (*actual_key, *value_type_display),
            (key_placeholder, value_type)
        );
    }

    fn assert_nested_dynamic_list_value(
        fields: &[FieldDoc],
        section: &str,
        map_field: &str,
        nested_field: &str,
        index_placeholder: &str,
    ) {
        let fields = nested_map_fields(fields, section, map_field);
        let field = find_field_path(fields, nested_field).unwrap_or_else(|| {
            panic!("missing nested dynamic list field {section}.{map_field}.{nested_field}")
        });
        let Some(NestedFieldDoc::ListValue {
            index_placeholder: actual_index,
            ..
        }) = &field.nested
        else {
            panic!("field {section}.{map_field}.{nested_field} is not a dynamic list value");
        };
        assert_eq!(*actual_index, index_placeholder);
    }

    fn nested_map_fields<'a>(
        fields: &'a [FieldDoc],
        section: &str,
        map_field: &str,
    ) -> &'a [FieldDoc] {
        let fields = section_fields(fields, section);
        let map = find_field_path(fields, map_field)
            .unwrap_or_else(|| panic!("missing map field {section}.{map_field}"));
        let Some(NestedFieldDoc::Map { value_fields, .. }) = &map.nested else {
            panic!("field {section}.{map_field} is not a nested map");
        };
        value_fields
    }

    fn section_fields<'a>(fields: &'a [FieldDoc], section: &str) -> &'a [FieldDoc] {
        let section = fields
            .iter()
            .find(|field| field.toml_key == section)
            .unwrap_or_else(|| panic!("missing section {section}"));
        let Some(NestedFieldDoc::Inline { fields, .. }) = &section.nested else {
            panic!("section {} is not inline nested", section.toml_key);
        };
        fields
    }

    fn find_field_path<'a>(fields: &'a [FieldDoc], path: &str) -> Option<&'a FieldDoc> {
        let (head, tail) = path.split_once('.').unwrap_or((path, ""));
        let field = fields.iter().find(|field| field.toml_key == head)?;
        if tail.is_empty() {
            return Some(field);
        }
        let NestedFieldDoc::Inline { fields, .. } = field.nested.as_ref()? else {
            return None;
        };
        find_field_path(fields, tail)
    }

    fn assert_defaults(defaults: &BTreeMap<String, String>, expected: &[(&str, &str)]) {
        for (key, value) in expected {
            assert_eq!(
                defaults.get(*key).map(String::as_str),
                Some(*value),
                "unexpected default for {key}"
            );
        }
    }

    #[test]
    fn retired_tui_engine_key_still_parses_and_is_not_documented() {
        for value in ["v1", "v2"] {
            let config: BcodeConfig =
                toml::from_str(&format!("[tui]\nengine = \"{value}\"")).expect("config parses");
            let rendered = toml::to_string(&config.tui).expect("tui config serializes");
            assert!(!rendered.contains("engine"), "{rendered}");
        }
        let fields = BcodeConfig::field_docs();
        assert!(find_field_path(section_fields(&fields, "tui"), "engine").is_none());
    }

    #[test]
    fn tui_transcript_scrollbar_key_parses_and_defaults_to_off() {
        for input in ["", "[tui]"] {
            let config: BcodeConfig = toml::from_str(input).expect("config parses");
            assert_eq!(
                config.tui.transcript_scrollbar,
                super::TuiTranscriptScrollbar::Off
            );
        }
        for (value, expected) in [
            ("off", super::TuiTranscriptScrollbar::Off),
            ("overlay", super::TuiTranscriptScrollbar::Overlay),
            ("gutter", super::TuiTranscriptScrollbar::Gutter),
        ] {
            let config: BcodeConfig =
                toml::from_str(&format!("[tui]\ntranscript_scrollbar = \"{value}\""))
                    .expect("config parses");
            assert_eq!(config.tui.transcript_scrollbar, expected);
            let rendered = toml::to_string(&config.tui).expect("tui config serializes");
            assert!(
                rendered.contains(&format!("transcript_scrollbar = \"{value}\"")),
                "{rendered}"
            );
        }
        assert!(toml::from_str::<BcodeConfig>("[tui]\ntranscript_scrollbar = \"left\"").is_err());
        assert_eq!(
            super::TuiTranscriptScrollbar::config_doc_values(),
            &["off", "overlay", "gutter"]
        );
        let fields = BcodeConfig::field_docs();
        assert!(find_field_path(section_fields(&fields, "tui"), "transcript_scrollbar").is_some());
    }

    #[test]
    fn tui_selection_defaults_and_partial_tables() {
        let default = super::TuiSelectionConfig::default();
        assert!(default.auto_copy_on_mouse_release);
        assert!(default.clear_after_copy);
        assert_eq!(default.clear_delay_ms, 1000);
        for input in ["", "[tui]", "[tui.selection]"] {
            let config: BcodeConfig = toml::from_str(input).expect("config parses");
            assert_eq!(config.tui.selection, default);
        }
        for (input, expected) in [
            (
                "auto_copy_on_mouse_release = false",
                super::TuiSelectionConfig {
                    auto_copy_on_mouse_release: false,
                    ..default
                },
            ),
            (
                "clear_after_copy = false",
                super::TuiSelectionConfig {
                    clear_after_copy: false,
                    ..default
                },
            ),
            (
                "clear_delay_ms = 0",
                super::TuiSelectionConfig {
                    clear_delay_ms: 0,
                    ..default
                },
            ),
            (
                "clear_delay_ms = 2750",
                super::TuiSelectionConfig {
                    clear_delay_ms: 2750,
                    ..default
                },
            ),
        ] {
            let config: BcodeConfig = toml::from_str(&format!("[tui.selection]\n{input}\n"))
                .expect("partial selection config parses");
            assert_eq!(config.tui.selection, expected);
        }
        assert_nested_defaults(
            &BcodeConfig::field_docs(),
            "tui",
            "selection",
            &[
                ("auto_copy_on_mouse_release", "true"),
                ("clear_after_copy", "true"),
                ("clear_delay_ms", "1000"),
            ],
        );
    }

    #[test]
    fn tui_selection_writing_and_transport_preserve_settings() {
        for clear_delay_ms in [0, 1000, 2750, i64::MAX.cast_unsigned()] {
            for (auto_copy_on_mouse_release, clear_after_copy) in
                [(true, true), (false, true), (true, false), (false, false)]
            {
                let mut config = BcodeConfig::default();
                config.tui.selection = super::TuiSelectionConfig {
                    auto_copy_on_mouse_release,
                    clear_after_copy,
                    clear_delay_ms,
                };
                for encoded in [
                    super::config_to_toml(&config),
                    super::encode_effective_config(&config).expect("effective config encodes"),
                ] {
                    let decoded: BcodeConfig =
                        toml::from_str(&encoded).expect("written config parses");
                    assert_eq!(decoded.tui.selection, config.tui.selection);
                }
            }
        }
        // JSON can represent the full public u64 range; TOML integers are signed 64-bit.
        let extreme = super::TuiSelectionConfig {
            clear_delay_ms: u64::MAX,
            ..Default::default()
        };
        let encoded = serde_json::to_string(&extreme).expect("selection serializes");
        let decoded: super::TuiSelectionConfig =
            serde_json::from_str(&encoded).expect("selection parses");
        assert_eq!(decoded, extreme);
        assert!(toml::from_str::<super::TuiSelectionConfig>("clear_delay_ms = -1").is_err());
    }

    #[test]
    fn tui_selection_layers_merge_individual_fields() {
        let temp = tempfile::tempdir().expect("temp dir");
        let user = temp.path().join("user.toml");
        let project = temp.path().join("project.toml");
        std::fs::write(&user, "[tui.selection]\nauto_copy_on_mouse_release = false\nclear_after_copy = false\nclear_delay_ms = 2750\n").expect("user config writes");
        std::fs::write(&project, "[tui.selection]\nclear_delay_ms = 0\n")
            .expect("project config writes");
        let paths = [user, project];
        let config = load_config_from_paths_with_overrides(&paths, &ConfigLoadOverrides::default())
            .expect("layers load");
        assert_eq!(
            config.tui.selection,
            super::TuiSelectionConfig {
                auto_copy_on_mouse_release: false,
                clear_after_copy: false,
                clear_delay_ms: 0,
            }
        );
        let overrides = ConfigLoadOverrides::default().with_cli_config_toml(Some(
            "[tui.selection]\nclear_after_copy = true\n".to_owned(),
        ));
        let overridden =
            load_config_from_paths_with_overrides(&paths, &overrides).expect("override loads");
        assert_eq!(
            overridden.tui.selection,
            super::TuiSelectionConfig {
                clear_after_copy: true,
                ..config.tui.selection
            }
        );
    }

    #[test]
    fn tui_render_config_defaults_bounds_zero_and_round_trips() {
        let default = TuiRenderConfig::default();
        assert_eq!(default.max_fps, 60);
        assert_eq!(
            default.frame_interval(),
            Some(std::time::Duration::from_secs_f64(1.0 / 60.0))
        );
        assert_eq!(TuiRenderConfig { max_fps: 0 }.frame_interval(), None);
        assert_eq!(
            TuiRenderConfig { max_fps: 500 }.frame_interval(),
            Some(std::time::Duration::from_secs_f64(1.0 / 240.0))
        );
        let encoded = toml::to_string(&default).expect("render config serializes");
        let decoded: TuiRenderConfig = toml::from_str(&encoded).expect("render config parses");
        assert_eq!(decoded, default);
    }

    #[test]
    fn config_doc_schema_documents_dynamic_map_and_list_entries() {
        let fields = BcodeConfig::field_docs();

        assert_dynamic_map_value(&fields, "plugins", "config", "<plugin-id>.<setting>", "any");
        assert_nested_dynamic_map_value(
            &fields,
            "model",
            "profiles",
            "request",
            "<request-key>",
            "any",
        );
        assert_nested_dynamic_list_value(&fields, "auth", "pools", "profiles", "<index>");
        assert_nested_dynamic_map_value(&fields, "agent", "", "tools", "<tool-id>", "bool");
        assert_nested_dynamic_map_value(
            &fields,
            "agent",
            "",
            "permission.command",
            "<pattern>",
            "string",
        );
    }

    #[test]
    fn root_config_doc_schema_documents_major_nested_sections() {
        let fields = BcodeConfig::field_docs();

        for section in ["model", "auth", "agent", "skills", "system_prompt", "tools"] {
            assert!(
                fields.iter().any(|field| field.toml_key == section),
                "missing root config doc section: {section}"
            );
        }
    }

    #[test]
    fn removed_shorthand_agent_tool_ids_are_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let env = ConfigEnvironmentSnapshot::isolated(dir.path());
        for (tool_id, replacement) in [
            ("bash", "shell.run"),
            ("command", "shell.run"),
            ("read", "filesystem.read"),
            ("grep", "filesystem.grep"),
            ("find", "filesystem.find"),
            ("ls", "filesystem.list"),
            ("stat", "filesystem.stat"),
            ("write", "filesystem.write"),
            ("edit", "filesystem.edit"),
            ("worktree.read", "worktree.list"),
        ] {
            let result = super::load_config_from_paths_with_overrides_and_environment(
                &[],
                &ConfigLoadOverrides {
                    cli_config_toml: Some(format!("[agent.plan.tools]\n\"{tool_id}\" = true\n")),
                    ..ConfigLoadOverrides::default()
                },
                &env,
            );

            assert!(
                matches!(
                    result,
                    Err(ConfigError::RemovedShorthandToolId {
                        agent_id,
                        tool_id: actual_tool_id,
                        replacement: actual_replacement,
                    }) if agent_id == "plan" && actual_tool_id == tool_id && actual_replacement == replacement
                ),
                "{tool_id} should be rejected with replacement {replacement}"
            );
        }
    }

    #[test]
    fn removed_permission_bash_category_is_rejected() {
        let result = load_config_from_paths_with_overrides(
            &[],
            &ConfigLoadOverrides::from_env_with_cli(
                None,
                Some("[agent.plan.permission]\nbash = { \"*\" = \"deny\" }\n".to_string()),
            ),
        );

        assert!(matches!(
            result,
            Err(ConfigError::RemovedPermissionCategory {
                agent_id,
                category,
                replacement: "command"
            }) if agent_id == "plan" && category == "bash"
        ));
    }

    #[test]
    fn auth_pool_config_loads_from_toml_and_resolves_model_profile() {
        let config: BcodeConfig = toml::from_str(
            r#"
[auth.profiles.openai]
backend = "sshenv"
scheme = "chatgpt"

[auth.profiles.openai-2]
backend = "sshenv"
scheme = "chatgpt"

[auth.pools.openai]
provider_plugin_id = "bcode.openai-compatible"
strategy = "failover"
profiles = ["openai", "openai-2"]

[model.profiles.openai]
provider_plugin_id = "bcode.openai-compatible"
model_id = "gpt-5.5"
auth_pool = "openai"
"#,
        )
        .expect("config should parse");

        let pool = config
            .auth
            .pools
            .get("openai")
            .expect("auth pool should parse");
        assert_eq!(pool.profiles, vec!["openai", "openai-2"]);
        assert_eq!(
            pool.provider_plugin_id.as_deref(),
            Some("bcode.openai-compatible")
        );

        let mut config = config;
        config.model.profile = Some("openai".to_string());
        let environment = ConfigEnvironmentSnapshot::isolated(unique_temp_dir());
        let selection = config.resolved_model_selection_with_environment(&environment);
        assert_eq!(selection.auth_pool.as_deref(), Some("openai"));
        assert_eq!(selection.auth_profile, None);
        assert_eq!(
            selection.provider_source,
            Some(crate::ModelSelectionSource::Profile {
                name: "openai".to_string()
            })
        );
        assert_eq!(
            selection.model_source,
            Some(crate::ModelSelectionSource::Profile {
                name: "openai".to_string()
            })
        );
    }

    #[test]
    fn model_retry_config_loads_from_toml() {
        let config: BcodeConfig = toml::from_str(
            r#"
[model.retry]
overload_retry_forever = false
max_overload_retries = 3
overload_initial_delay_ms = 1000
overload_max_delay_ms = 10000
no_progress_timeout_enabled = false
no_progress_timeout_retry_forever = false
max_no_progress_timeout_retries = 4
no_progress_timeout_initial_delay_ms = 1500
no_progress_timeout_max_delay_ms = 12000
remote_catalog_rules_enabled = false

[[model.retry.rules]]
id = "unsupported-content-type"
provider_plugin_id = "bcode.openai-compatible"
model_id_contains = "claude"
max_retries = 2
retry_forever = false
initial_delay_ms = 500
max_delay_ms = 4000
use_provider_retry_hint = false

[model.retry.rules.match]
code = "http_400"
message_contains = "Unsupported content type"
"#,
        )
        .expect("config should parse");

        assert_eq!(config.model.retry.overload_retry_forever, Some(false));
        assert_eq!(config.model.retry.max_overload_retries, Some(3));
        assert_eq!(config.model.retry.overload_initial_delay_ms, 1_000);
        assert_eq!(config.model.retry.overload_max_delay_ms, 10_000);
        assert!(!config.model.retry.no_progress_timeout_enabled);
        assert_eq!(
            config.model.retry.no_progress_timeout_retry_forever,
            Some(false)
        );
        assert_eq!(config.model.retry.max_no_progress_timeout_retries, Some(4));
        assert_eq!(
            config.model.retry.no_progress_timeout_initial_delay_ms,
            1_500
        );
        assert_eq!(config.model.retry.no_progress_timeout_max_delay_ms, 12_000);
        assert!(!config.model.retry.remote_catalog_rules_enabled);
        let rule = config
            .model
            .retry
            .rules
            .first()
            .expect("custom retry rule should parse");
        assert_eq!(rule.id, "unsupported-content-type");
        assert_eq!(
            rule.provider_plugin_id.as_deref(),
            Some("bcode.openai-compatible")
        );
        assert_eq!(rule.model_id_contains.as_deref(), Some("claude"));
        assert_eq!(rule.max_retries, Some(2));
        assert_eq!(rule.retry_forever, Some(false));
        assert_eq!(rule.initial_delay_ms, Some(500));
        assert_eq!(rule.max_delay_ms, Some(4_000));
        assert_eq!(rule.use_provider_retry_hint, Some(false));
        assert_eq!(rule.r#match.code.as_deref(), Some("http_400"));
        assert_eq!(
            rule.r#match.message_contains.as_deref(),
            Some("Unsupported content type")
        );
    }

    #[test]
    fn tui_markdown_capabilities_are_explicit_and_secure_by_default() {
        let defaults = BcodeConfig::default().tui.markdown;
        assert!(!defaults.network_images);
        assert!(defaults.mermaid);
        assert_eq!(defaults.html, TuiMarkdownHtmlMode::Render);

        let config: BcodeConfig = toml::from_str(
            r#"
[tui.markdown]
network_images = true
mermaid = false
html = "strip"
"#,
        )
        .expect("config should parse");
        assert!(config.tui.markdown.network_images);
        assert!(!config.tui.markdown.mermaid);
        assert_eq!(config.tui.markdown.html, TuiMarkdownHtmlMode::Strip);
        for mode in [
            TuiMarkdownHtmlMode::Render,
            TuiMarkdownHtmlMode::Strip,
            TuiMarkdownHtmlMode::Raw,
        ] {
            let parsed: BcodeConfig =
                toml::from_str(&format!("[tui.markdown]\nhtml = \"{}\"\n", mode.as_str()))
                    .expect("mode should parse");
            assert_eq!(parsed.tui.markdown.html, mode);
        }
        assert!(toml::from_str::<BcodeConfig>("[tui.markdown]\nhtml = \"pretty\"\n").is_err());
    }

    #[test]
    fn tui_mouse_config_loads_from_toml() {
        let config: BcodeConfig = toml::from_str(
            r#"
[tui.mouse]
selection_autoscroll = false
scroll_rows = 4
multi_click_ms = 300
multi_click_max_distance = 1
double_click_select = "word"
triple_click_select = "all"
"#,
        )
        .expect("config should parse");

        assert!(!config.tui.mouse.selection_autoscroll);
        assert_eq!(config.tui.mouse.scroll_rows, 4);
        assert_eq!(config.tui.mouse.multi_click_ms, 300);
        assert_eq!(config.tui.mouse.multi_click_max_distance, 1);
        assert_eq!(
            config.tui.mouse.double_click_select,
            super::TuiMouseClickSelection::Word
        );
        assert_eq!(
            config.tui.mouse.triple_click_select,
            super::TuiMouseClickSelection::All
        );
    }

    #[test]
    fn tui_theme_transition_curve_loads_from_toml() {
        let config: BcodeConfig = toml::from_str(
            r#"
[tui.theme]
name = "terminal-native-structured"
overlays = ["high-contrast-status"]
variant = "dark"
paths = ["themes/custom.toml"]
agent_accent = "theme_only"
accent_transition = "transition"
accent_transition_ms = 180
accent_transition_curve = "ease_in_out"
"#,
        )
        .expect("config should parse");

        assert_eq!(config.tui.theme.name, "terminal-native-structured");
        assert_eq!(config.tui.theme.overlays, ["high-contrast-status"]);
        assert_eq!(config.tui.theme.variant, TuiThemeVariant::Dark);
        assert_eq!(
            config.tui.theme.paths,
            [PathBuf::from("themes/custom.toml")]
        );
        assert_eq!(
            config.tui.theme.agent_accent,
            TuiAgentAccentPolicy::ThemeOnly
        );
        assert_eq!(config.tui.theme.accent_transition_ms, Some(180));
        assert_eq!(
            config.tui.theme.accent_transition_curve,
            TuiAccentTransitionCurve::EaseInOut
        );
        let rendered = super::config_to_toml(&config);
        let round_trip: BcodeConfig = toml::from_str(&rendered).expect("rendered config parses");
        assert_eq!(round_trip.tui.theme, config.tui.theme);
    }

    #[test]
    fn tui_theme_transition_curve_defaults_to_ease_out() {
        assert_eq!(
            BcodeConfig::default().tui.theme.accent_transition_curve,
            TuiAccentTransitionCurve::EaseOut
        );
    }

    #[test]
    fn theme_contrast_keys_parse_default_round_trip_and_reject_invalid_values() {
        let defaults = BcodeConfig::default();
        assert_eq!(
            defaults.tui.theme.contrast_preferences(),
            bcode_tui_theme_models::ContrastPreferences::default()
        );
        let parsed: BcodeConfig = toml::from_str(
            r#"
            [tui.theme]
            name = "solarized"
            contrast = 1.25
            minimum_contrast = 4.5
            contrast_parts = { ansi = false }

            vibrance = 0.4
            richness = 0.25
            background_tint = 0.5
            color_parts = { fills = false }

            [tui.theme.overrides.nord]
            contrast = 0.8
            minimum_contrast = "off"
            vibrance = -0.2
            background_tint = 1.5
            "#,
        )
        .expect("contrast keys parse");
        let preferences = parsed.tui.theme.contrast_preferences();
        assert_eq!(preferences.settings_for("solarized").factor.get(), 1.25);
        assert_eq!(
            preferences.settings_for("solarized").minimum.ratio(),
            Some(4.5)
        );
        assert!(!preferences.settings_for("solarized").parts.ansi);
        let solarized = preferences.settings_for("solarized");
        assert_eq!(solarized.vibrance.get(), 0.4);
        assert_eq!(solarized.richness.get(), 0.25);
        assert_eq!(solarized.background_tint.get(), 0.5);
        assert!(!solarized.color_parts.fills && solarized.color_parts.syntax);
        let nord = preferences.settings_for("nord");
        assert_eq!(nord.factor.get(), 0.8);
        assert_eq!(nord.minimum.ratio(), None);
        assert_eq!(nord.vibrance.get(), -0.2);
        assert_eq!(nord.richness.get(), 0.25);
        assert_eq!(nord.background_tint.get(), 1.5);

        let rendered = super::config_to_toml(&parsed);
        let round_trip: BcodeConfig = toml::from_str(&rendered).expect("rendered config parses");
        assert_eq!(round_trip.tui.theme, parsed.tui.theme, "{rendered}");

        for invalid in [
            "[tui.theme]\ncontrast = 0",
            "[tui.theme]\nminimum_contrast = 30",
            "[tui.theme]\ncontrast_parts = { borders = false }",
            "[tui.theme]\nvibrance = 1.5",
            "[tui.theme]\nvibrance = nan",
            "[tui.theme]\nrichness = -0.5",
            "[tui.theme]\nbackground_tint = 3",
            "[tui.theme]\ncolor_parts = { text = true }",
            "[tui.theme.overrides.nord]\nrichness = 2",
        ] {
            assert!(toml::from_str::<BcodeConfig>(invalid).is_err(), "{invalid}");
        }
        let error = toml::from_str::<BcodeConfig>("[tui.theme]\nvibrance = 1.5")
            .expect_err("out of range")
            .to_string();
        assert!(
            error.contains("vibrance must be a number from -1 to 1"),
            "{error}"
        );
    }

    #[test]
    fn saved_theme_contrast_updates_only_the_values_it_sets() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("tui.toml");
        let factor = bcode_tui_theme_models::ContrastFactor::new(1.3).expect("factor");
        let floor = bcode_tui_theme_models::MinimumContrast::new(4.5).expect("floor");
        super::update_tui_contrast_override_at(
            &path,
            "nord",
            &bcode_tui_theme_models::ContrastOverride {
                contrast: Some(factor),
                ..Default::default()
            },
        )
        .expect("save factor");
        super::update_tui_contrast_override_at(
            &path,
            "nord",
            &bcode_tui_theme_models::ContrastOverride {
                minimum_contrast: Some(floor),
                ..Default::default()
            },
        )
        .expect("save floor");
        let saved = super::load_tui_contrast_overrides_from(&path).expect("load");
        assert_eq!(saved["nord"].contrast, Some(factor));
        assert_eq!(saved["nord"].minimum_contrast, Some(floor));
        std::fs::write(&path, "[theme.overrides.nord]\ncontrast = 9\n").expect("write");
        assert!(super::load_tui_contrast_overrides_from(&path).is_err());
    }

    #[test]
    fn unset_accent_transition_duration_defers_to_theme_motion() {
        let defaults = BcodeConfig::default();
        assert_eq!(defaults.tui.theme.explicit_accent_transition_ms(), None);
        let rendered = super::config_to_toml(&defaults);
        let round_trip: BcodeConfig = toml::from_str(&rendered).expect("rendered config parses");
        assert_eq!(round_trip.tui.theme.explicit_accent_transition_ms(), None);

        let immediate = super::TuiThemeConfig {
            accent_transition: super::TuiAccentTransitionMode::Immediate,
            accent_transition_ms: Some(500),
            ..super::TuiThemeConfig::default()
        };
        assert_eq!(immediate.explicit_accent_transition_ms(), Some(0));
        let timed = super::TuiThemeConfig {
            accent_transition_ms: Some(500),
            ..super::TuiThemeConfig::default()
        };
        assert_eq!(timed.explicit_accent_transition_ms(), Some(500));
    }

    #[test]
    fn tui_mouse_scroll_rows_defaults_and_clamps_zero() {
        assert!(TuiMouseConfig::default().selection_autoscroll);
        assert_eq!(TuiMouseConfig::default().scroll_rows, 3);
        assert_eq!(TuiMouseConfig::default().effective_scroll_rows(), 3);
        assert_eq!(
            TuiMouseConfig {
                scroll_rows: 0,
                ..TuiMouseConfig::default()
            }
            .effective_scroll_rows(),
            1
        );
    }

    fn assert_default_core_plugins_enabled(plugin_selection: &PluginSelection) {
        assert!(
            plugin_selection
                .enabled
                .contains(TEST_CODE_REVIEW_PLUGIN_ID)
        );
        assert!(plugin_selection.enabled.contains(TEST_DOCUMENT_PLUGIN_ID));
        assert!(plugin_selection.enabled.contains(TEST_FILESYSTEM_PLUGIN_ID));
        assert!(plugin_selection.enabled.contains(TEST_GIT_PLUGIN_ID));
        assert!(plugin_selection.enabled.contains(TEST_SHELL_PLUGIN_ID));
        assert!(plugin_selection.enabled.contains(TEST_WEB_SEARCH_PLUGIN_ID));
        assert!(
            plugin_selection
                .enabled
                .contains(TEST_AGENT_PROFILE_PLUGIN_ID)
        );
        assert!(
            plugin_selection
                .enabled
                .contains(TEST_PI_SESSION_IMPORT_PLUGIN_ID)
        );
    }

    #[test]
    fn plugin_source_overrides_round_trip_without_changing_enablement() {
        let mut config = BcodeConfig::default();
        config.plugins.sources.insert(
            "example.dynamic".to_owned(),
            super::PluginSourceOverride::Dynamic {
                path: std::path::PathBuf::from("/plugins/example.dylib"),
            },
        );
        config.plugins.sources.insert(
            "example.bundled".to_owned(),
            super::PluginSourceOverride::Bundled,
        );
        config.plugins.disabled.insert("example.dynamic".to_owned());
        super::validate_config(&config).expect("absolute source is valid");
        let encoded = super::config_to_toml(&config);
        let decoded: BcodeConfig = toml::from_str(&encoded).expect("round trip config");
        assert_eq!(decoded.plugins, config.plugins);
        let selection = bcode_plugin_models::PluginSelection::from(&decoded.plugins);
        assert!(!selection.is_enabled("example.dynamic"));
    }

    #[test]
    fn plugin_source_overrides_reject_relative_and_ambiguous_sources() {
        let mut config = BcodeConfig::default();
        config.plugins.sources.insert(
            "example.dynamic".to_owned(),
            super::PluginSourceOverride::Dynamic {
                path: std::path::PathBuf::from("relative/example.dylib"),
            },
        );
        assert!(super::validate_config(&config).is_err());
        assert!(
            toml::from_str::<BcodeConfig>(
                r#"
[plugins.sources."example.dynamic"]
kind = "dynamic"
path = "/plugins/example.dylib"
fallback = "bundled"
"#
            )
            .is_err()
        );
        assert!(
            toml::from_str::<BcodeConfig>(
                r#"
[plugins.sources."example.dynamic"]
kind = "future-loader"
"#
            )
            .is_err()
        );
    }

    #[test]
    fn merges_plugin_selection_from_existing_files() {
        let _lock = ENV_LOCK.lock().unwrap();
        let root = unique_temp_dir();
        std::fs::create_dir_all(&root).expect("temp root should be created");
        let user = root.join("user.toml");
        let project = root.join("project.toml");
        std::fs::write(
            &user,
            r#"
[plugins]
enabled = ["example.a"]
disabled = ["example.b"]
"#,
        )
        .expect("user config should be written");
        std::fs::write(
            &project,
            r#"
[plugins]
enabled = ["example.c"]
disabled = ["example.d"]

[agent.build.tools]
"example.tool" = true

[agent.build.permission]
external_directory = "ask"
command = { "cargo *" = "allow", "git push *" = "deny" }
read = { "**" = "allow" }
write = { "target/**" = "allow" }
edit = { "src/**" = "ask" }

[tui.keybindings.chat]
"ctrl+x" = "app.exit"

[tui.keybindings.permission]
"y" = "app.permission.approve"
"escape" = "tui.select.cancel"

[tui.keybindings]
"app.exit" = ["ctrl+d"]
"app.permission.approve" = []
"#,
        )
        .expect("project config should be written");

        let config = load_config_from_paths(&[user, project]).expect("config should load");
        assert!(!config.plugins.enabled.contains("example.a"));
        assert!(config.plugins.enabled.contains("example.c"));
        assert!(!config.plugins.disabled.contains("example.b"));
        assert!(config.plugins.disabled.contains("example.d"));

        let build = config
            .agent
            .get("build")
            .expect("build agent config should be loaded");
        assert_eq!(
            build.tools.get("example.tool").copied(),
            Some(true),
            "build agent should enable example.tool"
        );
        assert_eq!(
            build.permission.external_directory,
            bcode_agent_policy_models::Action::Ask
        );
        assert_eq!(
            build.permission.command.get("cargo *").copied(),
            Some(bcode_agent_policy_models::Action::Allow)
        );
        assert_eq!(
            build.permission.command.get("git push *").copied(),
            Some(bcode_agent_policy_models::Action::Deny)
        );
        assert_eq!(
            build.permission.read.get("**").copied(),
            Some(bcode_agent_policy_models::Action::Allow)
        );
        assert_eq!(
            build.permission.write.get("target/**").copied(),
            Some(bcode_agent_policy_models::Action::Allow)
        );
        assert_eq!(
            build.permission.edit.get("src/**").copied(),
            Some(bcode_agent_policy_models::Action::Ask)
        );
        assert_eq!(
            config.tui.keybindings.chat.get("ctrl+x"),
            Some(&"app.exit".to_string())
        );
        assert_eq!(
            config.tui.keybindings.permission.get("y"),
            Some(&"app.permission.approve".to_string())
        );
        assert_eq!(
            config.tui.keybindings.legacy_actions.get("app.exit"),
            Some(&vec!["ctrl+d".to_string()])
        );
        assert_eq!(
            config
                .tui
                .keybindings
                .legacy_actions
                .get("app.permission.approve"),
            Some(&Vec::new())
        );

        std::fs::remove_dir_all(root).expect("temp root should clean up");
    }

    #[test]
    fn plugin_default_none_only_enables_explicit_and_provider_plugins() {
        let config: BcodeConfig = toml::from_str(
            r#"
[plugins]
default = "none"
enabled = ["bcode.filesystem"]
"#,
        )
        .expect("config parses");
        let selection = plugin_selection_with_default_plugin_ids(
            &config,
            ["bcode.default-agents", "bcode.vim-edit"],
        );

        assert_eq!(selection.mode, PluginSelectionMode::Explicit);
        assert!(selection.enabled.contains("bcode.filesystem"));
        assert!(!selection.enabled.contains("bcode.default-agents"));
        assert!(!selection.enabled.contains("bcode.vim-edit"));
        assert!(selection.enabled.contains("bcode.openai-compatible"));
    }

    #[test]
    fn plugin_default_bundled_enables_only_supplied_defaults_and_explicit_plugins() {
        let config: BcodeConfig = toml::from_str(
            r#"
[plugins]
enabled = ["bcode.vim-edit"]
"#,
        )
        .expect("config parses");
        let selection = plugin_selection_with_default_plugin_ids(&config, ["bcode.default-agents"]);

        assert_eq!(selection.mode, PluginSelectionMode::Explicit);
        assert!(selection.is_enabled("bcode.default-agents"));
        assert!(selection.is_enabled("bcode.vim-edit"));
        assert!(!selection.is_enabled("bcode.other-available"));
    }

    #[test]
    fn plugin_default_bundled_respects_explicit_disable() {
        let config: BcodeConfig = toml::from_str(
            r#"
[plugins]
disabled = ["bcode.vim-edit"]
"#,
        )
        .expect("config parses");
        let selection = plugin_selection_with_default_plugin_ids(
            &config,
            ["bcode.default-agents", "bcode.vim-edit"],
        );

        assert_eq!(selection.mode, PluginSelectionMode::Explicit);
        assert!(selection.is_enabled("bcode.default-agents"));
        assert!(!selection.is_enabled("bcode.vim-edit"));
    }

    #[test]
    fn plugin_default_all_enables_available_plugins() {
        let config: BcodeConfig = toml::from_str(
            r#"
[plugins]
default = "all"
"#,
        )
        .expect("config parses");
        let selection = plugin_selection_with_default_plugin_ids(&config, ["bcode.default-agents"]);

        assert_eq!(selection.mode, PluginSelectionMode::All);
        assert!(selection.is_enabled("bcode.vim-edit"));
        assert!(selection.is_enabled("bcode.any-discovered-plugin"));
    }

    #[test]
    fn plugin_default_all_enables_discovered_unless_disabled() {
        let config: BcodeConfig = toml::from_str(
            r#"
[plugins]
default = "all"
disabled = ["bcode.vim-edit"]
"#,
        )
        .expect("config parses");
        let selection = plugin_selection_with_default_plugin_ids(&config, ["bcode.default-agents"]);

        assert_eq!(selection.mode, PluginSelectionMode::All);
        assert!(selection.is_enabled("bcode.any-discovered-plugin"));
        assert!(!selection.is_enabled("bcode.vim-edit"));
    }

    #[test]
    fn tool_config_parses_default_enabled_and_disabled() {
        let config: BcodeConfig = toml::from_str(
            r#"
[tools]
default = "none"
enabled = ["filesystem.read", "vim_edit.preview"]
disabled = ["shell.run"]
"#,
        )
        .expect("config parses");

        assert_eq!(config.tools.default, super::ToolDefaultMode::None);
        assert!(config.tools.enabled.contains("filesystem.read"));
        assert!(config.tools.enabled.contains("vim_edit.preview"));
        assert!(config.tools.disabled.contains("shell.run"));
    }

    #[test]
    fn config_to_toml_preserves_auth_profile_ownership() {
        let mut config = BcodeConfig::default();
        config.auth.profiles.insert(
            "openai".to_owned(),
            super::AuthProfileConfig {
                backend: "sshenv".to_owned(),
                provider_id: Some("openai".to_owned()),
                owner_plugin_id: Some("bcode.openai-compatible".to_owned()),
                scheme: Some("api_key".to_owned()),
                map: BTreeMap::new(),
                settings: BTreeMap::new(),
            },
        );
        let rendered = super::config_to_toml(&config);
        let decoded: BcodeConfig = toml::from_str(&rendered).expect("rendered config parses");
        assert_eq!(
            decoded.auth.profiles["openai"],
            config.auth.profiles["openai"]
        );
        assert!(rendered.contains("provider_id = \"openai\""), "{rendered}");
        assert!(
            rendered.contains("owner_plugin_id = \"bcode.openai-compatible\""),
            "{rendered}"
        );
    }

    #[test]
    fn config_to_toml_writes_plugin_and_tool_selection_modes() {
        let config: BcodeConfig = toml::from_str(
            r#"
[plugins]
default = "none"
enabled = ["bcode.vim-edit"]

[tools]
default = "none"
enabled = ["vim_edit.preview"]
disabled = ["vim_edit.apply"]
"#,
        )
        .expect("config parses");
        let rendered = super::config_to_toml(&config);

        assert!(rendered.contains("[plugins]"), "{rendered}");
        assert!(rendered.contains("default = \"none\""), "{rendered}");
        assert!(
            rendered.contains("enabled = [\"bcode.vim-edit\"]"),
            "{rendered}"
        );
        assert!(rendered.contains("[tools]"), "{rendered}");
        assert!(
            rendered.contains("enabled = [\"vim_edit.preview\"]"),
            "{rendered}"
        );
        assert!(
            rendered.contains("disabled = [\"vim_edit.apply\"]"),
            "{rendered}"
        );
    }

    #[test]
    fn config_to_toml_writes_repository_invariant_prompt_settings() {
        let mut config = BcodeConfig::default();
        config.system_prompt.repository_instructions_max_chars = std::num::NonZeroUsize::new(6_000);
        config.system_prompt.repository_invariants_max_chars = std::num::NonZeroUsize::new(8_000);
        config.system_prompt.git_status_max_chars = std::num::NonZeroUsize::new(12_000).unwrap();
        config.system_prompt.sections.current_datetime = false;
        config.system_prompt.sections.execution_environment = false;
        config.system_prompt.sections.hosting_environment = false;
        config.system_prompt.sections.locale = false;
        config.system_prompt.sections.git_revision = false;
        config.system_prompt.sections.runtime_mode = false;
        config.system_prompt.sections.toolchain_context = true;
        config.system_prompt.sections.worktree_context = false;
        config.system_prompt.sections.config_profile = false;
        config.system_prompt.sections.repository_invariants = false;
        config.system_prompt.user_instructions_max_chars = std::num::NonZeroUsize::new(3_000);
        config.system_prompt.sections.user_instructions = false;
        config.skills.max_skill_file_bytes = std::num::NonZeroU64::new(512_000).unwrap();
        config.skills.preview_max_chars = std::num::NonZeroUsize::new(4_000).unwrap();
        config.model.tool_output.fallback_argument_chars =
            std::num::NonZeroUsize::new(9_000).unwrap();

        let rendered = super::config_to_toml(&config);

        assert!(
            rendered.contains("repository_instructions_max_chars = 6000"),
            "{rendered}"
        );
        assert!(
            rendered.contains("repository_invariants_max_chars = 8000"),
            "{rendered}"
        );
        assert!(
            rendered.contains("git_status_max_chars = 12000"),
            "{rendered}"
        );
        assert!(
            rendered.contains("max_skill_file_bytes = 512000"),
            "{rendered}"
        );
        assert!(rendered.contains("preview_max_chars = 4000"), "{rendered}");
        assert!(
            rendered.contains("fallback_argument_chars = 9000"),
            "{rendered}"
        );
        assert!(
            rendered.contains("repository_invariants = false"),
            "{rendered}"
        );
        assert!(rendered.contains("current_datetime = false"), "{rendered}");
        assert!(
            rendered.contains("execution_environment = false"),
            "{rendered}"
        );
        assert!(
            rendered.contains("hosting_environment = false"),
            "{rendered}"
        );
        assert!(rendered.contains("locale = false"), "{rendered}");
        assert!(rendered.contains("git_revision = false"), "{rendered}");
        assert!(rendered.contains("runtime_mode = false"), "{rendered}");
        assert!(rendered.contains("toolchain_context = true"), "{rendered}");
        assert!(rendered.contains("worktree_context = false"), "{rendered}");
        assert!(rendered.contains("config_profile = false"), "{rendered}");

        let parsed: BcodeConfig = toml::from_str(&rendered).expect("rendered config parses");
        assert_eq!(
            parsed.system_prompt.repository_instructions_max_chars,
            std::num::NonZeroUsize::new(6_000)
        );
        assert_eq!(
            parsed.system_prompt.repository_invariants_max_chars,
            std::num::NonZeroUsize::new(8_000)
        );
        assert_eq!(parsed.system_prompt.git_status_max_chars.get(), 12_000);
        assert_eq!(parsed.skills.max_skill_file_bytes.get(), 512_000);
        assert_eq!(parsed.skills.preview_max_chars.get(), 4_000);
        assert_eq!(
            parsed.model.tool_output.fallback_argument_chars.get(),
            9_000
        );
        assert!(!parsed.system_prompt.sections.repository_invariants);
        assert!(!parsed.system_prompt.sections.current_datetime);
        assert!(!parsed.system_prompt.sections.execution_environment);
        assert!(!parsed.system_prompt.sections.hosting_environment);
        assert!(!parsed.system_prompt.sections.locale);
        assert!(!parsed.system_prompt.sections.git_revision);
        assert!(!parsed.system_prompt.sections.runtime_mode);
        assert!(parsed.system_prompt.sections.toolchain_context);
        assert!(!parsed.system_prompt.sections.worktree_context);
        assert!(!parsed.system_prompt.sections.config_profile);
        assert_eq!(
            parsed.system_prompt.user_instructions_max_chars,
            std::num::NonZeroUsize::new(3_000)
        );
        assert!(!parsed.system_prompt.sections.user_instructions);
    }

    #[test]
    fn current_datetime_prompt_section_defaults_to_enabled_when_omitted() {
        let default = BcodeConfig::default();
        assert!(default.system_prompt.sections.current_datetime);
        assert!(default.system_prompt.sections.execution_environment);
        assert!(default.system_prompt.sections.hosting_environment);
        assert!(default.system_prompt.sections.locale);
        assert!(default.system_prompt.sections.git_revision);
        assert!(default.system_prompt.sections.runtime_mode);
        assert!(!default.system_prompt.sections.toolchain_context);
        assert!(default.system_prompt.sections.worktree_context);
        assert!(default.system_prompt.sections.config_profile);

        let parsed: BcodeConfig = toml::from_str("[system_prompt.sections]\n").expect("config");
        assert!(parsed.system_prompt.sections.current_datetime);
        assert!(parsed.system_prompt.sections.execution_environment);
        assert!(parsed.system_prompt.sections.hosting_environment);
        assert!(parsed.system_prompt.sections.locale);
        assert!(parsed.system_prompt.sections.git_revision);
        assert!(parsed.system_prompt.sections.runtime_mode);
        assert!(!parsed.system_prompt.sections.toolchain_context);
        assert!(parsed.system_prompt.sections.worktree_context);
        assert!(parsed.system_prompt.sections.config_profile);
    }

    #[test]
    fn resolves_named_model_profile_without_active_profile_environment() {
        let config: BcodeConfig = toml::from_str(
            r#"
[model.profiles.fast]
provider_plugin_id = "bcode.fast"
model_id = "fast-model"
auth_profile = "fast-auth"
"#,
        )
        .expect("profile config");

        let selection = config.resolved_model_profile("fast").expect("selection");
        assert_eq!(selection.provider_plugin_id.as_deref(), Some("bcode.fast"));
        assert_eq!(selection.model_id.as_deref(), Some("fast-model"));
        assert_eq!(selection.auth_profile.as_deref(), Some("fast-auth"));
        assert_eq!(selection.model_profile.as_deref(), Some("fast"));
        assert!(config.resolved_model_profile("missing").is_none());
    }

    #[test]
    fn invariant_guidance_defaults_to_enabled_full_mode() {
        let config = InvariantsConfig::default();
        assert!(config.enabled);
        assert_eq!(config.mode, InvariantGuidanceMode::Full);
        assert_eq!(config.max_selected.get(), 6);
        assert!(config.selector.initial_timeout_ms.is_none());
        assert!(config.selector.background_timeout_ms.is_none());
        assert!(!config.selector.cancel_on_timeout);
        assert!(!config.selector.cancel_stale);
    }

    #[test]
    fn invariant_kill_switch_serializes_without_selector_settings() {
        let mut config = BcodeConfig::default();
        config.invariants.enabled = false;
        let rendered = super::config_to_toml(&config);
        assert!(
            rendered.contains("[invariants]\nenabled = false"),
            "{rendered}"
        );
        assert!(!rendered.contains("[invariants.selector]"), "{rendered}");
    }

    #[test]
    fn invariant_guidance_config_round_trips() {
        let config: BcodeConfig = toml::from_str(
            r#"
[invariants]
enabled = true
mode = "relevant"
max_selected = 4
include_task_summary = false

[invariants.selector]
model_profile = "fast"
initial_timeout_ms = 2000
background_timeout_ms = 10000
cancel_on_timeout = true
cancel_stale = true
wait_for_background_on_next_prompt = true
on_timeout = "deterministic"
"#,
        )
        .expect("invariant config parses");
        let rendered = super::config_to_toml(&config);
        assert!(rendered.contains("[invariants]"), "{rendered}");
        assert!(rendered.contains("mode = \"relevant\""), "{rendered}");
        assert!(rendered.contains("[invariants.selector]"), "{rendered}");
        let parsed: BcodeConfig = toml::from_str(&rendered).expect("rendered config parses");
        assert_eq!(parsed.invariants.mode, InvariantGuidanceMode::Relevant);
        assert_eq!(parsed.invariants.max_selected.get(), 4);
        assert_eq!(
            parsed.invariants.selector.model_profile.as_deref(),
            Some("fast")
        );
        assert!(parsed.invariants.selector.cancel_on_timeout);
        assert!(parsed.invariants.selector.cancel_stale);
        assert!(
            parsed
                .invariants
                .selector
                .wait_for_background_on_next_prompt
        );
        assert_eq!(
            parsed.invariants.selector.on_timeout,
            InvariantSelectorTimeoutPolicy::Deterministic
        );
    }

    #[test]
    fn zero_optional_prompt_limits_are_rejected() {
        assert!(
            toml::from_str::<BcodeConfig>(
                "[system_prompt]\nrepository_instructions_max_chars = 0\n"
            )
            .is_err()
        );
        assert!(toml::from_str::<BcodeConfig>("[skills]\nmax_context_bytes = 0\n").is_err());
        assert!(toml::from_str::<BcodeConfig>("[skills.prompt]\nmax_bytes = 0\n").is_err());
        assert!(
            toml::from_str::<BcodeConfig>("[system_prompt]\ngit_status_max_chars = 0\n").is_err()
        );
        assert!(toml::from_str::<BcodeConfig>("[skills]\nmax_skill_file_bytes = 0\n").is_err());
        assert!(toml::from_str::<BcodeConfig>("[skills]\npreview_max_chars = 0\n").is_err());
        assert!(
            toml::from_str::<BcodeConfig>("[model.tool_output]\nfallback_argument_chars = 0\n")
                .is_err()
        );
    }

    #[test]
    fn config_to_toml_writes_client_request_timeout() {
        let mut config = BcodeConfig::default();
        config.client.request_timeout_secs = 60;

        let rendered = super::config_to_toml(&config);

        assert!(rendered.contains("[client]"), "{rendered}");
        assert!(rendered.contains("request_timeout_secs = 60"), "{rendered}");
    }

    #[test]
    fn state_config_round_trips_and_is_documented() {
        let mut config = BcodeConfig::default();
        config.state.root = Some(PathBuf::from("/volumes/big/bcode-state"));
        config.state.sessions_root = Some(PathBuf::from("/volumes/big/bcode-sessions"));
        config.state.default_profile = Some("big".to_owned());
        config.state.readable_profiles = vec!["big".to_owned(), "local".to_owned()];
        config.state.profile.insert(
            "big".to_owned(),
            super::StateProfileConfig {
                root: Some(PathBuf::from("/volumes/big/bcode-state")),
                sessions_root: None,
            },
        );

        let rendered = super::config_to_toml(&config);
        let decoded: BcodeConfig = toml::from_str(&rendered).expect("decode rendered config");

        assert_eq!(decoded.state, config.state, "{rendered}");
        assert!(rendered.contains("[state]"), "{rendered}");
        assert!(rendered.contains("[state.profile.big]"), "{rendered}");
        assert!(
            rendered.contains("readable_profiles = [\"big\", \"local\"]"),
            "{rendered}"
        );
        assert!(
            BcodeConfig::field_docs()
                .iter()
                .any(|field| field.toml_key == "state"),
            "state section must be documented"
        );
    }

    fn state_environment(root: &std::path::Path) -> ConfigEnvironmentSnapshot {
        let mut environment = ConfigEnvironmentSnapshot::isolated(root);
        environment.set_var("HOME", root.join("home").into_os_string());
        environment
    }

    #[test]
    fn cli_root_outranks_env_and_config_selection() {
        let temp = tempfile::tempdir().expect("temporary directory");
        let cli_root = temp.path().join("cli");
        let env_root = temp.path().join("env");
        let config_root = temp.path().join("config-root");
        std::fs::create_dir_all(&cli_root).expect("cli root");
        std::fs::create_dir_all(&env_root).expect("env root");
        std::fs::create_dir_all(&config_root).expect("config root");

        let mut environment = state_environment(temp.path());
        environment.set_var(super::BCODE_STATE_DIR_ENV, env_root.as_os_str());
        let config = super::StateConfig {
            root: Some(config_root),
            ..super::StateConfig::default()
        };
        let selection = super::StateLocationSelection {
            root: Some(cli_root.clone()),
            profile: None,
        };

        let resolved =
            super::resolve_state_location_set_with_environment(&config, &selection, &environment)
                .expect("cli selection resolves");

        assert_eq!(
            resolved.primary().root(),
            std::fs::canonicalize(&cli_root)
                .expect("canonical cli root")
                .as_path()
        );
        assert_eq!(
            resolved.primary().provenance(),
            super::StateLocationProvenance::Cli
        );
        assert_eq!(
            resolved.primary().sessions_root(),
            std::fs::canonicalize(&cli_root)
                .expect("canonical cli root")
                .join("sessions")
        );
    }

    #[test]
    fn env_state_dir_outranks_config_root() {
        let temp = tempfile::tempdir().expect("temporary directory");
        let env_root = temp.path().join("env");
        let config_root = temp.path().join("config-root");
        std::fs::create_dir_all(&env_root).expect("env root");
        std::fs::create_dir_all(&config_root).expect("config root");

        let mut environment = state_environment(temp.path());
        environment.set_var(super::BCODE_STATE_DIR_ENV, env_root.as_os_str());
        let config = super::StateConfig {
            root: Some(config_root),
            ..super::StateConfig::default()
        };

        let resolved = super::resolve_state_location_set_with_environment(
            &config,
            &super::StateLocationSelection::default(),
            &environment,
        )
        .expect("env selection resolves");

        assert_eq!(
            resolved.primary().root(),
            std::fs::canonicalize(&env_root)
                .expect("canonical env root")
                .as_path()
        );
        assert_eq!(
            resolved.primary().provenance(),
            super::StateLocationProvenance::Env
        );
    }

    #[test]
    fn session_store_env_overrides_sessions_root() {
        let temp = tempfile::tempdir().expect("temporary directory");
        let root = temp.path().join("state");
        let sessions = temp.path().join("external-sessions");
        std::fs::create_dir_all(&root).expect("state root");
        std::fs::create_dir_all(&sessions).expect("sessions root");

        let mut environment = state_environment(temp.path());
        environment.set_var(super::BCODE_STATE_DIR_ENV, root.as_os_str());
        environment.set_var(super::BCODE_SESSION_STORE_DIR_ENV, sessions.clone());

        let resolved = super::resolve_state_location_set_with_environment(
            &super::StateConfig::default(),
            &super::StateLocationSelection::default(),
            &environment,
        )
        .expect("resolution succeeds");

        assert_eq!(
            resolved.primary().sessions_root(),
            std::fs::canonicalize(&sessions)
                .expect("canonical sessions root")
                .as_path()
        );
        assert_eq!(
            super::default_session_store_dir_with_environment(&environment),
            sessions
        );
    }

    #[test]
    fn named_profile_selection_resolves_declared_root() {
        let temp = tempfile::tempdir().expect("temporary directory");
        let big_root = temp.path().join("big");
        std::fs::create_dir_all(&big_root).expect("profile root");

        let environment = state_environment(temp.path());
        let mut config = super::StateConfig::default();
        config.profile.insert(
            "big".to_owned(),
            super::StateProfileConfig {
                root: Some(big_root.clone()),
                sessions_root: None,
            },
        );
        let selection = super::StateLocationSelection {
            root: None,
            profile: Some("big".to_owned()),
        };

        let resolved =
            super::resolve_state_location_set_with_environment(&config, &selection, &environment)
                .expect("profile resolves");

        assert_eq!(resolved.primary().profile(), Some("big"));
        assert_eq!(
            resolved.primary().root(),
            std::fs::canonicalize(&big_root)
                .expect("canonical profile root")
                .as_path()
        );
    }

    #[test]
    fn readable_profiles_aggregate_without_duplicating_primary() {
        let temp = tempfile::tempdir().expect("temporary directory");
        let primary_root = temp.path().join("primary");
        let other_root = temp.path().join("other");
        std::fs::create_dir_all(&primary_root).expect("primary root");
        std::fs::create_dir_all(&other_root).expect("other root");

        let environment = state_environment(temp.path());
        let mut config = super::StateConfig {
            default_profile: Some("primary".to_owned()),
            readable_profiles: vec!["primary".to_owned(), "other".to_owned()],
            ..super::StateConfig::default()
        };
        config.profile.insert(
            "primary".to_owned(),
            super::StateProfileConfig {
                root: Some(primary_root),
                sessions_root: None,
            },
        );
        config.profile.insert(
            "other".to_owned(),
            super::StateProfileConfig {
                root: Some(other_root),
                sessions_root: None,
            },
        );

        let resolved = super::resolve_state_location_set_with_environment(
            &config,
            &super::StateLocationSelection::default(),
            &environment,
        )
        .expect("aggregate resolves");

        assert_eq!(resolved.readable().len(), 2);
        assert_eq!(resolved.readable()[0].id(), resolved.primary().id());
        assert_ne!(resolved.readable()[1].id(), resolved.primary().id());
    }

    #[test]
    fn runtime_scope_identity_separates_state_roots_and_config_directories() {
        let temp = tempfile::tempdir().expect("temporary directory");
        let state_a = temp.path().join("state-a");
        let state_b = temp.path().join("state-b");
        let config_a = temp.path().join("config-a");
        let config_b = temp.path().join("config-b");
        for path in [&state_a, &state_b, &config_a, &config_b] {
            std::fs::create_dir_all(path).expect("scope directory");
        }

        let baseline = super::runtime_scope_id(&state_a, &config_a);

        assert_eq!(
            baseline,
            super::runtime_scope_id(&state_a, &config_a),
            "identity must be deterministic for one scope"
        );
        assert_ne!(
            baseline,
            super::runtime_scope_id(&state_b, &config_a),
            "a different state root must produce a different daemon scope"
        );
        assert_ne!(
            baseline,
            super::runtime_scope_id(&state_a, &config_b),
            "a different config directory must produce a different daemon scope, \
             because config selects plugins and permission policy"
        );
        assert_ne!(
            super::runtime_scope_id(&state_a, &config_b),
            super::runtime_scope_id(&state_b, &config_a),
            "the two scope dimensions must not collide with each other"
        );
    }

    #[test]
    fn runtime_scope_identity_is_stable_across_equivalent_paths() {
        let temp = tempfile::tempdir().expect("temporary directory");
        let state = temp.path().join("state");
        let config = temp.path().join("config");
        std::fs::create_dir_all(&state).expect("state root");
        std::fs::create_dir_all(&config).expect("config dir");

        let direct = super::runtime_scope_id(&state, &config);
        let indirect = super::runtime_scope_id(&temp.path().join("state").join("."), &config);

        assert_eq!(
            direct, indirect,
            "two clients naming the same directory must agree on the scope identity"
        );
    }

    #[cfg(unix)]
    #[test]
    fn runtime_scope_identity_survives_the_creation_of_its_directories() {
        let temp = tempfile::tempdir().expect("temporary directory");
        std::fs::create_dir(temp.path().join("home")).expect("home");
        let home = temp.path().join("linked");
        std::os::unix::fs::symlink(temp.path().join("home"), &home).expect("link");
        let state = home.join("state").join("bcode");
        let config = home.join("config").join("bcode");

        let before = super::runtime_scope_id(&state, &config);
        std::fs::create_dir_all(&state).expect("state root");
        std::fs::create_dir_all(&config).expect("config dir");

        assert_eq!(before, super::runtime_scope_id(&state, &config));
    }

    #[test]
    fn runtime_scope_identity_is_infallible_for_absent_paths() {
        let temp = tempfile::tempdir().expect("temporary directory");
        let absent_state = temp.path().join("unmounted").join("state");
        let absent_config = temp.path().join("unmounted").join("config");

        // Identity derivation sits on routing paths and must not fail; validation of a
        // usable location is owned by resolve_state_location_set instead.
        let first = super::runtime_scope_id(&absent_state, &absent_config);
        let second = super::runtime_scope_id(&absent_state, &absent_config);

        assert_eq!(first, second);
        assert_eq!(first.len(), 32);
        assert!(
            !absent_state.exists(),
            "identity must not create directories"
        );
    }

    #[test]
    fn explicit_location_preserves_default_session_root() {
        const CHILD: &str = "BCODE_TEST_EXPLICIT_SESSION_ROOT_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let status = std::process::Command::new(std::env::current_exe().expect("test binary"))
                .args([
                    "--exact",
                    "tests::explicit_location_preserves_default_session_root",
                ])
                .env(CHILD, "1")
                .status()
                .expect("isolated test process");
            assert!(status.success());
            return;
        }
        let temp = tempfile::tempdir().expect("temporary directory");
        let mut environment = state_environment(temp.path());
        let locations = super::resolve_state_location_set_with_environment(
            &super::StateConfig::default(),
            &super::StateLocationSelection {
                root: Some(temp.path().join("selected")),
                profile: None,
            },
            &environment,
        )
        .expect("resolved location");
        let selected = locations.primary().sessions_root().to_path_buf();
        environment.set_var(
            super::BCODE_SESSION_STORE_DIR_ENV,
            temp.path().join("foreign"),
        );
        let guard = super::push_process_state_location(locations.primary());
        assert_eq!(
            super::default_session_store_dir_with_environment(&environment),
            selected
        );
        drop(guard);
        assert_eq!(
            super::default_session_store_dir_with_environment(&environment),
            temp.path().join("foreign")
        );
    }

    #[test]
    fn location_identity_derives_only_from_canonical_root() {
        let temp = tempfile::tempdir().expect("temporary directory");
        let root = temp.path().join("shared");
        std::fs::create_dir_all(&root).expect("shared root");
        let canonical = std::fs::canonicalize(&root).expect("canonical root");

        let environment = state_environment(temp.path());
        let via_cli = super::resolve_state_location_set_with_environment(
            &super::StateConfig::default(),
            &super::StateLocationSelection {
                root: Some(root.clone()),
                profile: None,
            },
            &environment,
        )
        .expect("cli resolves");

        let mut env_environment = state_environment(temp.path());
        env_environment.set_var(super::BCODE_STATE_DIR_ENV, root);
        let via_env = super::resolve_state_location_set_with_environment(
            &super::StateConfig::default(),
            &super::StateLocationSelection::default(),
            &env_environment,
        )
        .expect("env resolves");

        assert_eq!(via_cli.primary().id(), via_env.primary().id());
        assert_eq!(
            via_cli.primary().id(),
            &super::StateLocationId::from_canonical_root(&canonical)
        );
        assert_ne!(
            via_cli.primary().provenance(),
            via_env.primary().provenance()
        );
    }

    #[test]
    fn relative_root_is_rejected_without_fallback() {
        let temp = tempfile::tempdir().expect("temporary directory");
        let environment = state_environment(temp.path());

        let error = super::resolve_state_location_set_with_environment(
            &super::StateConfig::default(),
            &super::StateLocationSelection {
                root: Some(PathBuf::from("relative/state")),
                profile: None,
            },
            &environment,
        )
        .expect_err("relative root must be rejected");

        assert!(
            matches!(error, super::StateLocationError::NotAbsolute { .. }),
            "{error}"
        );
    }

    #[test]
    fn unknown_profile_is_rejected_without_fallback() {
        let temp = tempfile::tempdir().expect("temporary directory");
        let environment = state_environment(temp.path());

        let error = super::resolve_state_location_set_with_environment(
            &super::StateConfig::default(),
            &super::StateLocationSelection {
                root: None,
                profile: Some("missing".to_owned()),
            },
            &environment,
        )
        .expect_err("unknown profile must be rejected");

        assert!(
            matches!(error, super::StateLocationError::UnknownProfile { .. }),
            "{error}"
        );
    }

    #[test]
    fn file_at_state_root_is_rejected_as_not_a_directory() {
        let temp = tempfile::tempdir().expect("temporary directory");
        let file = temp.path().join("not-a-dir");
        std::fs::write(&file, b"content").expect("write file");
        let environment = state_environment(temp.path());

        let error = super::resolve_state_location_set_with_environment(
            &super::StateConfig::default(),
            &super::StateLocationSelection {
                root: Some(file),
                profile: None,
            },
            &environment,
        )
        .expect_err("file root must be rejected");

        assert!(
            matches!(
                error,
                super::StateLocationError::Unavailable { .. }
                    | super::StateLocationError::NotADirectory { .. }
            ),
            "{error}"
        );
    }

    #[test]
    fn declared_profile_without_root_is_rejected() {
        let temp = tempfile::tempdir().expect("temporary directory");
        let environment = state_environment(temp.path());
        let mut config = super::StateConfig::default();
        config
            .profile
            .insert("empty".to_owned(), super::StateProfileConfig::default());

        let error = super::resolve_state_location_set_with_environment(
            &config,
            &super::StateLocationSelection {
                root: None,
                profile: Some("empty".to_owned()),
            },
            &environment,
        )
        .expect_err("profile without root must be rejected");

        assert!(
            matches!(error, super::StateLocationError::ProfileMissingRoot { .. }),
            "{error}"
        );
    }

    #[test]
    fn resolves_active_model_profile() {
        let _guard = ENV_LOCK.lock().expect("env lock should not be poisoned");
        let previous_env = clear_provider_env();
        let config: BcodeConfig = toml::from_str(
            r#"
[model]
profile = "bedrock-work"

[model.profiles.bedrock-work]
provider_plugin_id = "bcode.bedrock"
model_id = "anthropic.claude-3-5-sonnet-20241022-v2:0"
auth_profile = "aws-work"

[model.profiles.bedrock-work.settings]
region = "us-east-1"

[auth.profiles.aws-work]
backend = "aws_default_chain"

[auth.profiles.aws-work.settings]
profile = "work"
"#,
        )
        .expect("profile config should parse");

        let selection = config.resolved_model_selection();
        assert_eq!(
            selection.provider_plugin_id,
            Some("bcode.bedrock".to_string())
        );
        assert_eq!(
            selection.model_id,
            Some("anthropic.claude-3-5-sonnet-20241022-v2:0".to_string())
        );
        assert_eq!(selection.auth_profile, Some("aws-work".to_string()));
        assert_eq!(
            selection.settings.get("region"),
            Some(&"us-east-1".to_string())
        );

        restore_provider_env(previous_env);
    }

    #[test]
    fn resolves_top_level_model_auth_and_settings_without_a_profile() {
        // Regression: a single-provider config that attaches auth directly to `[model]` must
        // resolve that auth. These keys were previously silently dropped, so the provider ran
        // with no credentials while `[auth.profiles.*]` looked correctly configured.
        let _guard = ENV_LOCK.lock().expect("env lock should not be poisoned");
        let previous_env = clear_provider_env();
        let config: BcodeConfig = toml::from_str(
            r#"
[model]
provider_plugin_id = "bcode.openai-compatible"
model_id = "gpt-5.6-sol"
auth_profile = "openai"
auth_pool = "openai"

[model.settings]
dialect = "chatgpt_codex"

[auth.profiles.openai]
backend = "sshenv"
scheme = "chatgpt"
"#,
        )
        .expect("top-level model auth config should parse");

        let selection = config.resolved_model_selection();
        assert_eq!(selection.auth_profile.as_deref(), Some("openai"));
        assert_eq!(selection.auth_pool.as_deref(), Some("openai"));
        assert_eq!(
            selection.settings.get("dialect").map(String::as_str),
            Some("chatgpt_codex")
        );

        restore_provider_env(previous_env);
    }

    #[test]
    fn active_model_profile_overrides_top_level_model_auth_and_merges_settings() {
        let _guard = ENV_LOCK.lock().expect("env lock should not be poisoned");
        let previous_env = clear_provider_env();
        let config: BcodeConfig = toml::from_str(
            r#"
[model]
profile = "work"
auth_profile = "personal"
auth_pool = "personal-pool"

[model.settings]
dialect = "responses_api"
request_timeout_secs = "30"

[model.profiles.work]
provider_plugin_id = "bcode.openai-compatible"
auth_profile = "work"

[model.profiles.work.settings]
dialect = "chatgpt_codex"
"#,
        )
        .expect("layered model auth config should parse");

        let selection = config.resolved_model_selection();
        assert_eq!(selection.auth_profile.as_deref(), Some("work"));
        // The profile does not name a pool, so the top-level default remains in effect.
        assert_eq!(selection.auth_pool.as_deref(), Some("personal-pool"));
        assert_eq!(
            selection.settings.get("dialect").map(String::as_str),
            Some("chatgpt_codex"),
            "profile settings win over top-level settings"
        );
        assert_eq!(
            selection
                .settings
                .get("request_timeout_secs")
                .map(String::as_str),
            Some("30"),
            "top-level settings not shadowed by the profile are retained"
        );

        restore_provider_env(previous_env);
    }

    #[test]
    fn unknown_model_keys_are_rejected_instead_of_silently_dropped() {
        let error = toml::from_str::<BcodeConfig>(
            r#"
[model]
provider_plugin_id = "bcode.openai-compatible"
auth_profil = "openai"
"#,
        )
        .expect_err("misspelled [model] key must not be accepted");
        let message = error.to_string();
        assert!(
            message.contains("auth_profil"),
            "error must name the offending key: {message}"
        );
    }

    #[test]
    fn resolves_model_alias_request_options() {
        let _guard = ENV_LOCK.lock().expect("env lock should not be poisoned");
        let previous_env = clear_provider_env();
        let config: BcodeConfig = toml::from_str(
            r#"
[model]
profile = "openai-fast"

[model.profiles.openai-fast]
provider_plugin_id = "bcode.openai-compatible"
model_id = "gpt-5.5-fast"

[model.profiles.openai-fast.request]
custom_boolean = true

[model.aliases."gpt-5.5-fast"]
provider_plugin_id = "bcode.openai-compatible"
model_id = "gpt-5.5"

[model.aliases."gpt-5.5-fast".request]
service_tier = "priority"
custom_boolean = false
"#,
        )
        .expect("alias config should parse");

        let selection = config.resolved_model_selection();
        assert_eq!(selection.selected_model_id.as_deref(), Some("gpt-5.5-fast"));
        assert_eq!(selection.model_id.as_deref(), Some("gpt-5.5"));
        assert_eq!(
            selection.provider_source,
            Some(crate::ModelSelectionSource::Alias {
                name: "gpt-5.5-fast".to_string()
            })
        );
        assert_eq!(
            selection.model_source,
            Some(crate::ModelSelectionSource::Alias {
                name: "gpt-5.5-fast".to_string()
            })
        );
        assert_eq!(
            selection.request.get("service_tier"),
            Some(&bcode_model::ProviderRequestValue::from(serde_json::json!(
                "priority"
            )))
        );
        assert_eq!(
            selection.request.get("custom_boolean"),
            Some(&bcode_model::ProviderRequestValue::from(serde_json::json!(
                true
            ))),
            "profile request options override alias defaults"
        );

        restore_provider_env(previous_env);
    }

    #[test]
    fn parses_context_strategy_mode() {
        let config: BcodeConfig = toml::from_str(
            r#"
[model.context_strategy]
mode = "explicit_cached_transcript"
"#,
        )
        .expect("config should parse");

        assert_eq!(
            config.model.context_strategy.mode,
            ContextStrategyMode::ExplicitCachedTranscript
        );
        assert_eq!(
            config.model.effective_prompt_cache_mode(),
            bcode_model::PromptCacheMode::Aggressive
        );
        assert_eq!(
            config.model.effective_conversation_reuse_mode(),
            bcode_model::ConversationReuseMode::Off
        );
    }

    #[test]
    fn parses_prompt_cache_mode() {
        let config: BcodeConfig = toml::from_str(
            r#"
[model.prompt_cache]
mode = "off"
"#,
        )
        .expect("config should parse");

        assert_eq!(
            config.model.prompt_cache.mode,
            bcode_model::PromptCacheMode::Off
        );
    }

    #[test]
    fn defaults_conversation_reuse_to_auto() {
        let config = BcodeConfig::default();

        assert_eq!(
            config.model.conversation_reuse.mode,
            bcode_model::ConversationReuseMode::Auto
        );
    }

    #[test]
    fn parses_conversation_reuse_mode() {
        let config: BcodeConfig = toml::from_str(
            r#"
[model.conversation_reuse]
mode = "off"
"#,
        )
        .expect("config should parse");

        assert_eq!(
            config.model.conversation_reuse.mode,
            bcode_model::ConversationReuseMode::Off
        );
    }

    #[test]
    fn max_tool_rounds_zero_means_unlimited() {
        let config: BcodeConfig = toml::from_str(
            r"
[model]
max_tool_rounds = 0
",
        )
        .expect("config should parse");

        assert_eq!(config.model.effective_max_tool_rounds(), None);
    }

    #[test]
    fn positive_max_tool_rounds_is_effective() {
        let config: BcodeConfig = toml::from_str(
            r"
[model]
max_tool_rounds = 3
",
        )
        .expect("config should parse");

        assert_eq!(config.model.effective_max_tool_rounds(), Some(3));
    }

    #[test]
    fn default_model_limits_are_unlimited_and_context_policies_enabled() {
        let config = BcodeConfig::default();

        assert_eq!(config.model.effective_max_tool_rounds(), None);
        assert_eq!(config.model.tool_output.context_chars, 16_000);
        assert_eq!(config.model.compaction.mode, CompactionMode::Auto);
        assert_eq!(config.model.compaction.backend, CompactionBackend::Auto);
        assert_eq!(config.model.compaction.proactive_threshold_percent, 90);
        assert_eq!(config.model.compaction.keep_recent_tokens, 20_000);
        assert_eq!(config.model.compaction.context_chars, 0);
    }

    #[test]
    fn adaptive_packing_defaults_off() {
        for config in [
            BcodeConfig::default(),
            toml::from_str("").expect("empty config should parse"),
            toml::from_str("[model.compaction]").expect("empty compaction should parse"),
        ] {
            let compaction = config.model.compaction;
            assert!(!compaction.experimental_adaptive_packing);
            assert!(
                !compaction
                    .effective_for(None, None)
                    .experimental_adaptive_packing
            );
        }
        assert_eq!(
            super::ModelCompactionOverrideConfig::default().experimental_adaptive_packing,
            None
        );
    }

    #[test]
    fn adaptive_packing_inherits_and_respects_explicit_overrides() {
        for global in [false, true] {
            let config: BcodeConfig = toml::from_str(&format!(
                r#"
[model.compaction]
experimental_adaptive_packing = {global}
[model.compaction.models.inherited]
[model.compaction.models.enabled]
experimental_adaptive_packing = true
[model.compaction.models.disabled]
provider_plugin_id = "provider"
experimental_adaptive_packing = false
"#
            ))
            .expect("adaptive packing config should parse");
            let compaction = &config.model.compaction;
            for model in [None, Some("unknown"), Some("inherited")] {
                assert_eq!(
                    compaction
                        .effective_for(Some("provider"), model)
                        .experimental_adaptive_packing,
                    global
                );
            }
            assert!(
                compaction
                    .effective_for(None, Some("enabled"))
                    .experimental_adaptive_packing
            );
            assert!(
                !compaction
                    .effective_for(Some("provider"), Some("disabled"))
                    .experimental_adaptive_packing
            );
            for provider in [None, Some("other-provider")] {
                assert_eq!(
                    compaction
                        .effective_for(provider, Some("disabled"))
                        .experimental_adaptive_packing,
                    global
                );
            }
            let rendered = super::config_to_toml(&config);
            let round_trip: BcodeConfig =
                toml::from_str(&rendered).expect("rendered config parses");
            assert_eq!(round_trip.model.compaction, config.model.compaction);
            assert_eq!(compaction.keep_recent_tokens, 20_000);
        }
    }

    #[test]
    fn resolves_model_specific_compaction_policy() {
        let config: BcodeConfig = toml::from_str(
            r#"
[model.compaction]
mode = "proactive"
proactive_threshold_percent = 90

[model.compaction.models."gpt-5.6-sol"]
provider_plugin_id = "bcode.amazon-bedrock"
mode = "proactive_and_overflow"
proactive_threshold_tokens = 272000
keep_recent_tokens = 16000
"#,
        )
        .expect("config should parse");

        let matched = config
            .model
            .compaction
            .effective_for(Some("bcode.amazon-bedrock"), Some("gpt-5.6-sol"));
        assert_eq!(matched.mode, CompactionMode::ProactiveAndOverflow);
        assert_eq!(
            matched.proactive_threshold,
            ProactiveCompactionThreshold::Tokens(272_000)
        );
        assert_eq!(matched.keep_recent_tokens, 16_000);

        let provider_mismatch = config
            .model
            .compaction
            .effective_for(Some("other-provider"), Some("gpt-5.6-sol"));
        assert_eq!(provider_mismatch.mode, CompactionMode::Proactive);
        assert_eq!(
            provider_mismatch.proactive_threshold,
            ProactiveCompactionThreshold::Percent(90)
        );
    }

    #[test]
    fn rejects_invalid_model_compaction_threshold() {
        let value: toml::Value = toml::from_str(
            r"
[model.compaction.models.test]
proactive_threshold_tokens = 0
",
        )
        .expect("TOML should parse");
        let error = super::validate_config_value(value, "test config")
            .expect_err("zero threshold should be rejected");
        assert!(error.to_string().contains("must be greater than zero"));
    }

    #[test]
    fn compaction_threshold_percent_must_be_between_1_and_100() {
        for table in ["model.compaction", "model.compaction.models.test"] {
            for (percent, valid) in [(0, false), (1, true), (100, true), (101, false)] {
                let raw = format!("[{table}]\nproactive_threshold_percent = {percent}");
                let value: toml::Value = toml::from_str(&raw).expect("TOML should parse");
                assert_eq!(
                    super::validate_config_value(value, "test config").is_ok(),
                    valid,
                    "{table}: {percent}"
                );
            }
        }
    }

    #[test]
    fn auto_compaction_mode_is_overflow_only_for_host_policy() {
        assert!(!CompactionMode::Auto.is_proactive_enabled());
        assert!(CompactionMode::Auto.is_overflow_recovery_enabled());
        assert!(CompactionMode::Proactive.is_proactive_enabled());
        assert!(!CompactionMode::Proactive.is_overflow_recovery_enabled());
        assert!(CompactionMode::ProactiveAndOverflow.is_proactive_enabled());
        assert!(CompactionMode::ProactiveAndOverflow.is_overflow_recovery_enabled());
    }

    #[test]
    fn parses_tool_output_context_limit() {
        let config: BcodeConfig = toml::from_str(
            r"
[model.tool_output]
context_chars = 1200
",
        )
        .expect("config should parse");

        assert_eq!(config.model.tool_output.context_chars, 1_200);
    }

    #[test]
    fn parses_auto_compaction_config() {
        let config: BcodeConfig = toml::from_str(
            r#"
[model.compaction]
mode = "off"
backend = "local"
proactive_threshold_percent = 85
keep_recent_tokens = 24000
context_chars = 90000
"#,
        )
        .expect("config should parse");

        assert_eq!(config.model.compaction.mode, CompactionMode::Off);
        assert_eq!(config.model.compaction.backend, CompactionBackend::Local);
        assert_eq!(config.model.compaction.proactive_threshold_percent, 85);
        assert_eq!(config.model.compaction.keep_recent_tokens, 24_000);
        assert_eq!(config.model.compaction.context_chars, 90_000);
    }

    #[test]
    fn parses_new_compaction_modes() {
        for (mode, expected) in [
            ("on_overflow", CompactionMode::OnOverflow),
            ("proactive", CompactionMode::Proactive),
            (
                "proactive_and_overflow",
                CompactionMode::ProactiveAndOverflow,
            ),
            ("auto", CompactionMode::Auto),
        ] {
            let config: BcodeConfig = toml::from_str(&format!(
                r#"
[model.compaction]
mode = "{mode}"
"#
            ))
            .expect("config should parse");

            assert_eq!(config.model.compaction.mode, expected);
        }
    }

    #[test]
    fn default_plugin_selection_includes_default_core_plugins() {
        let _guard = ENV_LOCK.lock().expect("env lock should not be poisoned");
        let previous_env = clear_provider_env();
        let config = BcodeConfig::default();
        let plugin_selection =
            plugin_selection_with_default_plugin_ids(&config, TEST_DEFAULT_CORE_PLUGIN_IDS);

        assert_default_core_plugins_enabled(&plugin_selection);

        restore_provider_env(previous_env);
    }

    #[test]
    fn explicit_plugin_selection_still_includes_default_core_plugins() {
        let _guard = ENV_LOCK.lock().expect("env lock should not be poisoned");
        let previous_env = clear_provider_env();
        let config: BcodeConfig = toml::from_str(
            r#"
[plugins]
enabled = ["bcode.openai-compatible"]
"#,
        )
        .expect("config should parse");
        let plugin_selection =
            plugin_selection_with_default_plugin_ids(&config, TEST_DEFAULT_CORE_PLUGIN_IDS);

        assert!(plugin_selection.enabled.contains("bcode.openai-compatible"));
        assert_default_core_plugins_enabled(&plugin_selection);

        restore_provider_env(previous_env);
    }

    #[test]
    fn default_agent_profiles_can_be_disabled() {
        let _guard = ENV_LOCK.lock().expect("env lock should not be poisoned");
        let previous_env = clear_provider_env();
        let config: BcodeConfig = toml::from_str(
            r#"
[plugins]
disabled = ["bcode.default-agents"]
"#,
        )
        .expect("config should parse");
        let plugin_selection =
            plugin_selection_with_default_plugin_ids(&config, TEST_DEFAULT_CORE_PLUGIN_IDS);

        assert!(
            !plugin_selection
                .enabled
                .contains(TEST_AGENT_PROFILE_PLUGIN_ID)
        );
        assert!(plugin_selection.enabled.contains(TEST_FILESYSTEM_PLUGIN_ID));
        assert!(plugin_selection.enabled.contains(TEST_SHELL_PLUGIN_ID));

        restore_provider_env(previous_env);
    }

    #[test]
    fn default_code_review_can_be_disabled() {
        let _guard = ENV_LOCK.lock().expect("env lock should not be poisoned");
        let previous_env = clear_provider_env();
        let config: BcodeConfig = toml::from_str(
            r#"
[plugins]
disabled = ["bcode.code_review"]
"#,
        )
        .expect("config should parse");
        let plugin_selection =
            plugin_selection_with_default_plugin_ids(&config, TEST_DEFAULT_CORE_PLUGIN_IDS);

        assert!(
            !plugin_selection
                .enabled
                .contains(TEST_CODE_REVIEW_PLUGIN_ID)
        );
        assert!(plugin_selection.enabled.contains(TEST_FILESYSTEM_PLUGIN_ID));

        restore_provider_env(previous_env);
    }

    #[test]
    fn default_pi_session_import_can_be_disabled() {
        let _guard = ENV_LOCK.lock().expect("env lock should not be poisoned");
        let previous_env = clear_provider_env();
        let config: BcodeConfig = toml::from_str(
            r#"
[plugins]
disabled = ["bcode.pi-session-import"]
"#,
        )
        .expect("config should parse");
        let plugin_selection =
            plugin_selection_with_default_plugin_ids(&config, TEST_DEFAULT_CORE_PLUGIN_IDS);

        assert!(
            !plugin_selection
                .enabled
                .contains(TEST_PI_SESSION_IMPORT_PLUGIN_ID)
        );
        assert!(plugin_selection.enabled.contains(TEST_FILESYSTEM_PLUGIN_ID));

        restore_provider_env(previous_env);
    }

    #[test]
    fn default_tool_plugins_can_be_disabled() {
        let _guard = ENV_LOCK.lock().expect("env lock should not be poisoned");
        let previous_env = clear_provider_env();
        let config: BcodeConfig = toml::from_str(
            r#"
[plugins]
enabled = ["bcode.openai-compatible"]
disabled = ["bcode.example-shell"]
"#,
        )
        .expect("config should parse");
        let plugin_selection =
            plugin_selection_with_default_plugin_ids(&config, TEST_DEFAULT_CORE_PLUGIN_IDS);

        assert!(plugin_selection.enabled.contains(TEST_FILESYSTEM_PLUGIN_ID));
        assert!(
            plugin_selection
                .enabled
                .contains(TEST_AGENT_PROFILE_PLUGIN_ID)
        );
        assert!(!plugin_selection.enabled.contains(TEST_SHELL_PLUGIN_ID));

        restore_provider_env(previous_env);
    }

    #[test]
    fn bedrock_env_overrides_persisted_openai_provider() {
        let _guard = ENV_LOCK.lock().expect("env lock should not be poisoned");
        let previous_env = clear_provider_env();
        unsafe {
            std::env::set_var("AWS_BEARER_TOKEN_BEDROCK", "test-token");
        }

        let config: BcodeConfig = toml::from_str(
            r#"
[plugins]
enabled = ["bcode.openai-compatible"]

[model]
provider_plugin_id = "bcode.openai-compatible"
model_id = "gpt-4.1-mini"
"#,
        )
        .expect("config should parse");
        let selection = config.resolved_model_selection();
        assert_eq!(
            selection.provider_plugin_id,
            Some("bcode.bedrock".to_string())
        );
        assert_eq!(selection.model_id, None);

        let plugin_selection =
            plugin_selection_with_default_plugin_ids(&config, TEST_DEFAULT_CORE_PLUGIN_IDS);
        assert!(plugin_selection.enabled.contains("bcode.bedrock"));
        assert!(plugin_selection.enabled.contains("bcode.openai-compatible"));
        assert_default_core_plugins_enabled(&plugin_selection);

        restore_provider_env(previous_env);
    }

    #[test]
    fn openai_env_overrides_persisted_bedrock_provider() {
        let _guard = ENV_LOCK.lock().expect("env lock should not be poisoned");
        let previous_env = clear_provider_env();
        unsafe {
            std::env::set_var("OPENAI_API_KEY", "test-key");
        }

        let config: BcodeConfig = toml::from_str(
            r#"
[plugins]
enabled = ["bcode.bedrock"]

[model]
provider_plugin_id = "bcode.bedrock"
model_id = "anthropic.claude-test"
"#,
        )
        .expect("config should parse");
        let selection = config.resolved_model_selection();
        assert_eq!(
            selection.provider_plugin_id,
            Some("bcode.openai-compatible".to_string())
        );
        assert_eq!(selection.model_id, None);

        let plugin_selection =
            plugin_selection_with_default_plugin_ids(&config, TEST_DEFAULT_CORE_PLUGIN_IDS);
        assert!(plugin_selection.enabled.contains("bcode.openai-compatible"));
        assert!(plugin_selection.enabled.contains("bcode.bedrock"));
        assert_default_core_plugins_enabled(&plugin_selection);

        restore_provider_env(previous_env);
    }

    #[test]
    fn explicit_provider_env_wins_over_provider_specific_env() {
        let _guard = ENV_LOCK.lock().expect("env lock should not be poisoned");
        let previous_env = clear_provider_env();
        unsafe {
            std::env::set_var("BCODE_PROVIDER", "bedrock");
            std::env::set_var("OPENAI_API_KEY", "test-key");
        }

        let config = BcodeConfig::default();
        let selection = config.resolved_model_selection();
        assert_eq!(
            selection.provider_plugin_id,
            Some("bcode.bedrock".to_string())
        );
        assert_eq!(selection.model_id, None);

        restore_provider_env(previous_env);
    }

    #[test]
    fn provider_env_model_overrides_same_provider_config_model() {
        let _guard = ENV_LOCK.lock().expect("env lock should not be poisoned");
        let previous_env = clear_provider_env();
        unsafe {
            std::env::set_var("BCODE_OPENAI_MODEL", "env-model");
        }

        let config: BcodeConfig = toml::from_str(
            r#"
[model]
provider_plugin_id = "bcode.openai-compatible"
model_id = "config-model"
"#,
        )
        .expect("config should parse");
        let selection = config.resolved_model_selection();
        assert_eq!(
            selection.provider_plugin_id,
            Some("bcode.openai-compatible".to_string())
        );
        assert_eq!(selection.model_id, Some("env-model".to_string()));

        restore_provider_env(previous_env);
    }

    #[test]
    fn same_provider_config_model_survives_without_env_model() {
        let _guard = ENV_LOCK.lock().expect("env lock should not be poisoned");
        let previous_env = clear_provider_env();
        unsafe {
            std::env::set_var("OPENAI_API_KEY", "test-key");
        }

        let config: BcodeConfig = toml::from_str(
            r#"
[model]
provider_plugin_id = "bcode.openai-compatible"
model_id = "config-model"
"#,
        )
        .expect("config should parse");
        let selection = config.resolved_model_selection();
        assert_eq!(
            selection.provider_plugin_id,
            Some("bcode.openai-compatible".to_string())
        );
        assert_eq!(selection.model_id, Some("config-model".to_string()));

        restore_provider_env(previous_env);
    }

    #[test]
    fn config_auth_selects_openai_provider_when_model_provider_is_omitted() {
        let _guard = ENV_LOCK.lock().expect("env lock should not be poisoned");
        let previous_env = clear_provider_env();

        let config: BcodeConfig = toml::from_str(
            r#"
[auth.openai]
backend = "sshenv"
profile = "openai-max"
mode = "chatgpt"
"#,
        )
        .expect("config should parse");
        let selection = config.resolved_model_selection();
        assert_eq!(
            selection.provider_plugin_id,
            Some("bcode.openai-compatible".to_string())
        );
        assert_eq!(
            selection.provider_source,
            Some(crate::ModelSelectionSource::AuthConfig)
        );

        restore_provider_env(previous_env);
    }

    #[test]
    fn upsert_permission_rule_writes_state_file_only() {
        let _guard = ENV_LOCK.lock().expect("env lock should not be poisoned");
        let root = unique_temp_dir();
        std::fs::create_dir_all(&root).expect("temp root should be created");
        let state_path = root.join("permissions.toml");
        let config_path = root.join("bcode.toml");
        std::fs::write(
            &config_path,
            r#"[agent.build.permission]
command = { "cargo *" = "allow" }
"#,
        )
        .expect("declarative config should be written");

        let previous_state = std::env::var_os("BCODE_PERMISSIONS_STATE");
        let previous_config = std::env::var_os("BCODE_CONFIG");
        unsafe {
            std::env::set_var("BCODE_PERMISSIONS_STATE", &state_path);
            std::env::set_var("BCODE_CONFIG", &config_path);
        }

        let written =
            upsert_agent_permission_rule("build", "command", "echo hello".to_string(), "allow")
                .expect("state write should succeed");

        assert_eq!(written, state_path);
        assert_eq!(default_permissions_state_path(), state_path);

        let declarative_after = std::fs::read_to_string(&config_path)
            .expect("declarative config should still be readable");
        assert!(
            declarative_after.contains("cargo *"),
            "declarative bcode.toml must not be rewritten by runtime rule upsert"
        );
        assert!(
            !declarative_after.contains("echo hello"),
            "runtime rule must not leak into declarative bcode.toml"
        );

        let state_after =
            std::fs::read_to_string(&state_path).expect("state file should be written");
        assert!(state_after.contains("echo hello"));

        let loaded = load_permissions_state_from(&state_path).expect("state file should load");
        assert_eq!(
            loaded.get("build").and_then(|agent| agent
                .permission
                .command
                .get("echo hello")
                .copied()),
            Some(Action::Allow)
        );

        restore_env("BCODE_PERMISSIONS_STATE", previous_state);
        restore_env("BCODE_CONFIG", previous_config);
    }

    #[test]
    fn upsert_permission_rule_keeps_earlier_rules_and_rejects_unknown_categories() {
        let _guard = ENV_LOCK.lock().expect("env lock should not be poisoned");
        let root = unique_temp_dir();
        std::fs::create_dir_all(&root).expect("temp root should be created");
        let state_path = root.join("permissions.toml");
        let previous_state = std::env::var_os("BCODE_PERMISSIONS_STATE");
        unsafe {
            std::env::set_var("BCODE_PERMISSIONS_STATE", &state_path);
        }

        let quoted = r#"grep "a\.b" *"#;
        for (agent, category, pattern, action) in [
            ("build", "command", quoted, "allow"),
            ("build", "command", "cargo *", "allow"),
            ("build", "web", "https://example.com/*", "ask"),
            ("plan", "read", "/secret/**", "deny"),
            ("build", "command", "cargo *", "deny"),
        ] {
            upsert_agent_permission_rule(agent, category, pattern.to_owned(), action)
                .expect("state write should succeed");
        }
        let before = std::fs::read(&state_path).expect("state file should be written");
        let rejected = upsert_agent_permission_rule("build", "bash", "*".to_owned(), "allow");
        let after = std::fs::read(&state_path).expect("state file should remain");
        let loaded = load_permissions_state_from(&state_path).expect("state file should load");
        restore_env("BCODE_PERMISSIONS_STATE", previous_state);

        assert!(matches!(
            rejected,
            Err(ConfigError::UnknownPermissionCategory(_))
        ));
        assert_eq!(before, after);
        assert_eq!(
            loaded["build"].permission.command,
            BTreeMap::from([
                (quoted.to_owned(), Action::Allow),
                ("cargo *".to_owned(), Action::Deny),
            ])
        );
        assert_eq!(
            loaded["build"].permission.web["https://example.com/*"],
            Action::Ask
        );
        assert_eq!(loaded["plan"].permission.read["/secret/**"], Action::Deny);
    }

    #[test]
    fn raw_agent_config_merge_recurses_key_by_key() {
        let mut base: toml::Value = toml::from_str(
            r##"
[agent.build]
accent = "#22d3ee"

[agent.build.tools]
"example.read" = true
"example.write" = true

[agent.build.permission.command]
"cargo *" = "allow"
"git push *" = "deny"
"##,
        )
        .expect("base TOML should parse");
        let overlay: toml::Value = toml::from_str(
            r##"
[agent.build]
accent = "#6b7280"

[agent.build.tools]
"example.write" = false
"example.run" = true

[agent.build.permission.command]
"cargo *" = "deny"
"echo *" = "allow"
"##,
        )
        .expect("overlay TOML should parse");

        merge_config_values(&mut base, overlay);
        let build = base
            .get("agent")
            .and_then(toml::Value::as_table)
            .and_then(|agents| agents.get("build"))
            .and_then(toml::Value::as_table)
            .expect("build agent table should exist");
        let tools = build
            .get("tools")
            .and_then(toml::Value::as_table)
            .expect("tools table should exist");
        let command_rules = build
            .get("permission")
            .and_then(toml::Value::as_table)
            .and_then(|permission| permission.get("command"))
            .and_then(toml::Value::as_table)
            .expect("command permission table should exist");

        assert_eq!(
            build.get("accent").and_then(toml::Value::as_str),
            Some("#6b7280")
        );
        assert_eq!(
            tools.get("example.read").and_then(toml::Value::as_bool),
            Some(true)
        );
        assert_eq!(
            tools.get("example.write").and_then(toml::Value::as_bool),
            Some(false)
        );
        assert_eq!(
            tools.get("example.run").and_then(toml::Value::as_bool),
            Some(true)
        );
        assert_eq!(
            command_rules.get("cargo *").and_then(toml::Value::as_str),
            Some("deny")
        );
        assert_eq!(
            command_rules
                .get("git push *")
                .and_then(toml::Value::as_str),
            Some("deny")
        );
        assert_eq!(
            command_rules.get("echo *").and_then(toml::Value::as_str),
            Some("allow")
        );
    }

    #[test]
    fn raw_agent_config_merge_adds_state_only_agent() {
        let mut base = toml::Value::Table(toml::Table::new());
        let overlay: toml::Value = toml::from_str(
            r##"
[agent.scratch]
accent = "#abcdef"

[agent.scratch.tools]
"example.run" = true

[agent.scratch.permission.command]
"*" = "ask"
"##,
        )
        .expect("overlay TOML should parse");

        merge_config_values(&mut base, overlay);

        let scratch = base
            .get("agent")
            .and_then(toml::Value::as_table)
            .and_then(|agents| agents.get("scratch"))
            .and_then(toml::Value::as_table)
            .expect("scratch agent should be added");
        assert_eq!(
            scratch.get("accent").and_then(toml::Value::as_str),
            Some("#abcdef")
        );
        assert_eq!(
            scratch
                .get("tools")
                .and_then(toml::Value::as_table)
                .and_then(|tools| tools.get("example.run"))
                .and_then(toml::Value::as_bool),
            Some(true)
        );
        assert_eq!(
            scratch
                .get("permission")
                .and_then(toml::Value::as_table)
                .and_then(|permission| permission.get("command"))
                .and_then(toml::Value::as_table)
                .and_then(|command| command.get("*"))
                .and_then(toml::Value::as_str),
            Some("ask")
        );
    }

    #[test]
    fn load_permissions_state_missing_file_returns_empty() {
        let root = unique_temp_dir();
        std::fs::create_dir_all(&root).expect("temp root should be created");
        let missing = root.join("nonexistent.toml");
        let loaded = load_permissions_state_from(&missing).expect("missing file should be ok");
        assert!(loaded.is_empty());
    }

    const TEST_PROVIDER_ENV_NAMES: &[&str] = &[
        "BCODE_MODEL_PROVIDER",
        "BCODE_PROVIDER",
        "AWS_BEARER_TOKEN_BEDROCK",
        "BCODE_BEDROCK_MODEL",
        "BCODE_BEDROCK_MODELS",
        "BCODE_BEDROCK_REGION",
        "BCODE_BEDROCK_AWS_PROFILE",
        "BCODE_BEDROCK_ENDPOINT_URL",
        "BEDROCK_MODEL",
        "BEDROCK_MODELS",
        "BEDROCK_ENDPOINT_URL",
        "BCODE_XAI_API_KEY",
        "XAI_API_KEY",
        "BCODE_XAI_MODEL",
        "XAI_MODEL",
        "BCODE_XAI_MODELS",
        "XAI_MODELS",
        "BCODE_XAI_BASE_URL",
        "XAI_BASE_URL",
        "BCODE_OPENAI_API_KEY",
        "OPENAI_API_KEY",
        "BCODE_OPENAI_MODEL",
        "OPENAI_MODEL",
        "BCODE_OPENAI_MODELS",
        "OPENAI_MODELS",
        "BCODE_OPENAI_BASE_URL",
        "OPENAI_BASE_URL",
        "BCODE_OPENAI_CODEX_ACCESS_TOKEN",
        "BCODE_OPENAI_CODEX_REFRESH_TOKEN",
        "BCODE_OPENAI_CODEX_ID_TOKEN",
    ];

    fn clear_provider_env() -> Vec<(&'static str, Option<std::ffi::OsString>)> {
        let previous = TEST_PROVIDER_ENV_NAMES
            .iter()
            .map(|name| (*name, std::env::var_os(name)))
            .collect::<Vec<_>>();
        unsafe {
            for name in TEST_PROVIDER_ENV_NAMES {
                std::env::remove_var(name);
            }
        }
        previous
    }

    fn restore_provider_env(previous: Vec<(&'static str, Option<std::ffi::OsString>)>) {
        for (name, value) in previous {
            restore_env(name, value);
        }
    }

    fn restore_env(name: &str, value: Option<std::ffi::OsString>) {
        unsafe {
            match value {
                Some(value) => std::env::set_var(name, value),
                None => std::env::remove_var(name),
            }
        }
    }

    #[test]
    fn composition_profile_deep_merges_and_arrays_replace() {
        let root = unique_temp_dir();
        std::fs::create_dir_all(&root).expect("temp root should be created");
        let config_path = root.join("bcode.toml");
        std::fs::write(
            &config_path,
            r#"
[composition]
active_profile = "dev"

[composition.profiles.base.patch.plugins]
enabled = ["base"]

[composition.profiles.base.patch.agent.build.tools]
"example.run" = false
"example.read" = true

[composition.profiles.dev]
extends = ["base"]

[composition.profiles.dev.patch.plugins]
enabled = ["dev"]

[composition.profiles.dev.patch.agent.build.tools]
"example.run" = true

[agent.build.permission]
read = { "**" = "allow" }
"#,
        )
        .expect("config should be written");

        let config = load_config_from_paths(&[config_path]).expect("config should load");
        assert_eq!(
            config.plugins.enabled.iter().cloned().collect::<Vec<_>>(),
            vec!["dev".to_string()],
            "arrays replace rather than concatenate"
        );
        let build = config.agent.get("build").expect("build agent should exist");
        assert_eq!(build.tools.get("example.run"), Some(&true));
        assert_eq!(build.tools.get("example.read"), Some(&true));
        assert_eq!(
            build.permission.read.get("**"),
            Some(&bcode_agent_policy_models::Action::Allow)
        );
    }

    #[test]
    fn composition_layer_order_can_make_profile_override_config() {
        let root = unique_temp_dir();
        std::fs::create_dir_all(&root).expect("temp root should be created");
        let config_path = root.join("bcode.toml");
        std::fs::write(
            &config_path,
            r#"
[composition]
active_profile = "override"
layer_order = ["defaults", "config", "profile:active"]

[composition.profiles.override.patch.model]
max_tool_rounds = 9

[model]
max_tool_rounds = 3
"#,
        )
        .expect("config should be written");

        let config = load_config_from_paths(&[config_path]).expect("config should load");
        assert_eq!(config.model.max_tool_rounds, Some(9));
    }

    #[test]
    fn composition_rejects_colliding_normalized_profile_names() {
        let raw = toml::from_str(
            r#"
[composition.profiles.alpha.patch.model]
model_id = "first"
[composition.profiles." alpha ".patch.model]
model_id = "second"
"#,
        )
        .expect("valid TOML");
        assert!(super::resolve_composed_config_value(&raw).is_err());
    }

    #[test]
    fn auth_environment_override_is_shared_and_empty_values_do_not_clear_selection() {
        let mut config = BcodeConfig::default();
        config.model.auth_profile = Some("configured-account".to_owned());
        for (value, expected) in [
            ("override-account", "override-account"),
            ("", "configured-account"),
            ("  ", "configured-account"),
        ] {
            let environment = super::ConfigEnvironmentSnapshot::new(
                BTreeMap::from([(super::BCODE_AUTH_PROFILE_ENV.to_owned(), value.into())]),
                PathBuf::from("."),
            );
            let selection = config.resolved_model_selection_with_environment(&environment);
            assert_eq!(selection.auth_profile.as_deref(), Some(expected));
        }
    }

    #[test]
    fn environment_provider_change_drops_the_configured_account_and_settings() {
        let config: BcodeConfig = toml::from_str(
            r#"
[model]
provider_plugin_id = "bcode.openai-compatible"
model_id = "configured-model"
auth_profile = "configured-account"
auth_pool = "configured-pool"
external_auth_binding = "configured-binding"

[model.settings]
base_url = "https://configured.example/v1"
"#,
        )
        .expect("config should parse");
        for (provider, retained) in [("openai", true), ("bedrock", false)] {
            let environment = ConfigEnvironmentSnapshot::new(
                BTreeMap::from([("BCODE_MODEL_PROVIDER".to_owned(), provider.into())]),
                PathBuf::from("."),
            );
            let selection = config.resolved_model_selection_with_environment(&environment);
            assert_eq!(selection.auth_profile.is_some(), retained, "{provider}");
            assert_eq!(selection.auth_pool.is_some(), retained, "{provider}");
            assert_eq!(
                selection.external_auth_binding.is_some(),
                retained,
                "{provider}"
            );
            assert_eq!(
                selection.settings.contains_key("base_url"),
                retained,
                "{provider}"
            );
        }
    }

    #[test]
    fn model_profile_with_its_own_account_drops_the_default_external_connection() {
        let config: BcodeConfig = toml::from_str(
            r#"
[model]
external_auth_binding = "default-binding"

[model.profiles.inherits]
provider_plugin_id = "example.provider"

[model.profiles.account]
provider_plugin_id = "example.provider"
auth_profile = "work"

[model.profiles.pool]
provider_plugin_id = "example.provider"
auth_pool = "work-pool"
"#,
        )
        .expect("config should parse");
        for (profile, expected) in [
            ("inherits", Some("default-binding")),
            ("account", None),
            ("pool", None),
        ] {
            let selection = config
                .resolved_model_profile(profile)
                .expect("declared profile");
            assert_eq!(
                selection.external_auth_binding.as_deref(),
                expected,
                "{profile}"
            );
        }
    }

    #[test]
    fn model_metadata_restricted_to_a_provider_ignores_other_providers() {
        let mut config: BcodeConfig = toml::from_str(
            r#"
[model]
model_id = "shared-model"

[model.metadata.shared-model]
provider_plugin_id = "example.provider"
context_window = 1000
"#,
        )
        .expect("config should parse");
        let environment = ConfigEnvironmentSnapshot::new(BTreeMap::new(), PathBuf::from("."));
        for (provider, expected) in [("example.provider", Some("1000")), ("other", None)] {
            config.model.provider_plugin_id = Some(provider.to_owned());
            let selection = config.resolved_model_selection_with_environment(&environment);
            assert_eq!(
                selection
                    .settings
                    .get("model_metadata.shared-model.context_window")
                    .map(String::as_str),
                expected,
                "{provider}"
            );
        }
    }

    #[test]
    fn missing_explicit_model_profile_never_uses_other_selection_credentials() {
        let mut config = BcodeConfig::default();
        config.model.profile = Some("requested-profile".to_owned());
        config.model.provider_plugin_id = Some("other-provider".to_owned());
        config.model.model_id = Some("other-model".to_owned());
        config.model.auth_profile = Some("other-account".to_owned());
        config.model.auth_pool = Some("other-pool".to_owned());
        let environment = super::ConfigEnvironmentSnapshot::new(
            BTreeMap::from([
                (
                    "BCODE_MODEL_PROVIDER".to_owned(),
                    "environment-provider".into(),
                ),
                ("BCODE_MODEL".to_owned(), "environment-model".into()),
            ]),
            PathBuf::from("."),
        );
        let selection = config.resolved_model_selection_with_environment(&environment);
        assert_eq!(
            selection.model_profile.as_deref(),
            Some("requested-profile")
        );
        assert!(selection.provider_plugin_id.is_none());
        assert!(selection.model_id.is_none());
        assert!(selection.auth_profile.is_none());
        assert!(selection.auth_pool.is_none());
        assert!(selection.validate_selection().is_err());
    }

    #[test]
    fn model_selection_requires_nonempty_provider_and_model() {
        for provider in [None, Some(""), Some("  "), Some("provider")] {
            for model in [None, Some(""), Some("  "), Some("model")] {
                let selection = super::ResolvedModelSelection {
                    provider_plugin_id: provider.map(str::to_owned),
                    model_id: model.map(str::to_owned),
                    ..super::ResolvedModelSelection::default()
                };
                assert_eq!(
                    selection.validate_selection().is_ok(),
                    provider == Some("provider") && model == Some("model")
                );
            }
        }
    }

    #[test]
    fn composition_rejects_unknown_profile_and_cycles() {
        let unknown = toml::from_str(
            r#"
[composition]
active_profile = "missing"
"#,
        )
        .expect("raw toml should parse");
        assert!(super::resolve_composed_config_value(&unknown).is_err());

        let cycle = toml::from_str(
            r#"
[composition]
active_profile = "a"

[composition.profiles.a]
extends = ["b"]

[composition.profiles.b]
extends = ["a"]
"#,
        )
        .expect("raw toml should parse");
        assert!(super::resolve_composed_config_value(&cycle).is_err());
    }

    #[test]
    fn explicit_override_layers_apply_after_paths() {
        let root = unique_temp_dir();
        std::fs::create_dir_all(&root).expect("temp root should be created");
        let base = root.join("base.toml");
        let user = root.join("user.toml");
        let env_path = root.join("env.toml");
        let cli_path = root.join("cli.toml");
        std::fs::write(&base, "[model]\nmax_tool_rounds = 1\n").expect("base should be written");
        std::fs::write(&user, "[model]\nmax_tool_rounds = 2\n").expect("user should be written");
        std::fs::write(&env_path, "[model]\nmax_tool_rounds = 3\n").expect("env should be written");
        std::fs::write(&cli_path, "[model]\nmax_tool_rounds = 5\n").expect("cli should be written");

        let config = load_config_from_paths_with_overrides(
            &[user],
            &ConfigLoadOverrides {
                exclusive_config_path: None,
                base_config_path: Some(base),
                env_config_path: Some(env_path),
                env_config_toml: Some("[model]\nmax_tool_rounds = 4\n".to_string()),
                cli_config_path: Some(cli_path),
                cli_config_toml: Some("[model]\nmax_tool_rounds = 6\n".to_string()),
            },
        )
        .expect("config should load");

        assert_eq!(config.model.max_tool_rounds, Some(6));
    }

    #[test]
    fn exclusive_config_ignores_untrusted_layers_and_requires_file() {
        let root = unique_temp_dir();
        std::fs::create_dir_all(&root).expect("directory");
        let trusted = root.join("trusted.toml");
        let untrusted = root.join("untrusted.toml");
        std::fs::write(&trusted, "[model]\nmax_tool_rounds = 3\n").expect("trusted config");
        std::fs::write(&untrusted, "invalid TOML !!!").expect("untrusted config");
        let mut overrides = ConfigLoadOverrides {
            exclusive_config_path: Some(trusted.clone()),
            base_config_path: Some(untrusted.clone()),
            cli_config_path: Some(untrusted.clone()),
            env_config_path: Some(untrusted.clone()),
            env_config_toml: Some("invalid TOML !!!".to_owned()),
            ..ConfigLoadOverrides::default()
        };
        let config = load_config_from_paths_with_overrides(&[untrusted], &overrides)
            .expect("untrusted layers must not be parsed");
        assert_eq!(config.model.max_tool_rounds, Some(3));
        overrides.cli_config_toml = Some("[model]\nmax_tool_rounds = 4\n".to_owned());
        assert_eq!(
            load_config_from_paths_with_overrides(&[], &overrides)
                .expect("CLI overlay")
                .model
                .max_tool_rounds,
            Some(4)
        );
        std::fs::write(&trusted, "invalid TOML !!!").expect("corrupt trusted config");
        assert!(load_config_from_paths_with_overrides(&[], &overrides).is_err());
        std::fs::remove_file(trusted).expect("remove trusted config");
        assert!(load_config_from_paths_with_overrides(&[], &overrides).is_err());
        std::fs::remove_dir_all(root).expect("cleanup");
    }

    #[test]
    fn config_override_debug_reports_presence_without_values() {
        let secret = "private-override-canary";
        let overrides = ConfigLoadOverrides {
            exclusive_config_path: Some(secret.into()),
            base_config_path: Some(secret.into()),
            env_config_path: Some(secret.into()),
            env_config_toml: Some(secret.to_owned()),
            cli_config_path: Some(secret.into()),
            cli_config_toml: Some(secret.to_owned()),
        };
        for rendered in [format!("{overrides:?}"), format!("{overrides:#?}")] {
            assert!(!rendered.contains(secret));
            assert!(rendered.contains("true"));
        }
        assert!(!format!("{:?}", ConfigLoadOverrides::default()).contains("true"));
        // Construct without changing global overrides; the guard's Debug must also
        // redact its retained prior configuration.
        let guard = super::ConfigOverrideGuard {
            previous: Some(overrides),
        };
        let guard = std::mem::ManuallyDrop::new(guard);
        assert!(!format!("{guard:?}").contains(secret));
    }

    #[test]
    fn exclusive_config_errors_do_not_retain_secret_values() {
        let root = unique_temp_dir();
        std::fs::create_dir_all(&root).unwrap();
        let trusted = root.join("private-config-canary.toml");
        for (contents, overlay) in [
            ("credential = \"private-config-canary", None),
            ("[model]\nmax_tool_rounds = \"private-config-canary\"", None),
            ("", Some("credential = \"private-config-canary")),
            (
                "",
                Some("[model]\nmax_tool_rounds = \"private-config-canary\""),
            ),
            (
                "[composition]\nactive_profile = \"private-config-canary\"",
                None,
            ),
        ] {
            std::fs::write(&trusted, contents).unwrap();
            let overrides = ConfigLoadOverrides {
                exclusive_config_path: Some(trusted.clone()),
                cli_config_toml: overlay.map(str::to_owned),
                ..ConfigLoadOverrides::default()
            };
            let error = load_config_from_paths_with_overrides(&[], &overrides)
                .expect_err("invalid exclusive configuration");
            assert!(
                error
                    .to_string()
                    .contains("invalid exclusive configuration")
            );
            assert!(!error.to_string().contains("private-config-canary"));
            assert!(!format!("{error:?}").contains("private-config-canary"));
            assert!(std::error::Error::source(&error).is_none());
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn default_config_paths_include_repo_local_layers() {
        let root = unique_temp_dir();
        let nested = root.join("src").join("bin");
        std::fs::create_dir_all(root.join(".git")).expect("git dir should be created");
        std::fs::create_dir_all(&nested).expect("nested dir should be created");

        let paths = default_config_paths_from(&nested);

        assert!(paths.contains(&root.join("bcode.toml")));
        assert!(paths.contains(&root.join(".bcode").join("bcode.toml")));
    }

    #[test]
    fn user_authority_config_defaults_and_round_trips() {
        let omitted: BcodeConfig = toml::from_str("").expect("empty config");
        assert!(omitted.system_prompt.sections.user_authority);
        assert!(super::SystemPromptSectionsConfig::default().user_authority);
        for enabled in [true, false] {
            let input = format!("[system_prompt.sections]\nuser_authority = {enabled}\n");
            let config: BcodeConfig = toml::from_str(&input).expect("explicit setting");
            assert_eq!(config.system_prompt.sections.user_authority, enabled);
            let rendered = super::config_to_toml(&config);
            let decoded: BcodeConfig = toml::from_str(&rendered).expect("round trip");
            assert_eq!(
                decoded.system_prompt.sections,
                config.system_prompt.sections
            );
        }
        assert!(
            super::SystemPromptSectionsConfig::field_docs()
                .iter()
                .any(|field| field.toml_key == "user_authority")
        );
    }

    #[test]
    fn prompt_profile_config_round_trips_and_is_documented() {
        let mut config = BcodeConfig::default();
        config.prompt_profile.catalog_entry.insert(
            "anthropic.claude-opus-5".to_string(),
            PromptProfileLayerConfig {
                system_prompt_mode: PromptProfileTextMode::Append,
                system_prompt: Some("Use complete output.".to_string()),
                tool_description: BTreeMap::from([(
                    "shell.run".to_string(),
                    ToolDescriptionOverrideConfig {
                        mode: PromptProfileTextMode::Prepend,
                        text: "Preserve output.".to_string(),
                    },
                )]),
            },
        );
        config.system_prompt.sections.model_profile = false;

        let rendered = super::config_to_toml(&config);
        let decoded: BcodeConfig = toml::from_str(&rendered).expect("decode rendered config");
        assert_eq!(decoded.prompt_profile, config.prompt_profile);
        assert!(!decoded.system_prompt.sections.model_profile);
        assert!(rendered.contains("[prompt_profile.catalog_entry."));
        assert!(rendered.contains("anthropic.claude-opus-5"));
        assert!(
            BcodeConfig::field_docs()
                .iter()
                .any(|field| field.toml_key == "prompt_profile")
        );
    }

    #[test]
    fn default_config_does_not_render_prompt_profile_tables() {
        let rendered = super::config_to_toml(&BcodeConfig::default());
        assert!(!rendered.contains("prompt_profile"));
        assert!(!rendered.contains("model_profile"));
    }

    #[test]
    fn visual_adapter_preferences_override_defaults_and_disabled_routes_are_removed() {
        let route =
            |plugin_id: &str, adapter_id: &str| bcode_plugin_models::PluginVisualAdapterRoute {
                plugin_id: plugin_id.to_owned(),
                adapter_id: adapter_id.to_owned(),
                schema: "test.visual".to_owned(),
                service_interface_id: bcode_tool::contract::INTERFACE_ID_STR.to_owned(),
                surfaces: vec!["tui".to_owned()],
                priority: 0,
                producer_default: false,
                render_mode: bcode_plugin_models::PluginVisualAdapterRenderMode::TranscriptBlock,
            };
        let config = TuiVisualAdapterConfig {
            preferred: vec!["user/custom".to_owned()],
            disabled: BTreeSet::from(["bcode/disabled".to_owned()]),
        };

        let routes = config.order_routes(vec![
            route("bcode", "default"),
            route("user", "custom"),
            route("bcode", "disabled"),
        ]);

        assert_eq!(routes[0].adapter_reference(), "user/custom");
        assert_eq!(routes[1].adapter_reference(), "bcode/default");
        assert_eq!(routes.len(), 2);
    }

    #[test]
    fn config_rejects_duplicate_or_malformed_visual_adapter_references() {
        for preferred in [
            vec!["missing-separator".to_owned()],
            vec!["plugin/adapter".to_owned(), "plugin/adapter".to_owned()],
        ] {
            let mut config = BcodeConfig::default();
            config.tui.visual_adapters.preferred = preferred;
            assert!(validate_config(&config).is_err());
        }
    }

    fn unique_temp_dir() -> std::path::PathBuf {
        static NEXT_TEMP_DIR_ID: AtomicU64 = AtomicU64::new(0);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock should be after epoch")
            .as_nanos();
        let id = NEXT_TEMP_DIR_ID.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!("bcode-config-test-{nanos}-{id}"))
    }
}

#[cfg(test)]
mod presentation_rule_state_tests {
    use super::*;

    #[test]
    fn interactive_rules_replace_matching_rules_and_preserve_other_state() {
        let directory = tempfile::tempdir().expect("tempdir");
        let path = directory.path().join("tui.toml");
        fs::write(&path, "[theme]\nname = \"nord\"\n").expect("seed state");
        let rule = |disclosure: &str| -> bcode_presentation_policy_models::PresentationRule {
            toml::from_str(&format!(
                "match = {{ kind = \"tool\", tool = \"read\" }}\nset = {{ disclosure = \"{disclosure}\" }}"
            ))
            .expect("rule")
        };
        add_tui_presentation_rule_at(&path, rule("collapsed")).expect("add");
        add_tui_presentation_rule_at(&path, rule("expanded")).expect("replace");
        let rules = load_tui_presentation_rules_from(&path).expect("load");
        assert_eq!(rules, [rule("expanded")]);
        assert_eq!(
            load_tui_theme_selection_from(&path).expect("theme"),
            Some("nord".to_owned())
        );
        set_tui_profile_selection_at(&path, Some("riced")).expect("profile");
        assert_eq!(
            load_tui_profile_selection_from(&path).expect("profile"),
            Some("riced".to_owned())
        );
        assert_eq!(
            load_tui_presentation_rules_from(&path)
                .expect("rules")
                .len(),
            1
        );
        set_tui_profile_selection_at(&path, None).expect("clear profile");
        assert_eq!(
            load_tui_profile_selection_from(&path).expect("profile"),
            None
        );
    }

    #[test]
    fn concurrent_state_writers_never_lose_each_others_fields() {
        let directory = tempfile::tempdir().expect("tempdir");
        let path = directory.path().join("tui.toml");
        let rule = |tool: &str| -> bcode_presentation_policy_models::PresentationRule {
            toml::from_str(&format!(
                "match = {{ kind = \"tool\", tool = \"{tool}\" }}\nset = {{ disclosure = \"collapsed\" }}"
            ))
            .expect("rule")
        };
        let tools: Vec<String> = (0..16).map(|index| format!("tool{index}")).collect();
        std::thread::scope(|scope| {
            for tool in &tools {
                let path = path.clone();
                let rule = rule(tool);
                scope.spawn(move || add_tui_presentation_rule_at(&path, rule).expect("rule"));
            }
            for round in 0..16 {
                let path = path.clone();
                scope.spawn(move || {
                    let profile = if round % 2 == 0 { "zen" } else { "riced" };
                    set_tui_profile_selection_at(&path, Some(profile)).expect("profile")
                });
            }
        });
        let stored = load_tui_presentation_rules_from(&path).expect("rules");
        assert_eq!(stored.len(), tools.len(), "every rule survives");
        for tool in &tools {
            assert!(stored.contains(&rule(tool)), "{tool}");
        }
        assert!(
            load_tui_profile_selection_from(&path)
                .expect("profile")
                .is_some()
        );
    }

    #[test]
    fn batch_rules_write_once_with_later_matchers_winning() {
        let directory = tempfile::tempdir().expect("tempdir");
        let path = directory.path().join("tui.toml");
        let rule = |tool: &str,
                    disclosure: &str|
         -> bcode_presentation_policy_models::PresentationRule {
            toml::from_str(&format!(
                "match = {{ kind = \"tool\", tool = \"{tool}\" }}\nset = {{ disclosure = \"{disclosure}\" }}"
            ))
            .expect("rule")
        };
        add_tui_presentation_rules_at(
            &path,
            [
                rule("read", "collapsed"),
                rule("grep", "summary"),
                rule("read", "expanded"),
            ],
        )
        .expect("batch");
        assert_eq!(
            load_tui_presentation_rules_from(&path).expect("rules"),
            [rule("grep", "summary"), rule("read", "expanded")]
        );
    }

    #[test]
    fn rules_over_the_limit_drop_the_oldest() {
        let directory = tempfile::tempdir().expect("tempdir");
        let path = directory.path().join("tui.toml");
        let rule = |index: usize| -> bcode_presentation_policy_models::PresentationRule {
            toml::from_str(&format!(
                "match = {{ kind = \"tool\", tool = \"tool{index}\" }}\nset = {{ disclosure = \"collapsed\" }}"
            ))
            .expect("rule")
        };
        add_tui_presentation_rules_at(&path, (0..MAX_TUI_PRESENTATION_RULES).map(rule))
            .expect("fill");
        add_tui_presentation_rule_at(&path, rule(MAX_TUI_PRESENTATION_RULES)).expect("overflow");
        let stored = load_tui_presentation_rules_from(&path).expect("rules");
        assert_eq!(stored.len(), MAX_TUI_PRESENTATION_RULES);
        assert_eq!(stored.first(), Some(&rule(1)));
        assert_eq!(stored.last(), Some(&rule(MAX_TUI_PRESENTATION_RULES)));
    }
}

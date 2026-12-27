#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! High-level Rust SDK facade for Bcode.
//!
//! This crate provides explicit, application-facing types for building AI applications with Bcode.
//! The facade is intentionally small and delegates reusable turn behavior to
//! `bcode_agent_runtime`.

#[cfg(feature = "daemon-client")]
mod history_context;
#[cfg(feature = "daemon-client")]
pub use history_context::DaemonHistoryContextProvider;
#[cfg(feature = "embedded-plugins")]
mod plugin_invocation_host;

use bcode_agent_permissions::{PermissionAskCallback, ask_callback};
use bcode_agent_policy::active_tools_for;
use bcode_agent_runtime::{
    PermissionPolicyAuthorization, ToolBatchExecutionOutput, TurnGeneration, TurnScope,
};
#[cfg(feature = "embedded-plugins")]
use bcode_model::ProviderCapabilitiesRequest;
use bcode_plugin_sdk::path::display_from_current_dir;
#[cfg(feature = "embedded-plugins")]
use bcode_plugin_sdk::{ServiceBridgeRequest, ServiceBridgeResponse};
pub use bcode_session_models::{
    ReasoningActivityEvent, ReasoningActivityStatus, ReasoningContentKind, ReasoningContentRole,
    SessionId,
};
/// Optional OpenTelemetry and in-process metrics adapters.
pub mod telemetry;
use futures::Stream;
use pin_project_lite::pin_project;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, UNIX_EPOCH};
// The response cache measures expiry on the clock its waits sleep on.
use switchy::unsync::time::Instant;
use thiserror::Error;
use tracing::Instrument as _;

pub use bcode_agent_permissions::{AgentPermissionPolicy, allow_all_agent_policy};
pub use bcode_agent_policy::{Action, AgentConfig, AgentPermissionConfig, PermissionConfig};
pub use bcode_agent_profile::{
    AgentDecision, EvaluateToolCallResponse, ToolPolicyIdentity, ToolPolicyOperation,
    ToolPolicyPreparation,
};
#[cfg(feature = "testing")]
pub mod testing;
pub use bcode_agent_runtime::{
    AgentLoopStopCondition, AgentLoopStopContext, AgentLoopStopPredicate,
    AgentLoopTerminationReason, AgentRuntime, AgentRuntimeEvent as AgentEvent,
    AgentRuntimeStream as AgentStream, AgentRuntimeStreamItem as AgentStreamItem, AgentTurnRequest,
    AgentTurnResponse, AllowAllPolicy, CancellationToken, DEFAULT_STREAM_BUFFER_CAPACITY,
    InProcessModelProvider, InProcessModelProviderAdapter, InProcessProviderContext,
    InProcessProviderEmitError, InProcessProviderEventSink, InProcessProviderFuture,
    InProcessProviderOutcome, ModelProviderInvoker, PermissionDecision, PermissionPolicy,
    ProviderRequestIdentity, ProviderRequestIdentitySource, ProviderRoundPlan,
    ProviderRoundPlanContext, ProviderRoundPlanner, ProviderTurnEventReceiver,
    ProviderTurnEventSink, RegisteredTool, RuntimeError, RuntimeFuture, RuntimePermissionContext,
    RuntimePermissionRequest, ToolCatalog, ToolExecutionOutput, ToolResultPolicy,
    ToolResultTransform, ToolRoundObserver, ToolRoundState, ToolSource, UnifiedToolCatalog,
    in_process_provider_error,
};
pub use bcode_agent_runtime::{
    ArtifactCommitGuard, HostTurnEventSink, InvocationArtifactSink, InvocationCapabilities,
    InvocationCapabilityFuture, InvocationExchangeBroker, InvocationInputRouter, InvocationScope,
    InvocationServiceRouter, PreparationScope, ScopedTurnEvent, ToolAuthorizationCoordinator,
    ToolAuthorizationDecision, ToolAuthorizationRequest, ToolInvoker, TurnEventObservability,
    TurnEventPersistence, TurnEventSink,
};
#[cfg(feature = "daemon-client")]
pub use bcode_client::{
    BcodeClient, ClientConnection, ClientError, DaemonAvailability, SessionList,
};
pub use bcode_model::{
    CapabilityExecution, CapabilityFidelity, CapabilityMechanism, CapabilityScope,
    CapabilitySource, CapabilitySupport, ContentBlock as ModelContentBlock, MediaInputFeature,
    MessageRole, ModelCostEstimate, ModelFeatureSupport, ModelInfo, ModelList, ModelMessage,
    ModelMetadataSource, ModelParameterKey, ModelParameters, ModelPricingInfo, ModelPricingSource,
    ModelPricingUnit, ModelTokenPrice, ModelTurnRequest, NegotiatedFeatureSupport,
    PromptCacheFeature, ProviderCapabilities, ProviderError, ProviderErrorCategory,
    ProviderErrorSource, ProviderRequestContext, ProviderRequestExtension,
    ProviderRequestProjection, ProviderRetryHint, ProviderTurnEvent, RequestedModelFeature,
    RunTurnResponse, StopReason, StructuredOutputMode, StructuredOutputRequest, TokenUsage,
    ToolCall, ToolChoice, ToolChoiceMode, ToolResult, ToolResultContent,
};
#[cfg(feature = "evaluation")]
pub mod evaluation;
#[cfg(feature = "openai-compatible-provider")]
pub mod openai {
    //! Typed provider-specific options for the OpenAI-compatible provider.

    pub use bcode_openai_compatible_provider_plugin::{
        OpenAiPromptCacheRetention, OpenAiResponsesRequestOptions, OpenAiServiceTier,
        OpenAiTruncation,
    };
}
pub use bcode_tool::PreparedToolInvocation;
pub use bcode_tool::{
    ToolArtifactWriteRequest, ToolArtifactWriteResolution, ToolDefinition, ToolExchangeRequest,
    ToolExchangeResolution, ToolExchangeResponsePolicy, ToolExecutionOptions,
    ToolInvocationDescriptor, ToolInvocationInput, ToolInvocationInputResolution,
    ToolInvocationLifecycleEvent, ToolInvocationLifecycleStage, ToolInvocationResponse,
    ToolInvocationResult, ToolInvocationServiceRequest, ToolInvocationServiceResolution, ToolList,
    ToolPreparationRequest, ToolPreparationResponse,
};

/// Result alias for Bcode SDK operations.
pub type Result<T> = std::result::Result<T, BcodeError>;

/// Explicit selection overrides for Bcode's central configuration loader.
#[cfg(feature = "config")]
#[derive(Clone, Debug, Default)]
pub struct ConfiguredModelOptions {
    /// An exclusive local configuration file; absent uses normal Bcode configuration.
    pub config_path: Option<PathBuf>,
    /// Named model profile, resolved by Bcode.
    pub profile: Option<String>,
    /// Named configuration context.
    pub context: Option<String>,
    /// Model ID or centrally configured alias.
    pub model: Option<String>,
    /// Provider plugin ID.
    pub provider: Option<String>,
    /// Explicit configured authentication profile; replaces any selected auth pool.
    pub auth_profile: Option<String>,
    /// Provider-owned settings applied only to this SDK, never persisted to Bcode config.
    pub settings: BTreeMap<String, String>,
    /// Plugin configuration (by plugin ID) merged over each plugin's configured
    /// section for this SDK only, never persisted to Bcode config.
    pub plugin_config: BTreeMap<String, serde_json::Value>,
}

/// Secret-free local discovery. Does not load plugins, authenticate, or contact providers.
#[cfg(feature = "config")]
#[derive(Clone, Debug)]
pub struct ConfiguredModelDiscovery {
    /// Available model profiles in this configuration context.
    pub profiles: Vec<String>,
    /// Available named contexts.
    pub contexts: Vec<String>,
    /// Effective profile reference, if selected.
    pub profile: Option<String>,
    /// Effective normalized provider plugin ID.
    pub provider: Option<String>,
    /// Effective model ID after central alias/profile resolution.
    pub model: Option<String>,
    /// Bundled normalized model metadata for the resolved provider.
    pub models: Vec<bcode_model::ModelInfo>,
    /// Supported provider configuration discovery directory.
    pub provider_config_directory: PathBuf,
    /// Bcode user state root, not a declarative configuration path.
    pub state_directory: PathBuf,
}

#[cfg(feature = "config")]
impl ConfiguredModelOptions {
    fn selection(
        &self,
        config: &bcode_config::BcodeConfig,
    ) -> bcode_config::ResolvedModelSelection {
        let mut selection = if self.config_path.is_some()
            || self.profile.is_some()
            || self.context.is_some()
            || self.model.is_some()
            || self.provider.is_some()
            || self.auth_profile.is_some()
        {
            config.resolved_model_selection_with_environment(
                &bcode_config::ConfigEnvironmentSnapshot::new(BTreeMap::new(), PathBuf::from(".")),
            )
        } else {
            config.resolved_model_selection()
        };
        if let Some(profile) = &self.auth_profile {
            selection.auth_profile = config
                .active_context
                .as_deref()
                .and_then(|context| bcode_config::contexts::qualify(context, profile).ok())
                .or_else(|| Some(profile.clone()));
            selection.auth_pool = None;
        }
        selection
    }

    fn load(&self) -> Result<bcode_config::BcodeConfig> {
        use std::fmt::Write as _;
        let invalid = || {
            BcodeError::ProviderConfiguration(
                "invalid model selection; check config path, context, profile, model and provider"
                    .into(),
            )
        };
        if self
            .config_path
            .as_ref()
            .is_some_and(|path| !path.is_file())
        {
            return Err(invalid());
        }
        let mut overlay = String::new();
        if let Some(context) = &self.context {
            writeln!(
                overlay,
                "active_context = {}",
                serde_json::to_string(context).map_err(|_| invalid())?
            )
            .map_err(|_| invalid())?;
        }
        if self.profile.is_some() || self.model.is_some() || self.provider.is_some() {
            overlay.push_str("[model]\n");
            for (key, value) in [
                ("profile", &self.profile),
                ("model_id", &self.model),
                ("provider_plugin_id", &self.provider),
            ] {
                if let Some(value) = value {
                    if value.trim().is_empty() {
                        return Err(invalid());
                    }
                    writeln!(
                        overlay,
                        "{key} = {}",
                        serde_json::to_string(value).map_err(|_| invalid())?
                    )
                    .map_err(|_| invalid())?;
                }
            }
        }
        let mut overrides =
            bcode_config::ConfigLoadOverrides::from_env_with_cli(None, Some(overlay));
        if let Some(path) = &self.config_path {
            overrides.exclusive_config_path = Some(path.clone());
        }
        let mut config =
            bcode_config::load_config_with_overrides(&overrides).map_err(|_| invalid())?;
        if self
            .profile
            .as_ref()
            .is_some_and(|name| !config.model.profiles.contains_key(name))
        {
            return Err(invalid());
        }
        if let Some(model) = &self.model {
            config.model.model_id = Some(model.clone());
        }
        // Preserve the selected authentication profile while overriding its model through
        // the same central alias resolver. Never switch accounts as a side effect of a model choice.
        if let Some(model) = &self.model
            && let Some(profile) = config.model.profile.clone()
            && let Some(selected) = config.model.profiles.get_mut(&profile)
        {
            selected.model_id = Some(model.clone());
        }
        let resolved = self.selection(&config);
        if resolved
            .model_profile
            .as_ref()
            .is_some_and(|name| !config.model.profiles.contains_key(name))
        {
            return Err(invalid());
        }
        if self.context.as_ref().is_some_and(|context| {
            config
                .contexts
                .as_ref()
                .is_none_or(|contexts| !contexts.entries.contains_key(context))
        }) {
            return Err(invalid());
        }
        if self
            .provider
            .as_ref()
            .is_some_and(|provider| resolved.provider_plugin_id.as_ref() != Some(provider))
        {
            return Err(invalid());
        }
        self.validate_auth_selection(&config, &resolved)?;
        Ok(config)
    }

    /// Fingerprint effective configuration and normalized selection without exposing
    /// configuration contents, credentials, or provider-private data. This is a
    /// compatibility guard, not a durable configuration snapshot or authorization.
    /// [`Self::plugin_config`] is not part of the fingerprint.
    /// # Errors
    /// Returns a configuration error if loading, selection or serialization fails.
    pub fn configuration_fingerprint(&self) -> Result<String> {
        let config = self.load()?;
        let resolved = self.selection(&config);
        let mut hasher = Sha256::new();
        hasher.update(serde_json::to_vec(&config).map_err(|_| {
            BcodeError::ProviderConfiguration("configuration fingerprint unavailable".into())
        })?);
        hasher.update(format!("{resolved:?}"));
        hasher.update(serde_json::to_vec(&self.settings).map_err(|_| {
            BcodeError::ProviderConfiguration("configuration fingerprint unavailable".into())
        })?);
        Ok(hex::encode(hasher.finalize()))
    }

    /// Identify what the selected model depends on, so that work saved with it can be resumed
    /// after unrelated configuration changes; see [`bcode_config::BcodeConfig::model_identity`].
    /// [`Self::plugin_config`] is not part of it.
    /// # Errors
    /// Returns a configuration error if loading, selection or serialization fails.
    pub fn model_identity(&self) -> Result<bcode_config::ModelIdentity> {
        let config = self.load()?;
        let mut selection = self.selection(&config);
        selection.settings.extend(self.settings.clone());
        config
            .model_identity(&selection)
            .map_err(|_| BcodeError::ProviderConfiguration("model identity unavailable".into()))
    }

    fn validate_auth_selection(
        &self,
        config: &bcode_config::BcodeConfig,
        resolved: &bcode_config::ResolvedModelSelection,
    ) -> Result<()> {
        let invalid = || {
            BcodeError::ProviderConfiguration("authentication reference must name a configured profile owned by the selected provider".into())
        };
        if let Some(profile) = &self.auth_profile {
            let name = resolved.auth_profile.as_ref().ok_or_else(invalid)?;
            if profile.trim().is_empty() {
                return Err(invalid());
            }
            bcode_provider_auth::inspect_auth_selection(
                &bcode_provider_auth::ProviderRequestContextResolution {
                    config,
                    selection: resolved.clone(),
                },
            )
            .map_err(|_| invalid())?;
            let auth = config.auth.profiles.get(name);
            if auth.is_some_and(|auth| {
                auth.owner_plugin_id.as_ref() != resolved.provider_plugin_id.as_ref()
            }) {
                return Err(invalid());
            }
            if self.settings.contains_key("openai.base_url")
                && auth.is_none_or(|auth| auth.scheme.as_deref() != Some("api_key"))
            {
                return Err(BcodeError::ProviderConfiguration("custom endpoint requires an explicitly selected API-key auth profile; subscription/OAuth credentials cannot be redirected".into()));
            }
        } else if self.settings.contains_key("openai.base_url") {
            return Err(BcodeError::ProviderConfiguration(
                "custom endpoint requires an explicit configured API-key authentication profile"
                    .into(),
            ));
        }
        Ok(())
    }

    /// Inspect central configuration and bundled model metadata without provider requests.
    ///
    /// # Errors
    /// Returns a secret-safe configuration error when configuration cannot be loaded, the
    /// selection or its authentication reference is invalid, or the bundled model catalog is
    /// unavailable.
    pub fn discover(&self) -> Result<ConfiguredModelDiscovery> {
        let config = self.load()?;
        let resolved = self.selection(&config);
        let catalog = bcode_model_catalog::ModelCatalog::load_bundled().map_err(|_| {
            BcodeError::ProviderConfiguration("bundled model catalog unavailable".into())
        })?;
        let configured_catalog_provider = configured_catalog_provider(&config, &resolved);
        let catalog_provider = resolved
            .settings
            .get(bcode_model::CATALOG_PROVIDER_ID_SETTING)
            .map(String::as_str)
            .or(configured_catalog_provider.as_deref())
            .or(resolved.provider_plugin_id.as_deref());
        let mut models = catalog_provider.map_or_else(Vec::new, |provider| {
            let configured = config
                .model
                .profiles
                .keys()
                .filter_map(|profile| config.resolved_model_profile(profile))
                .filter(|profile| profile.provider_plugin_id == resolved.provider_plugin_id)
                .filter_map(|profile| profile.model_id)
                .chain(resolved.model_id.clone())
                .collect();
            let mut models = catalog.provider_models_as_model_info(provider);
            catalog.keep_deprecated_models(provider, &mut models, &configured);
            models
        });
        // Configured profiles are additional centrally resolved local choices, not inferred
        // from provider config filenames. Unknown capability claims remain unknown.
        for profile in config.model.profiles.keys() {
            if let Some(candidate) = config.resolved_model_profile(profile)
                && candidate.provider_plugin_id == resolved.provider_plugin_id
                && let Some(id) = candidate.model_id
                && !models.iter().any(|model| model.model_id == id)
            {
                models.push(bcode_model::ModelInfo {
                    model_id: id,
                    display_name: config
                        .model
                        .profiles
                        .get(profile)
                        .and_then(|entry| entry.display_name.clone())
                        .unwrap_or_else(|| profile.clone()),
                    is_default: false,
                    context_window: None,
                    max_output_tokens: None,
                    max_image_input_base64_bytes: None,
                    capabilities: Vec::new(),
                    feature_support: bcode_model::ModelFeatureSupport::default(),
                    reasoning: None,
                    cache: bcode_model::ModelCacheInfo::default(),
                    metadata_source: None,
                    pricing: None,
                    api_surface: None,
                    visibility: bcode_model::ModelVisibility::default(),
                });
            }
        }
        Ok(ConfiguredModelDiscovery {
            profiles: config.model.profiles.keys().cloned().collect(),
            contexts: config.contexts.as_ref().map_or_else(Vec::new, |contexts| {
                contexts.entries.keys().cloned().collect()
            }),
            profile: resolved.model_profile,
            provider: resolved.provider_plugin_id,
            model: resolved.model_id,
            models,
            provider_config_directory: bcode_config::config_launch_context(std::path::Path::new(
                ".",
            ))
            .provider_config_directory,
            state_directory: bcode_config::default_state_dir(),
        })
    }
}

// Catalog identity comes only from the selected declarative auth references. This reads
// metadata, not credentials, and never scans unrelated accounts or guesses from URLs.
#[cfg(feature = "config")]
fn configured_catalog_provider(
    config: &bcode_config::BcodeConfig,
    selection: &bcode_config::ResolvedModelSelection,
) -> Option<String> {
    if let Some(name) = &selection.auth_profile {
        return config
            .auth
            .profiles
            .get(name)
            .and_then(|profile| profile.provider_id.clone());
    }
    if let Some(name) = &selection.auth_pool {
        let pool = config.auth.pools.get(name)?;
        if let Some(provider) = &pool.automatic_provider {
            return Some(provider.clone());
        }
        let identities: BTreeSet<&str> = pool
            .profiles
            .iter()
            .map(|name| config.auth.profiles.get(name)?.provider_id.as_deref())
            .collect::<Option<_>>()?;
        if identities.len() == 1 {
            return identities.first().map(|provider| (*provider).to_owned());
        }
        return None;
    }
    let provider = selection.provider_plugin_id.as_ref()?;
    let binding = config.auth.bindings.get(provider)?;
    config
        .auth
        .profiles
        .get(binding.profile.as_ref().unwrap_or(provider))?
        .provider_id
        .clone()
}

/// Provider/model selector used by ergonomic SDK helpers and builders.
///
/// A selector can hold just a model ID (`"gpt-4o-mini"`) or a provider-qualified model string
/// (`"provider:model"`). In embedded plugin mode the provider component maps to the provider
/// plugin ID used by [`AgentBuilder::provider_plugin`].
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct ModelSelector {
    provider_plugin_id: Option<String>,
    model_id: String,
}

impl ModelSelector {
    /// Create a selector for an unqualified model ID.
    #[must_use]
    pub fn new(model_id: impl Into<String>) -> Self {
        Self {
            provider_plugin_id: None,
            model_id: model_id.into(),
        }
    }

    /// Create a selector for an explicit provider plugin ID and model ID.
    #[must_use]
    pub fn with_provider(
        provider_plugin_id: impl Into<String>,
        model_id: impl Into<String>,
    ) -> Self {
        Self {
            provider_plugin_id: Some(provider_plugin_id.into()),
            model_id: model_id.into(),
        }
    }

    /// Parse either `model` or `provider:model` selector text.
    ///
    /// The text is split at its first `:`, so use [`Self::new`] or [`Self::with_provider`] for
    /// model IDs that contain one.
    #[must_use]
    pub fn from_text(selector: impl AsRef<str>) -> Self {
        let selector = selector.as_ref();
        selector.split_once(':').map_or_else(
            || Self::new(selector),
            |(provider_plugin_id, model_id)| Self::with_provider(provider_plugin_id, model_id),
        )
    }

    /// Return the provider plugin ID when the selector is provider-qualified.
    #[must_use]
    pub fn provider_plugin_id(&self) -> Option<&str> {
        self.provider_plugin_id.as_deref()
    }

    /// Return the selected model ID.
    #[must_use]
    pub fn model_id(&self) -> &str {
        &self.model_id
    }
}

impl From<&str> for ModelSelector {
    fn from(value: &str) -> Self {
        Self::from_text(value)
    }
}

impl From<String> for ModelSelector {
    fn from(value: String) -> Self {
        Self::from_text(value)
    }
}

/// Configurable retry policy for provider invocation failures.
///
/// The policy retries only provider-originated failures. Cancellation, timeout, tool, permission,
/// host-extension, and validation failures remain terminal. Each retry passes through the runtime's
/// canonical cancellation boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetryPolicy {
    max_retries: u32,
    base_delay: Duration,
    max_delay: Duration,
    jitter_millis: u64,
    normalized_only: bool,
}

impl RetryPolicy {
    /// Create a retry policy with a maximum retry count and fixed delay.
    #[must_use]
    pub const fn new(max_retries: u32, delay: Duration) -> Self {
        Self {
            max_retries,
            base_delay: delay,
            max_delay: delay,
            jitter_millis: 0,
            normalized_only: false,
        }
    }

    /// Require a normalized retryable provider failure; opaque invocation failures stay terminal.
    ///
    /// Only rate-limit, network, timeout, provider-internal, and overload failures are retried. A
    /// provider retry hint longer than the maximum delay ends retrying.
    #[must_use]
    pub const fn normalized_only(mut self) -> Self {
        self.normalized_only = true;
        self
    }

    /// Configure exponential backoff capped at `max_delay`.
    ///
    /// A provider retry hint also lengthens the delay. Without [`Self::normalized_only`], a hint
    /// beyond the cap is shortened to it.
    #[must_use]
    pub const fn with_max_delay(mut self, max_delay: Duration) -> Self {
        self.max_delay = max_delay;
        self
    }

    /// Configure deterministic bounded jitter in milliseconds.
    ///
    /// Jitter is derived from request identity and attempt, requiring no RNG/global state.
    /// It never extends a delay past the maximum, so it has no effect unless
    /// [`Self::with_max_delay`] leaves headroom. It is ignored with [`Self::normalized_only`].
    #[must_use]
    pub const fn with_jitter_millis(mut self, jitter_millis: u64) -> Self {
        self.jitter_millis = jitter_millis;
        self
    }

    /// Return the maximum number of retries after the initial attempt.
    #[must_use]
    pub const fn max_retries(self) -> u32 {
        self.max_retries
    }

    /// Return the base delay before the first retry.
    ///
    /// Later delays can be longer when [`Self::with_max_delay`] raises the cap.
    #[must_use]
    pub const fn delay(self) -> Duration {
        self.base_delay
    }

    fn retry_delay(&self, context: &ProviderRoundPlanContext<'_>) -> Duration {
        let exponent = context.attempt.saturating_sub(1).min(31);
        let multiplier = 1_u32 << exponent;
        let backoff = self
            .base_delay
            .checked_mul(multiplier)
            .unwrap_or(self.max_delay)
            .min(self.max_delay);
        let hinted = provider_retry_delay(context.previous_failure).unwrap_or(Duration::ZERO);
        let floor = backoff.max(hinted).min(self.max_delay);
        let jitter_bound = self.jitter_millis.min(
            u64::try_from(self.max_delay.saturating_sub(floor).as_millis()).unwrap_or(u64::MAX),
        );
        if jitter_bound == 0 {
            return floor;
        }
        let mut hasher = Sha256::new();
        hasher.update(context.proposed_request.model_id.as_bytes());
        hasher.update(
            context
                .proposed_request
                .provider_plugin_id
                .as_deref()
                .unwrap_or_default()
                .as_bytes(),
        );
        hasher.update(context.attempt.to_le_bytes());
        let digest = hasher.finalize();
        let jitter = u64::from_le_bytes(digest[..8].try_into().expect("SHA-256 has eight bytes"))
            % jitter_bound.saturating_add(1);
        floor + Duration::from_millis(jitter)
    }
}

fn provider_retry_delay(failure: Option<&RuntimeError>) -> Option<Duration> {
    let RuntimeError::Provider { error, .. } = failure? else {
        return None;
    };
    let hint = error.retry.as_ref()?;
    let relative = hint.retry_after_ms.map(Duration::from_millis);
    let absolute = hint.retry_at_unix.map(|retry_at| {
        let now = switchy::time::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |duration| duration.as_secs());
        Duration::from_secs(retry_at.saturating_sub(now))
    });
    match (relative, absolute) {
        (Some(relative), Some(absolute)) => Some(relative.max(absolute)),
        (Some(delay), None) | (None, Some(delay)) => Some(delay),
        (None, None) => None,
    }
}

fn retryable_provider_failure(failure: &RuntimeError) -> bool {
    match failure {
        RuntimeError::ProviderInvocation(_) => true,
        RuntimeError::Provider { error, .. } => error.retryable,
        _ => false,
    }
}

fn fallbackable_provider_failure(failure: &RuntimeError) -> bool {
    match failure {
        RuntimeError::ProviderInvocation(_) => true,
        RuntimeError::Provider { error, .. } => matches!(
            error.category,
            ProviderErrorCategory::RateLimit
                | ProviderErrorCategory::Network
                | ProviderErrorCategory::Timeout
                | ProviderErrorCategory::ModelNotFound
                | ProviderErrorCategory::UnsupportedFeature
                | ProviderErrorCategory::ProviderInternal
                | ProviderErrorCategory::Overloaded
        ),
        _ => false,
    }
}

impl ProviderRoundPlanner for RetryPolicy {
    fn plan_round<'a>(
        &'a self,
        context: ProviderRoundPlanContext<'a>,
    ) -> RuntimeFuture<'a, ProviderRoundPlan> {
        Box::pin(async move {
            let Some(failure) = context.previous_failure else {
                return Ok(ProviderRoundPlan::Proceed {
                    request: context.proposed_request.clone(),
                });
            };
            if self.normalized_only {
                let delay = match failure {
                    RuntimeError::Provider { error, .. } => {
                        bcode_model_provider_runtime::normalized_retry_delay(
                            error,
                            context.attempt,
                            self.max_retries,
                            self.base_delay,
                            self.max_delay,
                            std::time::SystemTime::now(),
                        )
                    }
                    _ => None,
                };
                return Ok(
                    delay.map_or(ProviderRoundPlan::Fail { error: None }, |delay| {
                        ProviderRoundPlan::RetryAfter {
                            request: context.proposed_request.clone(),
                            delay,
                        }
                    }),
                );
            }
            let retryable = retryable_provider_failure(failure);
            Ok(if retryable && context.attempt <= self.max_retries {
                ProviderRoundPlan::RetryAfter {
                    request: context.proposed_request.clone(),
                    delay: self.retry_delay(&context),
                }
            } else {
                ProviderRoundPlan::Fail { error: None }
            })
        })
    }
}

/// Ordered fallback provider/model policy for provider invocation failures.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FallbackPolicy {
    fallbacks: Vec<ModelSelector>,
}

impl FallbackPolicy {
    /// Create an empty fallback policy.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Append a provider/model fallback.
    ///
    /// A fallback replaces both the provider and the model; an unqualified selector clears the
    /// provider. Only rate-limit, network, timeout, model-not-found, unsupported-feature,
    /// provider-internal, overload, and opaque invocation failures move on to a fallback.
    #[must_use]
    pub fn fallback(mut self, selector: impl Into<ModelSelector>) -> Self {
        self.fallbacks.push(selector.into());
        self
    }

    /// Return configured fallbacks in attempt order.
    #[must_use]
    pub fn fallbacks(&self) -> &[ModelSelector] {
        &self.fallbacks
    }
}

impl ProviderRoundPlanner for FallbackPolicy {
    fn plan_round<'a>(
        &'a self,
        context: ProviderRoundPlanContext<'a>,
    ) -> RuntimeFuture<'a, ProviderRoundPlan> {
        Box::pin(async move {
            let Some(failure) = context.previous_failure else {
                return Ok(ProviderRoundPlan::Proceed {
                    request: context.proposed_request.clone(),
                });
            };
            if !fallbackable_provider_failure(failure) {
                return Ok(ProviderRoundPlan::Fail { error: None });
            }
            let fallback_index = context.attempt.saturating_sub(1) as usize;
            let Some(selector) = self.fallbacks.get(fallback_index) else {
                return Ok(ProviderRoundPlan::Fail { error: None });
            };
            let mut request = context.proposed_request.clone();
            request.provider_plugin_id = selector.provider_plugin_id().map(str::to_string);
            request.model_id = selector.model_id().to_string();
            Ok(ProviderRoundPlan::RetryAfter {
                request,
                delay: Duration::ZERO,
            })
        })
    }
}

/// Application-owned error returned by a typed tool handler.
///
/// `message` and `details` are application-visible through the structured invocation result.
/// Only `model_message` is sent back to the model, so applications can avoid exposing internal or
/// sensitive error details accidentally.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolApplicationError<D = serde_json::Value> {
    /// Stable application-defined error code.
    pub code: String,
    /// Detailed application-visible error message.
    pub message: String,
    /// Explicitly safe model-visible error message.
    pub model_message: String,
    /// Typed application-owned diagnostic details.
    pub details: D,
    /// Whether retrying the tool operation may succeed.
    pub retryable: bool,
}

impl<D> ToolApplicationError<D> {
    /// Create a non-retryable typed application error.
    #[must_use]
    pub fn new(
        code: impl Into<String>,
        message: impl Into<String>,
        model_message: impl Into<String>,
        details: D,
    ) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            model_message: model_message.into(),
            details,
            retryable: false,
        }
    }

    /// Mark whether retrying may succeed.
    #[must_use]
    pub const fn retryable(mut self, retryable: bool) -> Self {
        self.retryable = retryable;
        self
    }
}

/// Per-call context supplied to asynchronous typed tools.
///
/// State is available only when the application explicitly supplies it during registration.
#[derive(Debug, Clone)]
pub struct TypedToolContext<S> {
    scope: InvocationScope,
    state: Arc<S>,
    lifecycle_sequence: Arc<AtomicU64>,
}

impl<S> TypedToolContext<S> {
    fn new(scope: InvocationScope, state: Arc<S>) -> Self {
        Self {
            scope,
            state,
            lifecycle_sequence: Arc::new(AtomicU64::new(1)),
        }
    }

    /// Return the canonical invocation ID.
    #[must_use]
    pub fn invocation_id(&self) -> &str {
        self.scope.invocation_id()
    }

    /// Return explicitly supplied application state.
    #[must_use]
    pub fn state(&self) -> &S {
        &self.state
    }

    /// Return cancellation shared with the parent model/tool turn.
    #[must_use]
    pub fn cancellation(&self) -> CancellationToken {
        self.scope.cancellation()
    }

    /// Return whether cancellation has been requested or normal output has closed.
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        !self.scope.accepts_work()
    }

    /// Publish a typed, ordered progress event through the canonical invocation event stream.
    ///
    /// # Errors
    ///
    /// Returns an error when `metadata` cannot be serialized.
    /// `Ok(false)` means the event was not accepted.
    pub fn report_progress<M>(
        &self,
        message: impl Into<String>,
        metadata: M,
    ) -> std::result::Result<bool, serde_json::Error>
    where
        M: Serialize,
    {
        let event = ToolInvocationLifecycleEvent {
            invocation_id: self.invocation_id().to_string(),
            sequence: self.lifecycle_sequence.fetch_add(1, Ordering::Relaxed),
            stage: ToolInvocationLifecycleStage::Progress,
            message: Some(message.into()),
            metadata: serde_json::to_value(metadata)?,
        };
        Ok(self.scope.emit_lifecycle(event))
    }
}

/// Model-callable inline tool definition derived from Rust input/output types.
///
/// `I` supplies the provider-visible JSON Schema and is deserialized before the handler runs. `O`
/// is serialized into both the model-visible output and structured tool result. Use
/// [`AgentBuilder::typed_tool`] to register the completed definition.
#[derive(Debug, Clone)]
pub struct TypedTool<I, O> {
    definition: ToolDefinition,
    policy_preparation: ToolPolicyPreparation,
    _types: std::marker::PhantomData<fn(I) -> O>,
}

impl<I, O> TypedTool<I, O>
where
    I: schemars::JsonSchema,
{
    /// Create a read-only typed tool that does not require permission.
    ///
    /// # Panics
    ///
    /// Panics only if schemars emits a schema that cannot be represented as JSON.
    #[must_use]
    pub fn new(name: impl Into<String>, description: impl Into<String>) -> Self {
        Self {
            definition: ToolDefinition {
                name: name.into(),
                description: description.into(),
                input_schema: serde_json::to_value(schemars::schema_for!(I))
                    .expect("schemars tool input schema should serialize to JSON"),
            },
            policy_preparation: ToolPolicyPreparation::read_only(),
            _types: std::marker::PhantomData,
        }
    }

    /// Configure the owner-produced policy operation for preparation.
    #[must_use]
    pub fn policy_operation(mut self, operation: ToolPolicyOperation) -> Self {
        self.policy_preparation.operation = operation;
        self
    }

    /// Configure whether the tool requires permission before execution.
    #[must_use]
    pub const fn requires_permission(mut self, requires_permission: bool) -> Self {
        self.policy_preparation.requires_permission = requires_permission;
        self
    }

    /// Configure owner-produced policy identity for this inline tool.
    #[must_use]
    pub fn policy(mut self, identity: ToolPolicyIdentity) -> Self {
        self.policy_preparation.identity = identity;
        self
    }

    /// Return the generated tool definition.
    #[must_use]
    pub const fn definition(&self) -> &ToolDefinition {
        &self.definition
    }
}

/// Builder for text-generation requests.
///
/// This is the builder-first API for text generation. Thin helper functions such as
/// [`generate_text`] delegate to this type.
#[derive(Debug, Clone)]
pub struct GenerateTextBuilder {
    agent: AgentBuilder,
    prompt: String,
    messages: Vec<ModelMessage>,
    cancellation: CancellationToken,
}

impl Default for GenerateTextBuilder {
    fn default() -> Self {
        Self::from_agent(Agent::builder())
    }
}

impl GenerateTextBuilder {
    /// Create a request builder using an already initialized agent builder.
    ///
    /// This preserves its configuration without allocating a default session identity or
    /// reading the process working directory. Use [`AgentBuilder::from_context`] for explicit
    /// initialization; provider request identities and execution effects remain separately configured.
    #[must_use]
    pub fn from_agent(agent: AgentBuilder) -> Self {
        Self {
            agent,
            prompt: String::new(),
            messages: Vec::new(),
            cancellation: CancellationToken::new(),
        }
    }

    /// Create a text-generation builder with default agent settings.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Configure advanced agent behavior for this request.
    ///
    /// The callback exposes the complete [`AgentBuilder`] for tools, hooks, policy, provider
    /// context, plugin runtime, execution options, and other advanced settings.
    #[must_use]
    pub fn configure_agent<F>(mut self, configure: F) -> Self
    where
        F: FnOnce(AgentBuilder) -> AgentBuilder,
    {
        self.agent = configure(self.agent);
        self
    }

    /// Configure the user prompt.
    #[must_use]
    pub fn prompt(mut self, prompt: impl Into<String>) -> Self {
        self.prompt = prompt.into();
        self
    }

    /// Configure provider/model selection.
    #[must_use]
    pub fn model(mut self, model: impl Into<ModelSelector>) -> Self {
        self.agent = self.agent.model_selector(model);
        self
    }

    /// Configure the system prompt.
    #[must_use]
    pub fn system(mut self, system_prompt: impl Into<String>) -> Self {
        self.agent = self.agent.system(system_prompt);
        self
    }

    /// Configure prior conversation messages.
    #[must_use]
    pub fn messages(mut self, messages: Vec<ModelMessage>) -> Self {
        self.messages = messages;
        self
    }

    /// Append one prior conversation message.
    #[must_use]
    pub fn message(mut self, message: ModelMessage) -> Self {
        self.messages.push(message);
        self
    }

    /// Configure model parameters.
    #[must_use]
    pub fn parameters(mut self, parameters: ModelParameters) -> Self {
        self.agent = self.agent.parameters(parameters);
        self
    }

    /// Add one metadata key/value pair sent to providers.
    #[must_use]
    pub fn metadata(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.agent = self.agent.metadata(key, value);
        self
    }

    /// Configure turn timeout.
    #[must_use]
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.agent = self.agent.timeout(timeout);
        self
    }

    /// Configure cancellation for this request.
    #[must_use]
    pub fn cancellation(mut self, cancellation: CancellationToken) -> Self {
        self.cancellation = cancellation;
        self
    }

    /// Configure how inline tool handler failures affect provider/tool loops.
    #[must_use]
    pub fn tool_failure_policy(mut self, policy: ToolFailurePolicy) -> Self {
        self.agent = self.agent.tool_failure_policy(policy);
        self
    }

    /// Configure provider-neutral model tool-choice behavior.
    #[must_use]
    pub fn tool_choice(mut self, choice: ToolChoice) -> Self {
        self.agent = self.agent.tool_choice(choice);
        self
    }

    /// Configure maximum tool rounds.
    #[must_use]
    pub fn max_tool_rounds(mut self, max_tool_rounds: u32) -> Self {
        self.agent = self.agent.max_tool_rounds(max_tool_rounds);
        self
    }

    /// Configure maximum consecutive semantically identical tool-call batches.
    #[must_use]
    pub fn max_repeated_tool_batches(mut self, limit: u32) -> Self {
        self.agent = self.agent.max_repeated_tool_batches(limit);
        self
    }

    /// Configure an application-owned successful-loop stop condition.
    #[must_use]
    pub fn stop_when(mut self, condition: impl AgentLoopStopCondition + 'static) -> Self {
        self.agent = self.agent.stop_when(condition);
        self
    }

    /// Register a typed inline SDK tool for this text-generation request.
    #[must_use]
    pub fn typed_tool<I, O, F>(mut self, tool: TypedTool<I, O>, handler: F) -> Self
    where
        I: DeserializeOwned + schemars::JsonSchema + Send + 'static,
        O: Serialize + Send + 'static,
        F: Fn(I) -> std::result::Result<O, String> + Send + Sync + 'static,
    {
        self.agent = self.agent.typed_tool(tool, handler);
        self
    }

    /// Register an explicitly read-only inline SDK tool for this text-generation request.
    #[must_use]
    pub fn inline_tool<F>(mut self, definition: ToolDefinition, handler: F) -> Self
    where
        F: Fn(ToolInvocationDescriptor) -> std::result::Result<ToolInvocationResponse, String>
            + Send
            + Sync
            + 'static,
    {
        self.agent = self.agent.inline_tool(definition, handler);
        self
    }

    /// Register a plugin-backed tool definition for this text-generation request.
    #[must_use]
    pub fn plugin_tool(mut self, definition: ToolDefinition, plugin_id: impl Into<String>) -> Self {
        self.agent = self.agent.plugin_tool(definition, plugin_id);
        self
    }

    /// Configure ordered provider/model fallbacks for provider-originated failures.
    ///
    /// Replaces a configured [`Self::retry_policy`].
    #[must_use]
    pub fn fallback_policy(mut self, policy: FallbackPolicy) -> Self {
        self.agent = self.agent.fallback_policy(policy);
        self
    }

    /// Configure bounded retries for provider-originated failures.
    ///
    /// Replaces a configured [`Self::fallback_policy`].
    #[must_use]
    pub fn retry_policy(mut self, policy: RetryPolicy) -> Self {
        self.agent = self.agent.retry_policy(policy);
        self
    }

    /// Configure an application-owned response cache for this text-generation request.
    #[must_use]
    pub fn response_cache(mut self, cache: Arc<dyn ModelResponseCache>) -> Self {
        self.agent = self.agent.response_cache(cache);
        self
    }

    /// Append model request/response middleware for this text-generation request.
    #[must_use]
    pub fn middleware_layer<M>(mut self, middleware: M) -> Self
    where
        M: ModelMiddleware + 'static,
    {
        self.agent = self.agent.middleware_layer(middleware);
        self
    }

    /// Run the request with a caller-supplied provider.
    ///
    /// # Errors
    ///
    /// Returns an error when provider invocation fails, cancellation is requested, the turn times
    /// out, or the provider reports an error.
    pub async fn run<P>(self, provider: &mut P) -> Result<GenerateTextResponse>
    where
        P: ModelProviderInvoker,
    {
        let agent = self.agent.build();
        Box::pin(agent.generate_text_with_provider_with_options(
            provider,
            self.prompt,
            None,
            self.messages,
            self.cancellation,
        ))
        .await
    }
}

/// Start building a text-generation request.
#[must_use]
pub fn generate_text_builder() -> GenerateTextBuilder {
    GenerateTextBuilder::new()
}

/// Builder for streaming text-generation requests.
///
/// This is the builder-first API for streaming text. Thin helper functions such as
/// [`stream_text`] delegate to this type.
#[derive(Debug, Clone)]
pub struct StreamTextBuilder {
    agent: AgentBuilder,
    prompt: String,
    messages: Vec<ModelMessage>,
    cancellation: CancellationToken,
}

impl Default for StreamTextBuilder {
    fn default() -> Self {
        Self::from_agent(Agent::builder())
    }
}

impl StreamTextBuilder {
    /// Create a streaming request builder using an already initialized agent builder.
    ///
    /// Like [`GenerateTextBuilder::from_agent`], this avoids default agent initialization.
    #[must_use]
    pub fn from_agent(agent: AgentBuilder) -> Self {
        Self {
            agent,
            prompt: String::new(),
            messages: Vec::new(),
            cancellation: CancellationToken::new(),
        }
    }

    /// Create a streaming text builder with default agent settings.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Configure advanced agent behavior for this request.
    ///
    /// The callback exposes the complete [`AgentBuilder`] for tools, hooks, policy, provider
    /// context, plugin runtime, execution options, and other advanced settings.
    #[must_use]
    pub fn configure_agent<F>(mut self, configure: F) -> Self
    where
        F: FnOnce(AgentBuilder) -> AgentBuilder,
    {
        self.agent = configure(self.agent);
        self
    }

    /// Configure the user prompt.
    #[must_use]
    pub fn prompt(mut self, prompt: impl Into<String>) -> Self {
        self.prompt = prompt.into();
        self
    }

    /// Configure provider/model selection.
    #[must_use]
    pub fn model(mut self, model: impl Into<ModelSelector>) -> Self {
        self.agent = self.agent.model_selector(model);
        self
    }

    /// Configure the system prompt.
    #[must_use]
    pub fn system(mut self, system_prompt: impl Into<String>) -> Self {
        self.agent = self.agent.system(system_prompt);
        self
    }

    /// Configure prior conversation messages.
    #[must_use]
    pub fn messages(mut self, messages: Vec<ModelMessage>) -> Self {
        self.messages = messages;
        self
    }

    /// Append one prior conversation message.
    #[must_use]
    pub fn message(mut self, message: ModelMessage) -> Self {
        self.messages.push(message);
        self
    }

    /// Configure model parameters.
    #[must_use]
    pub fn parameters(mut self, parameters: ModelParameters) -> Self {
        self.agent = self.agent.parameters(parameters);
        self
    }

    /// Add one metadata key/value pair sent to providers.
    #[must_use]
    pub fn metadata(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.agent = self.agent.metadata(key, value);
        self
    }

    /// Configure turn timeout.
    #[must_use]
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.agent = self.agent.timeout(timeout);
        self
    }

    /// Configure cancellation for this request.
    #[must_use]
    pub fn cancellation(mut self, cancellation: CancellationToken) -> Self {
        self.cancellation = cancellation;
        self
    }

    /// Configure how inline tool handler failures affect provider/tool loops.
    #[must_use]
    pub fn tool_failure_policy(mut self, policy: ToolFailurePolicy) -> Self {
        self.agent = self.agent.tool_failure_policy(policy);
        self
    }

    /// Configure provider-neutral model tool-choice behavior.
    #[must_use]
    pub fn tool_choice(mut self, choice: ToolChoice) -> Self {
        self.agent = self.agent.tool_choice(choice);
        self
    }

    /// Configure maximum tool rounds.
    #[must_use]
    pub fn max_tool_rounds(mut self, max_tool_rounds: u32) -> Self {
        self.agent = self.agent.max_tool_rounds(max_tool_rounds);
        self
    }

    /// Configure maximum consecutive semantically identical tool-call batches.
    #[must_use]
    pub fn max_repeated_tool_batches(mut self, limit: u32) -> Self {
        self.agent = self.agent.max_repeated_tool_batches(limit);
        self
    }

    /// Configure an application-owned successful-loop stop condition.
    #[must_use]
    pub fn stop_when(mut self, condition: impl AgentLoopStopCondition + 'static) -> Self {
        self.agent = self.agent.stop_when(condition);
        self
    }

    /// Register a typed inline SDK tool for this streaming request.
    #[must_use]
    pub fn typed_tool<I, O, F>(mut self, tool: TypedTool<I, O>, handler: F) -> Self
    where
        I: DeserializeOwned + schemars::JsonSchema + Send + 'static,
        O: Serialize + Send + 'static,
        F: Fn(I) -> std::result::Result<O, String> + Send + Sync + 'static,
    {
        self.agent = self.agent.typed_tool(tool, handler);
        self
    }

    /// Register an explicitly read-only inline SDK tool for this streaming request.
    #[must_use]
    pub fn inline_tool<F>(mut self, definition: ToolDefinition, handler: F) -> Self
    where
        F: Fn(ToolInvocationDescriptor) -> std::result::Result<ToolInvocationResponse, String>
            + Send
            + Sync
            + 'static,
    {
        self.agent = self.agent.inline_tool(definition, handler);
        self
    }

    /// Register a plugin-backed tool definition for this streaming request.
    #[must_use]
    pub fn plugin_tool(mut self, definition: ToolDefinition, plugin_id: impl Into<String>) -> Self {
        self.agent = self.agent.plugin_tool(definition, plugin_id);
        self
    }

    /// Configure ordered provider/model fallbacks for this streaming request.
    ///
    /// Replaces a configured [`Self::retry_policy`].
    #[must_use]
    pub fn fallback_policy(mut self, policy: FallbackPolicy) -> Self {
        self.agent = self.agent.fallback_policy(policy);
        self
    }

    /// Configure bounded cancellation-aware retries for this streaming request.
    ///
    /// Replaces a configured [`Self::fallback_policy`].
    #[must_use]
    pub fn retry_policy(mut self, policy: RetryPolicy) -> Self {
        self.agent = self.agent.retry_policy(policy);
        self
    }

    /// Append model request/response middleware for this streaming request.
    ///
    /// Request middleware runs before provider startup. Response middleware runs on the terminal
    /// response without buffering or rewriting already emitted deltas.
    #[must_use]
    pub fn middleware_layer<M>(mut self, middleware: M) -> Self
    where
        M: ModelMiddleware + 'static,
    {
        self.agent = self.agent.middleware_layer(middleware);
        self
    }

    /// Run the request with a caller-supplied provider.
    ///
    /// # Panics
    ///
    /// Panics when called outside a Tokio runtime.
    #[must_use]
    pub fn run<P>(self, provider: P) -> TextStream
    where
        P: ModelProviderInvoker + 'static,
    {
        let agent = self.agent.build();
        let request = agent.turn_request_with_messages_and_cancellation(
            self.prompt,
            self.messages,
            self.cancellation,
        );
        let stream = TextStream::start(&agent, provider, request);
        drop(agent);
        stream
    }
}

/// Start building a streaming text request.
#[must_use]
pub fn stream_text_builder() -> StreamTextBuilder {
    StreamTextBuilder::new()
}

/// Item produced by the high-level text stream.
#[derive(Debug)]
pub enum TextStreamItem {
    /// Normalized provider/runtime event.
    Event(AgentEvent),
    /// Non-runtime scoped event from tool invocation lifecycle or renderer-neutral contributions.
    ScopedEvent(ScopedTurnEvent),
    /// Final response after response middleware and after-model hooks complete.
    Finished(GenerateTextResponse),
    /// SDK or runtime error that terminated the stream.
    Error(BcodeError),
}

struct TextStreamFinalizer {
    request: AgentTurnRequest,
    context: ModelCallContext,
    middleware: ModelMiddlewareStack,
    hooks: AgentHooks,
    model_pricing: Option<ModelPricingInfo>,
}

pin_project! {
    /// High-level text stream with SDK middleware, hooks, tools, and retry/fallback semantics.
    ///
    /// This adapts the canonical scoped provider/tool stream. Runtime events remain available as
    /// [`TextStreamItem::Event`], while invocation lifecycle and contribution events are retained
    /// as [`TextStreamItem::ScopedEvent`]. Configured response caches are deliberately bypassed
    /// because replaying a completed response cannot reproduce trustworthy stream timing or tool
    /// lifecycle.
    pub struct TextStream {
        #[pin]
        stream: Option<ScopedAgentStream>,
    }
}

impl fmt::Debug for TextStream {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("TextStream")
            .field("active", &self.stream.is_some())
            .finish_non_exhaustive()
    }
}

impl TextStream {
    /// Request cancellation while retaining terminal-outcome observation.
    ///
    /// This is idempotent and does not acknowledge provider resource release.
    pub fn cancel(&self) {
        if let Some(stream) = &self.stream {
            stream.cancel();
        }
    }

    fn start<P>(agent: &Agent, provider: P, request: AgentTurnRequest) -> Self
    where
        P: ModelProviderInvoker + 'static,
    {
        Self {
            stream: Some(agent.stream_request(provider, request)),
        }
    }

    /// Receive the next high-level text stream item.
    ///
    /// This convenience method is equivalent to `futures::StreamExt::next` and does not require
    /// importing the extension trait.
    pub async fn next(&mut self) -> Option<TextStreamItem> {
        let item = self.stream.as_mut()?.next().await?;
        let terminal = matches!(
            item,
            ScopedAgentStreamItem::Finished(_) | ScopedAgentStreamItem::Error(_)
        );
        let item = text_stream_item(item);
        if terminal {
            self.stream = None;
        }
        Some(item)
    }
}

impl Stream for TextStream {
    type Item = TextStreamItem;

    fn poll_next(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let mut this = self.project();
        let item = match this.stream.as_mut().as_pin_mut() {
            Some(stream) => match stream.poll_next(context) {
                Poll::Ready(Some(item)) => item,
                Poll::Ready(None) => return Poll::Ready(None),
                Poll::Pending => return Poll::Pending,
            },
            None => return Poll::Ready(None),
        };
        let terminal = matches!(
            item,
            ScopedAgentStreamItem::Finished(_) | ScopedAgentStreamItem::Error(_)
        );
        let item = text_stream_item(item);
        if terminal {
            this.stream.set(None);
        }
        Poll::Ready(Some(item))
    }
}

fn text_stream_item(item: ScopedAgentStreamItem) -> TextStreamItem {
    match item {
        ScopedAgentStreamItem::Event(ScopedTurnEvent::Runtime(event)) => {
            TextStreamItem::Event(event)
        }
        ScopedAgentStreamItem::Event(event) => TextStreamItem::ScopedEvent(event),
        ScopedAgentStreamItem::Finished(response) => TextStreamItem::Finished(response),
        ScopedAgentStreamItem::Error(error) => TextStreamItem::Error(error),
    }
}

/// Builder for structured object generation requests.
///
/// This is the builder-first API for typed structured output. Thin helper functions such as
/// [`generate_object`] delegate to this type.
#[derive(Debug, Clone)]
pub struct GenerateObjectBuilder<T> {
    agent: AgentBuilder,
    prompt: String,
    messages: Vec<ModelMessage>,
    options: Option<StructuredOutputOptions>,
    cancellation: CancellationToken,
    _output: std::marker::PhantomData<T>,
}

impl<T> Default for GenerateObjectBuilder<T> {
    fn default() -> Self {
        Self::from_agent(Agent::builder())
    }
}

impl<T> GenerateObjectBuilder<T> {
    /// Create an object request builder using an already initialized agent builder.
    ///
    /// Like [`GenerateTextBuilder::from_agent`], this avoids default agent initialization.
    #[must_use]
    pub fn from_agent(agent: AgentBuilder) -> Self {
        Self {
            agent,
            prompt: String::new(),
            messages: Vec::new(),
            options: None,
            cancellation: CancellationToken::new(),
            _output: std::marker::PhantomData,
        }
    }

    /// Create a structured object generation builder with default agent settings.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Configure advanced agent behavior for this request.
    ///
    /// The callback exposes the complete [`AgentBuilder`] for tools, hooks, policy, provider
    /// context, plugin runtime, execution options, and other advanced settings.
    #[must_use]
    pub fn configure_agent<F>(mut self, configure: F) -> Self
    where
        F: FnOnce(AgentBuilder) -> AgentBuilder,
    {
        self.agent = configure(self.agent);
        self
    }

    /// Configure the user prompt.
    #[must_use]
    pub fn prompt(mut self, prompt: impl Into<String>) -> Self {
        self.prompt = prompt.into();
        self
    }

    /// Configure provider/model selection.
    #[must_use]
    pub fn model(mut self, model: impl Into<ModelSelector>) -> Self {
        self.agent = self.agent.model_selector(model);
        self
    }

    /// Configure the system prompt.
    #[must_use]
    pub fn system(mut self, system_prompt: impl Into<String>) -> Self {
        self.agent = self.agent.system(system_prompt);
        self
    }

    /// Configure prior conversation messages.
    #[must_use]
    pub fn messages(mut self, messages: Vec<ModelMessage>) -> Self {
        self.messages = messages;
        self
    }

    /// Append one prior conversation message.
    #[must_use]
    pub fn message(mut self, message: ModelMessage) -> Self {
        self.messages.push(message);
        self
    }

    /// Configure structured-output options.
    #[must_use]
    pub fn options(mut self, options: StructuredOutputOptions) -> Self {
        self.options = Some(options);
        self
    }

    /// Configure model parameters.
    #[must_use]
    pub fn parameters(mut self, parameters: ModelParameters) -> Self {
        self.agent = self.agent.parameters(parameters);
        self
    }

    /// Add one metadata key/value pair sent to providers.
    #[must_use]
    pub fn metadata(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.agent = self.agent.metadata(key, value);
        self
    }

    /// Configure turn timeout.
    #[must_use]
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.agent = self.agent.timeout(timeout);
        self
    }

    /// Configure cancellation for this request.
    #[must_use]
    pub fn cancellation(mut self, cancellation: CancellationToken) -> Self {
        self.cancellation = cancellation;
        self
    }

    /// Configure ordered provider/model fallbacks for provider-originated failures.
    ///
    /// Replaces a configured [`Self::retry_policy`].
    #[must_use]
    pub fn fallback_policy(mut self, policy: FallbackPolicy) -> Self {
        self.agent = self.agent.fallback_policy(policy);
        self
    }

    /// Configure bounded retries for provider-originated failures.
    ///
    /// Replaces a configured [`Self::fallback_policy`].
    #[must_use]
    pub fn retry_policy(mut self, policy: RetryPolicy) -> Self {
        self.agent = self.agent.retry_policy(policy);
        self
    }

    /// Configure an application-owned response cache for this structured request.
    #[must_use]
    pub fn response_cache(mut self, cache: Arc<dyn ModelResponseCache>) -> Self {
        self.agent = self.agent.response_cache(cache);
        self
    }

    /// Append model request/response middleware for this structured request.
    #[must_use]
    pub fn middleware_layer<M>(mut self, middleware: M) -> Self
    where
        M: ModelMiddleware + 'static,
    {
        self.agent = self.agent.middleware_layer(middleware);
        self
    }

    /// Run the request with a caller-supplied provider.
    ///
    /// # Errors
    ///
    /// Returns an error when provider invocation fails, the runtime is cancelled, the provider
    /// reports an error, the model output is not valid JSON, schema validation fails, repair
    /// attempts configured with [`Self::options`] are exhausted, or decoding into `T` fails.
    pub async fn run<P>(self, provider: &mut P) -> Result<T>
    where
        T: DeserializeOwned + schemars::JsonSchema,
        P: ModelProviderInvoker,
    {
        let options = self
            .options
            .unwrap_or_else(StructuredOutputOptions::for_type::<T>);
        let agent = self.agent.build();
        Box::pin(agent.generate_object_with_provider_and_request_options(
            provider,
            self.prompt,
            options,
            self.messages,
            self.cancellation,
        ))
        .await
    }
    /// Run the request with explicit structured-output options and a caller-supplied provider.
    ///
    /// `options` replaces any set with [`Self::options`].
    ///
    /// # Errors
    ///
    /// Returns an error when provider invocation fails, the runtime is cancelled, the provider
    /// reports an error, the model output is not valid JSON, schema validation fails, repair
    /// attempts are exhausted, or decoding into `T` fails.
    pub async fn run_with_options<P>(
        self,
        provider: &mut P,
        options: StructuredOutputOptions,
    ) -> Result<T>
    where
        T: DeserializeOwned,
        P: ModelProviderInvoker,
    {
        let agent = self.agent.build();
        Box::pin(agent.generate_object_with_provider_and_request_options(
            provider,
            self.prompt,
            options,
            self.messages,
            self.cancellation,
        ))
        .await
    }
}

/// Start building a structured object generation request.
#[must_use]
pub fn generate_object_builder<T>() -> GenerateObjectBuilder<T> {
    GenerateObjectBuilder::new()
}

/// Item produced by structured object streaming.
#[derive(Debug)]
pub enum ObjectStreamItem<T> {
    /// Raw assistant text delta from the provider.
    RawDelta(String),
    /// Parsed best-effort JSON object state reconstructed from the accumulated stream buffer.
    ///
    /// Incomplete object/string/array delimiters are closed only when the strict JSON parser
    /// reports an end-of-input error. Syntactically invalid prefixes are never repaired into a
    /// partial value. Once the buffer has a closing brace, only the text from the first `{` to
    /// the last `}` is parsed, without repair. A value is emitted only when it differs from the
    /// prior partial value.
    Partial(serde_json::Value),
    /// Parsed partial JSON object state that currently satisfies the configured schema.
    ///
    /// A value is emitted only when it differs from the prior validated partial value.
    ValidatedPartial(serde_json::Value),
    /// Non-text runtime event forwarded from the underlying model stream.
    Event(AgentEvent),
    /// Non-runtime scoped event forwarded from tool invocation lifecycle or contributions.
    ScopedEvent(ScopedTurnEvent),
    /// Final typed object and the completed runtime response metadata.
    Finished {
        /// Decoded structured object.
        object: T,
        /// Runtime response metadata.
        response: GenerateTextResponse,
    },
    /// Error that terminated object streaming or final decoding.
    Error(BcodeError),
}

pin_project! {
    /// Typed asynchronous stream of structured object events.
    #[derive(Debug)]
    pub struct ObjectStream<T> {
        #[pin]
        stream: Option<TextStream>,
        schema: serde_json::Value,
        buffer: String,
        last_partial: Option<serde_json::Value>,
        last_validated_partial: Option<serde_json::Value>,
        accepting_structured_deltas: bool,
        pending: VecDeque<ObjectStreamItem<T>>,
    }
}

impl<T> ObjectStream<T>
where
    T: DeserializeOwned,
{
    /// Request cancellation while retaining terminal-outcome observation.
    ///
    /// This is idempotent and does not acknowledge provider resource release.
    pub fn cancel(&self) {
        if let Some(stream) = &self.stream {
            stream.cancel();
        }
    }

    fn accept_stream_item(&mut self, item: TextStreamItem) {
        accept_object_stream_item(
            &self.schema,
            &mut self.buffer,
            &mut self.last_partial,
            &mut self.last_validated_partial,
            &mut self.accepting_structured_deltas,
            &mut self.pending,
            item,
        );
    }

    /// Receive the next structured object stream item.
    ///
    /// This convenience method is equivalent to `futures::StreamExt::next` and does not require
    /// importing the extension trait.
    pub async fn next(&mut self) -> Option<ObjectStreamItem<T>> {
        if let Some(item) = self.pending.pop_front() {
            return Some(item);
        }
        loop {
            let item = self.stream.as_mut()?.next().await?;
            self.accept_stream_item(item);
            if let Some(item) = self.pending.pop_front() {
                return Some(item);
            }
        }
    }
}

impl<T> Stream for ObjectStream<T>
where
    T: DeserializeOwned,
{
    type Item = ObjectStreamItem<T>;

    fn poll_next(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let mut this = self.project();
        if let Some(item) = this.pending.pop_front() {
            return Poll::Ready(Some(item));
        }
        loop {
            let item = match this.stream.as_mut().as_pin_mut() {
                Some(stream) => match stream.poll_next(context) {
                    Poll::Ready(Some(item)) => item,
                    Poll::Ready(None) => return Poll::Ready(None),
                    Poll::Pending => return Poll::Pending,
                },
                None => return Poll::Ready(None),
            };
            accept_object_stream_item(
                this.schema,
                this.buffer,
                this.last_partial,
                this.last_validated_partial,
                this.accepting_structured_deltas,
                this.pending,
                item,
            );
            if let Some(item) = this.pending.pop_front() {
                return Poll::Ready(Some(item));
            }
        }
    }
}

fn accept_object_stream_item<T>(
    schema: &serde_json::Value,
    buffer: &mut String,
    last_partial: &mut Option<serde_json::Value>,
    last_validated_partial: &mut Option<serde_json::Value>,
    accepting_structured_deltas: &mut bool,
    pending: &mut VecDeque<ObjectStreamItem<T>>,
    item: TextStreamItem,
) where
    T: DeserializeOwned,
{
    match item {
        TextStreamItem::Event(AgentEvent::TextDelta(delta)) => {
            if !*accepting_structured_deltas {
                return;
            }
            buffer.push_str(&delta);
            pending.push_back(ObjectStreamItem::RawDelta(delta));
            if let Some(value) = json_value_from_text(buffer) {
                if last_partial.as_ref() != Some(&value) {
                    pending.push_back(ObjectStreamItem::Partial(value.clone()));
                    *last_partial = Some(value.clone());
                }
                if validate_json_schema(schema, &value).is_ok()
                    && last_validated_partial.as_ref() != Some(&value)
                {
                    pending.push_back(ObjectStreamItem::ValidatedPartial(value.clone()));
                    *last_validated_partial = Some(value);
                }
            }
        }
        TextStreamItem::Event(AgentEvent::StructuredOutputFinalizationStarted) => {
            buffer.clear();
            *last_partial = None;
            *last_validated_partial = None;
            *accepting_structured_deltas = true;
            pending.push_back(ObjectStreamItem::Event(
                AgentEvent::StructuredOutputFinalizationStarted,
            ));
        }
        TextStreamItem::Event(event) => {
            pending.push_back(ObjectStreamItem::Event(event));
        }
        TextStreamItem::ScopedEvent(event) => {
            pending.push_back(ObjectStreamItem::ScopedEvent(event));
        }
        TextStreamItem::Finished(response) => {
            match decode_structured_output(schema, &response.text) {
                Ok(object) => pending.push_back(ObjectStreamItem::Finished { object, response }),
                Err(error) => pending.push_back(ObjectStreamItem::Error(error)),
            }
        }
        TextStreamItem::Error(error) => {
            pending.push_back(ObjectStreamItem::Error(error));
        }
    }
}

/// Builder for streaming structured object generation requests.
#[derive(Debug, Clone)]
pub struct StreamObjectBuilder<T> {
    agent: AgentBuilder,
    prompt: String,
    messages: Vec<ModelMessage>,
    options: Option<StructuredOutputOptions>,
    cancellation: CancellationToken,
    _output: std::marker::PhantomData<T>,
}

impl<T> Default for StreamObjectBuilder<T> {
    fn default() -> Self {
        Self::from_agent(Agent::builder())
    }
}

impl<T> StreamObjectBuilder<T> {
    /// Create an object streaming builder using an already initialized agent builder.
    ///
    /// Like [`GenerateTextBuilder::from_agent`], this avoids default agent initialization.
    #[must_use]
    pub fn from_agent(agent: AgentBuilder) -> Self {
        Self {
            agent,
            prompt: String::new(),
            messages: Vec::new(),
            options: None,
            cancellation: CancellationToken::new(),
            _output: std::marker::PhantomData,
        }
    }

    /// Create a structured object streaming builder with default agent settings.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Configure advanced agent behavior for this request.
    ///
    /// The callback exposes the complete [`AgentBuilder`] for tools, hooks, policy, provider
    /// context, plugin runtime, execution options, and other advanced settings.
    #[must_use]
    pub fn configure_agent<F>(mut self, configure: F) -> Self
    where
        F: FnOnce(AgentBuilder) -> AgentBuilder,
    {
        self.agent = configure(self.agent);
        self
    }

    /// Configure the user prompt.
    #[must_use]
    pub fn prompt(mut self, prompt: impl Into<String>) -> Self {
        self.prompt = prompt.into();
        self
    }

    /// Configure provider/model selection.
    #[must_use]
    pub fn model(mut self, model: impl Into<ModelSelector>) -> Self {
        self.agent = self.agent.model_selector(model);
        self
    }

    /// Configure the system prompt.
    #[must_use]
    pub fn system(mut self, system_prompt: impl Into<String>) -> Self {
        self.agent = self.agent.system(system_prompt);
        self
    }

    /// Configure prior conversation messages.
    #[must_use]
    pub fn messages(mut self, messages: Vec<ModelMessage>) -> Self {
        self.messages = messages;
        self
    }

    /// Append one prior conversation message.
    #[must_use]
    pub fn message(mut self, message: ModelMessage) -> Self {
        self.messages.push(message);
        self
    }

    /// Configure structured-output options.
    ///
    /// [`Self::run`] uses them instead of the schema derived from `T`. Streaming cannot repair
    /// output, so nonzero `max_repairs` ends the stream with
    /// [`BcodeError::StructuredStreamingRepairsUnsupported`].
    #[must_use]
    pub fn options(mut self, options: StructuredOutputOptions) -> Self {
        self.options = Some(options);
        self
    }

    /// Configure model parameters.
    #[must_use]
    pub fn parameters(mut self, parameters: ModelParameters) -> Self {
        self.agent = self.agent.parameters(parameters);
        self
    }

    /// Add one metadata key/value pair sent to providers.
    #[must_use]
    pub fn metadata(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.agent = self.agent.metadata(key, value);
        self
    }

    /// Configure turn timeout.
    #[must_use]
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.agent = self.agent.timeout(timeout);
        self
    }

    /// Configure cancellation for this request.
    #[must_use]
    pub fn cancellation(mut self, cancellation: CancellationToken) -> Self {
        self.cancellation = cancellation;
        self
    }

    /// Append model request/response middleware for this structured stream.
    ///
    /// Request middleware runs before provider startup. Response middleware runs on the terminal
    /// response before final schema validation and decoding, without buffering raw deltas.
    #[must_use]
    pub fn middleware_layer<M>(mut self, middleware: M) -> Self
    where
        M: ModelMiddleware + 'static,
    {
        self.agent = self.agent.middleware_layer(middleware);
        self
    }

    /// Run the request with a caller-supplied provider.
    ///
    /// Uses the options set with [`Self::options`], otherwise a strict schema derived from `T`.
    ///
    /// # Panics
    ///
    /// Panics when called outside a Tokio runtime.
    #[must_use]
    pub fn run<P>(self, provider: P) -> ObjectStream<T>
    where
        T: DeserializeOwned + schemars::JsonSchema,
        P: ModelProviderInvoker + 'static,
    {
        let options = self
            .options
            .clone()
            .unwrap_or_else(StructuredOutputOptions::for_type::<T>);
        self.run_with_options(provider, options)
    }

    /// Run the request with explicit structured-output options.
    ///
    /// `options` replaces any set with [`Self::options`].
    ///
    /// Failures arrive as [`ObjectStreamItem::Error`]. Nonzero `max_repairs` is rejected with
    /// [`BcodeError::StructuredStreamingRepairsUnsupported`].
    ///
    /// # Panics
    ///
    /// Panics when called outside a Tokio runtime.
    #[must_use]
    pub fn run_with_options<P>(
        self,
        provider: P,
        options: StructuredOutputOptions,
    ) -> ObjectStream<T>
    where
        T: DeserializeOwned,
        P: ModelProviderInvoker + 'static,
    {
        let prompt = structured_prompt(&self.prompt, &options);
        let StructuredOutputOptions {
            name,
            schema,
            strict,
            max_repairs,
        } = options;
        let name = bcode_session_models::structured_output_name(&name);
        if max_repairs > 0 {
            return ObjectStream {
                stream: None,
                schema,
                buffer: String::new(),
                last_partial: None,
                last_validated_partial: None,
                accepting_structured_deltas: true,
                pending: VecDeque::from([ObjectStreamItem::Error(
                    BcodeError::StructuredStreamingRepairsUnsupported { max_repairs },
                )]),
            };
        }
        let structured_output = bcode_model::StructuredOutputRequest {
            name,
            schema: schema.clone(),
            strict,
        };
        let agent = self.agent.build();
        let request = match agent.turn_request_with_structured_output_messages_and_cancellation(
            prompt,
            Some(structured_output),
            self.messages,
            self.cancellation,
        ) {
            Ok(request) => request,
            Err(error) => {
                return ObjectStream {
                    stream: None,
                    schema,
                    buffer: String::new(),
                    last_partial: None,
                    last_validated_partial: None,
                    accepting_structured_deltas: true,
                    pending: VecDeque::from([ObjectStreamItem::Error(error)]),
                };
            }
        };
        let accepting_structured_deltas = request.structured_output_execution
            != bcode_model::CapabilityExecution::ToolFreeProviderRound
            || request.tools.is_empty();
        let stream = TextStream::start(&agent, provider, request);
        drop(agent);
        ObjectStream {
            stream: Some(stream),
            schema,
            buffer: String::new(),
            last_partial: None,
            last_validated_partial: None,
            accepting_structured_deltas,
            pending: VecDeque::new(),
        }
    }
}

/// Start building a structured object streaming request.
#[must_use]
pub fn stream_object_builder<T>() -> StreamObjectBuilder<T> {
    StreamObjectBuilder::new()
}

/// Stream a typed structured object with a caller-supplied provider using default settings.
///
/// # Panics
///
/// Panics when called outside a Tokio runtime.
#[must_use]
pub fn stream_object<T, P>(provider: P, prompt: impl Into<String>) -> ObjectStream<T>
where
    T: DeserializeOwned + schemars::JsonSchema,
    P: ModelProviderInvoker + 'static,
{
    stream_object_builder().prompt(prompt).run(provider)
}

/// Generate text with a caller-supplied provider using default agent settings.
///
/// This is the smallest lean-core text generation helper. It does not launch the TUI, require the
/// daemon, or enable app/bundled-plugin features.
///
/// # Errors
///
/// Returns an error when provider invocation fails, the runtime is cancelled, or the provider
/// reports an error.
pub async fn generate_text<P>(
    provider: &mut P,
    prompt: impl Into<String>,
) -> Result<GenerateTextResponse>
where
    P: ModelProviderInvoker,
{
    Box::pin(generate_text_builder().prompt(prompt).run(provider)).await
}

/// Generate text with prior conversation messages and a caller-supplied provider.
///
/// # Errors
///
/// Returns an error when provider invocation fails, the runtime is cancelled, or the provider
/// reports an error.
pub async fn generate_text_with_messages<P>(
    provider: &mut P,
    messages: Vec<ModelMessage>,
    prompt: impl Into<String>,
) -> Result<GenerateTextResponse>
where
    P: ModelProviderInvoker,
{
    Box::pin(
        generate_text_builder()
            .messages(messages)
            .prompt(prompt)
            .run(provider),
    )
    .await
}

/// Generate text with a caller-supplied provider and cancellation token using default settings.
///
/// # Errors
///
/// Returns an error when provider invocation fails, cancellation is requested, the turn times out,
/// or the provider reports an error.
pub async fn generate_text_with_cancellation<P>(
    provider: &mut P,
    prompt: impl Into<String>,
    cancellation: CancellationToken,
) -> Result<GenerateTextResponse>
where
    P: ModelProviderInvoker,
{
    Box::pin(
        generate_text_builder()
            .prompt(prompt)
            .cancellation(cancellation)
            .run(provider),
    )
    .await
}

/// Stream text with a caller-supplied provider using default agent settings.
///
/// This is the smallest lean-core streaming helper. It returns a [`TextStream`] of
/// [`TextStreamItem`] values and does not launch the TUI, require the daemon, or enable
/// app/bundled-plugin features.
///
/// # Panics
///
/// Panics when called outside a Tokio runtime.
#[must_use]
pub fn stream_text<P>(provider: P, prompt: impl Into<String>) -> TextStream
where
    P: ModelProviderInvoker + 'static,
{
    stream_text_builder().prompt(prompt).run(provider)
}

/// Generate a typed structured object with a caller-supplied provider using default agent settings.
///
/// The helper derives a JSON Schema from `T`, requests structured output, validates the returned
/// JSON locally, and decodes it into `T`.
///
/// # Errors
///
/// Returns an error when provider invocation fails, the runtime is cancelled, the provider reports
/// an error, the model output is not valid JSON, schema validation fails, or decoding into `T`
/// fails.
pub async fn generate_object<T, P>(provider: &mut P, prompt: impl Into<String>) -> Result<T>
where
    T: DeserializeOwned + schemars::JsonSchema,
    P: ModelProviderInvoker,
{
    Box::pin(generate_object_builder().prompt(prompt).run(provider)).await
}

/// Generate a typed structured object with explicit structured-output options.
///
/// # Errors
///
/// Returns an error when provider invocation fails, the runtime is cancelled, the provider reports
/// an error, the model output is not valid JSON, schema validation fails, repair attempts are
/// exhausted, or decoding into `T` fails.
pub async fn generate_object_with_options<T, P>(
    provider: &mut P,
    prompt: impl Into<String>,
    options: StructuredOutputOptions,
) -> Result<T>
where
    T: DeserializeOwned,
    P: ModelProviderInvoker,
{
    Box::pin(
        generate_object_builder()
            .prompt(prompt)
            .run_with_options(provider, options),
    )
    .await
}

/// Generate text with a caller-supplied provider and model selector using default agent settings.
///
/// # Errors
///
/// Returns an error when provider invocation fails, the runtime is cancelled, or the provider
/// reports an error.
pub async fn generate_text_with_model<P>(
    provider: &mut P,
    model: impl Into<ModelSelector>,
    prompt: impl Into<String>,
) -> Result<GenerateTextResponse>
where
    P: ModelProviderInvoker,
{
    Box::pin(
        generate_text_builder()
            .model(model)
            .prompt(prompt)
            .run(provider),
    )
    .await
}

/// Stream text with a caller-supplied provider and model selector using default agent settings.
///
/// # Panics
///
/// Panics when called outside a Tokio runtime.
#[must_use]
pub fn stream_text_with_model<P>(
    provider: P,
    model: impl Into<ModelSelector>,
    prompt: impl Into<String>,
) -> TextStream
where
    P: ModelProviderInvoker + 'static,
{
    stream_text_builder()
        .model(model)
        .prompt(prompt)
        .run(provider)
}

/// Generate a typed structured object with a caller-supplied provider and model selector.
///
/// # Errors
///
/// Returns an error when provider invocation fails, the runtime is cancelled, the provider reports
/// an error, the model output is not valid JSON, schema validation fails, or decoding into `T`
/// fails.
pub async fn generate_object_with_model<T, P>(
    provider: &mut P,
    model: impl Into<ModelSelector>,
    prompt: impl Into<String>,
) -> Result<T>
where
    T: DeserializeOwned + schemars::JsonSchema,
    P: ModelProviderInvoker,
{
    Box::pin(
        generate_object_builder()
            .model(model)
            .prompt(prompt)
            .run(provider),
    )
    .await
}

/// High-level SDK error.
#[derive(Debug, Error)]
pub enum BcodeError {
    /// Agent runtime failed.
    #[error("agent runtime error: {0}")]
    Runtime(#[from] RuntimeError),
    /// No provider is configured for a requested model operation.
    #[error(
        "no model provider is configured; pass a provider to the request, configure an Agent provider factory, or enable `embedded-plugins` and attach a plugin runtime"
    )]
    MissingProvider,
    /// Embedded plugin runtime is required for this operation.
    #[error(
        "embedded plugin runtime is not configured; enable the `embedded-plugins` feature and call `Bcode::builder().plugin_runtime(...)`"
    )]
    MissingPluginRuntime,
    /// Loading Bcode configuration failed.
    #[cfg(feature = "config")]
    #[error("failed to load Bcode provider defaults: {0}")]
    Config(#[from] bcode_config::ConfigError),
    /// Hook callback failed, or a hook or model middleware panicked.
    #[error("hook error: {0}")]
    Hook(String),
    /// Response cache lookup, storage, or coordination failed.
    #[error("response cache error: {0}")]
    Cache(String),
    /// A response cache refused to store because another owner replaced the reservation, or an
    /// invalidation revoked it.
    #[error("response cache error: cache reservation is no longer owned")]
    CacheReservationLost,
    /// Application-owned rate limiter denied a model request.
    #[error("application rate limiter {limiter_id} denied the request: {reason}")]
    RateLimited {
        /// Application-defined limiter identity.
        limiter_id: String,
        /// Actionable denial reason.
        reason: String,
        /// Absolute Unix retry timestamp when known.
        retry_at_unix: Option<u64>,
    },
    /// Application-owned rate limiter failed to evaluate a request.
    #[error("application rate limiter {limiter_id} failed: {message}")]
    RateLimiter {
        /// Application-defined limiter identity.
        limiter_id: String,
        /// Limiter/storage failure detail.
        message: String,
    },
    /// The selected provider/model cannot guarantee the requested structured output.
    #[error("structured output error: {0}")]
    StructuredOutput(String),
    /// Model output was not valid JSON for structured decoding.
    #[error("structured output invalid JSON: {0}")]
    StructuredInvalidJson(String),
    /// Structured output JSON schema was invalid.
    #[error("structured output invalid schema: {0}")]
    StructuredInvalidSchema(String),
    /// Structured output failed JSON schema validation.
    #[error("structured output schema validation failed: {0}")]
    StructuredSchemaValidation(String),
    /// Structured output could not be deserialized into the requested Rust type.
    #[error("structured output decode failed: {0}")]
    StructuredDecode(String),
    /// Structured output repair attempts were exhausted.
    #[error("structured output repair exhausted: {0}")]
    StructuredRepairExhausted(String),
    /// Structured output repair attempts are not supported for event-native streaming because a
    /// failed final value cannot be retried without retracting already-visible deltas. Configure
    /// zero repairs (the default), or use [`GenerateObjectBuilder`] for buffered repair attempts.
    #[error(
        "structured output streaming does not support {max_repairs} repair attempts; use generate_object_builder for buffered repairs"
    )]
    StructuredStreamingRepairsUnsupported {
        /// Requested number of repair attempts.
        max_repairs: u32,
    },
    /// Session persistence failed.
    #[error("session persistence error: {0}")]
    SessionPersistence(String),
    /// Session state is missing, stale, corrupt, or requires repair.
    #[error("session state requires attention: {0}")]
    SessionState(String),
    /// Memory retrieval or validation failed before provider invocation.
    #[error("memory provider {provider_index} failed ({code})")]
    Memory {
        /// Zero-based configured memory provider.
        provider_index: usize,
        /// Stable failure code without provider payloads.
        code: &'static str,
    },
    /// Explicit memory item failed validation.
    #[error("memory item is invalid ({code})")]
    MemoryValidation {
        /// Stable validation code without memory payloads.
        code: &'static str,
    },
    /// Embedded tool discovery or lookup, or tool setup, failed.
    ///
    /// A call that is denied, names an unknown tool, or fails in its handler is
    /// [`Self::Runtime`].
    #[error("tool execution error: {0}")]
    ToolExecution(String),
    /// Provider-specific request extension could not be encoded or decoded.
    #[error("provider request extension error: {0}")]
    ProviderExtension(String),
    /// Provider setup or capability discovery failed.
    #[error(
        "provider configuration failed: {0}; verify the provider plugin is enabled and its credentials, endpoint, and model settings are configured"
    )]
    ProviderConfiguration(String),
    /// Plugin loading or execution setup failed.
    #[cfg(feature = "embedded-plugins")]
    #[error("plugin error: {0}")]
    Plugin(#[from] bcode_plugin::PluginLoadError),
}

/// Structured-output generation options.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StructuredOutputOptions {
    /// Human-readable, provider-portable object/schema name containing only ASCII letters,
    /// digits, underscores, and hyphens.
    pub name: String,
    /// JSON schema used for provider-native structured output and local validation.
    pub schema: serde_json::Value,
    /// Request strict provider-native schema validation where supported.
    pub strict: bool,
    /// Maximum invalid-output repair attempts after the initial provider response.
    pub max_repairs: u32,
}

impl StructuredOutputOptions {
    /// Build options from a Rust type implementing [`schemars::JsonSchema`].
    ///
    /// # Panics
    ///
    /// Panics only if schemars emits a schema value that cannot be serialized to JSON.
    #[must_use]
    pub fn for_type<T>() -> Self
    where
        T: schemars::JsonSchema,
    {
        let schema = schemars::schema_for!(T);
        Self {
            name: bcode_session_models::structured_output_name(
                std::any::type_name::<T>()
                    .rsplit("::")
                    .next()
                    .unwrap_or("StructuredOutput"),
            ),
            schema: serde_json::to_value(schema)
                .expect("schemars schema should serialize to JSON value"),
            strict: true,
            max_repairs: 0,
        }
    }

    /// Build options from an explicit JSON schema.
    ///
    /// The supplied name is normalized to the provider-portable structured-output identifier
    /// contract.
    #[must_use]
    pub fn json_schema(name: impl Into<String>, schema: serde_json::Value) -> Self {
        Self {
            name: bcode_session_models::structured_output_name(&name.into()),
            schema,
            strict: true,
            max_repairs: 0,
        }
    }

    /// Configure whether strict provider-native schema validation should be requested.
    #[must_use]
    pub const fn with_strict(mut self, strict: bool) -> Self {
        self.strict = strict;
        self
    }

    /// Configure invalid-output repair attempts.
    #[must_use]
    pub const fn with_max_repairs(mut self, max_repairs: u32) -> Self {
        self.max_repairs = max_repairs;
        self
    }
}

/// Context supplied to model-call hooks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelCallContext {
    /// Agent name, when configured.
    pub agent_name: Option<String>,
    /// Selected provider plugin ID, when configured.
    pub provider_plugin_id: Option<String>,
    /// Selected model ID.
    pub model_id: String,
    /// User prompt for the model call.
    pub prompt: String,
}

/// Context supplied after a successful model call.
#[derive(Debug, Clone)]
pub struct ModelCallOutcome {
    /// Generated text response and runtime metadata.
    pub response: GenerateTextResponse,
}

/// Context supplied to tool-call hooks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolCallContext {
    /// Agent name, when configured.
    pub agent_name: Option<String>,
    /// Requested tool call.
    pub call: ToolCall,
}

/// Context supplied after a tool call returns a response, including an error result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolCallOutcome {
    /// Tool execution output including model result and normalized events.
    pub output: ToolExecutionOutput,
}

type ModelBeforeHook = Arc<dyn Fn(&ModelCallContext) -> Result<()> + Send + Sync>;
type ModelAfterHook = Arc<dyn Fn(&ModelCallContext, &ModelCallOutcome) -> Result<()> + Send + Sync>;
type ToolBeforeHook = Arc<dyn Fn(&ToolCallContext) -> Result<()> + Send + Sync>;
type ToolAfterHook = Arc<dyn Fn(&ToolCallContext, &ToolCallOutcome) -> Result<()> + Send + Sync>;

/// Secret-safe deterministic identity for one post-middleware model request.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ModelResponseCacheKey {
    /// Cache-key schema version.
    pub schema_version: u32,
    /// SHA-256 digest of provider/model/config, messages, tools, structured output, and parameters.
    pub digest_hex: String,
}

impl ModelResponseCacheKey {
    /// Derive a key from the complete post-middleware request without retaining prompt contents.
    ///
    /// # Errors
    ///
    /// Returns an error if request identity cannot be serialized.
    pub fn from_request(request: &AgentTurnRequest) -> Result<Self> {
        let mut provider_context = request.provider_context.clone();
        provider_context.env.values_mut().for_each(String::clear);
        if let Some(auth) = &mut provider_context.auth {
            auth.credentials
                .values_mut()
                .for_each(|credential| credential.value.clear());
        }
        for candidate in &mut provider_context.auth_candidates {
            candidate.env.values_mut().for_each(String::clear);
            candidate
                .auth
                .credentials
                .values_mut()
                .for_each(|credential| credential.value.clear());
        }
        let identity = serde_json::json!({
            "schema_version": 2,
            "provider_plugin_id": request.provider_plugin_id,
            "model_id": request.model_id,
            "provider_context": provider_context,
            "system_prompt": request.system_prompt,
            "messages": request.messages,
            "prompt": request.prompt,
            "append_prompt": request.append_prompt,
            "tools": request.tools,
            "tool_call_policy": request.tool_call_policy,
            "structured_output": request.structured_output,
            "structured_output_execution": request.structured_output_execution,
            "parameters": request.parameters,
            "metadata": request.metadata,
            "max_tool_rounds": request.max_tool_rounds,
            "max_repeated_tool_batches": request.max_repeated_tool_batches,
            "timeout_seconds": request.timeout.as_secs(),
            "timeout_subsec_nanos": request.timeout.subsec_nanos(),
            "cache_routing_identity": request.cache_routing_identity,
        });
        let encoded = serde_json::to_vec(&identity).map_err(|error| {
            BcodeError::Cache(format!("failed to encode cache identity: {error}"))
        })?;
        let digest = Sha256::digest(encoded);
        Ok(Self {
            schema_version: 2,
            digest_hex: hex::encode(digest),
        })
    }
}

/// Privacy class controlling whether a response may enter shared cache storage.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ModelResponseCachePrivacy {
    /// Request is private to its fully derived identity and may use the configured cache.
    #[default]
    Private,
    /// Application has explicitly approved shared storage under its cache adapter policy.
    Shared,
    /// Bypass lookup and storage entirely.
    NoStore,
}

/// Cache provenance for one SDK response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ModelResponseCacheStatus {
    /// No cache was configured, policy bypassed it, or the cache could not store this response.
    #[default]
    Bypassed,
    /// Cache miss; this response was produced by provider/tool execution and stored successfully.
    Stored {
        /// Canonical identity stored by the configured cache.
        key: ModelResponseCacheKey,
    },
    /// Completed response was loaded from cache.
    Hit {
        /// Canonical identity loaded from the configured cache.
        key: ModelResponseCacheKey,
    },
}

/// Opaque ownership identity for one cache miss. Clones identify the same acquisition.
#[derive(Debug, Clone)]
pub struct ModelResponseCacheReservation(Arc<()>);

impl ModelResponseCacheReservation {
    /// Allocate a distinct reservation identity.
    #[must_use]
    pub fn new() -> Self {
        Self(Arc::new(()))
    }

    /// Whether both tokens identify the same acquisition.
    #[must_use]
    pub fn same_acquisition(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Default for ModelResponseCacheReservation {
    fn default() -> Self {
        Self::new()
    }
}

/// Future returned by a cache adapter's nonblocking lookup path.
pub type ModelResponseCacheLookupFuture<'a> = std::pin::Pin<
    Box<dyn std::future::Future<Output = Result<Option<GenerateTextResponse>>> + Send + 'a>,
>;

/// Future returned by a cache adapter's nonblocking completion path.
pub type ModelResponseCacheStoreFuture<'a> =
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send + 'a>>;

/// Application-owned cache adapter for completed non-streaming model responses.
///
/// The adapter owns cache-key construction, expiration, capacity, and storage. It receives the
/// complete post-middleware request, so keys can include provider/model selection, messages,
/// parameters, tools, structured-output schema, and metadata as appropriate.
///
/// SDK generation uses the reservation-aware methods. Their defaults preserve legacy adapter
/// behavior; adapters requiring stale-owner protection must implement all three reserved methods.
/// Unreserved `get`/`put`/`abort` calls retain legacy semantics and must not be mixed with
/// reservation-aware operations for the same key.
pub trait ModelResponseCache: Send + Sync {
    /// Optionally perform reservation-aware lookup without a blocking worker.
    ///
    /// The SDK prefers this path when provided. Returning `None` preserves the legacy
    /// blocking adapter. The SDK owns a reservation guard before polling and calls
    /// `abort_reserved` if lookup fails or is abandoned. Adapters must make that abort
    /// safe when no miss was acquired, and must not retain a reservation on a hit.
    /// Direct callers own the same cleanup obligation.
    /// Errors returned by the future describe lookup or ownership failures.
    fn get_reserved_async<'a>(
        &'a self,
        _request: &'a AgentTurnRequest,
        _reservation: &'a ModelResponseCacheReservation,
    ) -> Option<ModelResponseCacheLookupFuture<'a>> {
        None
    }

    /// Look up a response, associating a miss with the supplied ownership token.
    ///
    /// Legacy adapters delegate to `get` and retain their existing unfenced semantics.
    /// The SDK owns cleanup before invoking this method, including when it errors or
    /// panics after acquiring a miss. `abort_reserved` must tolerate a token that did
    /// not acquire work. A cache hit must not retain an acquisition.
    /// # Errors
    /// Returns cache lookup errors.
    fn get_reserved(
        &self,
        request: &AgentTurnRequest,
        _reservation: &ModelResponseCacheReservation,
    ) -> Result<Option<GenerateTextResponse>> {
        self.get(request)
    }

    /// Complete an owned miss. Fenced adapters reject revoked or replaced owners with
    /// [`BcodeError::CacheReservationLost`].
    ///
    /// Legacy adapters delegate to `put`.
    /// # Errors
    /// Returns storage or reservation ownership errors.
    fn put_reserved(
        &self,
        request: &AgentTurnRequest,
        response: &GenerateTextResponse,
        _reservation: &ModelResponseCacheReservation,
    ) -> Result<()> {
        self.put(request, response)
    }

    /// Optionally complete a reservation without a blocking worker.
    ///
    /// Returning `None` retains the synchronous compatibility path. The SDK retains
    /// acquisition ownership while polling and aborts it on error, panic, cancellation,
    /// or caller abandonment. Implementations must fence writes against stale owners
    /// and must not detach work that can commit after the future is dropped.
    /// Errors describe storage or reservation ownership failures.
    fn put_reserved_async<'a>(
        &'a self,
        _request: &'a AgentTurnRequest,
        _response: &'a GenerateTextResponse,
        _reservation: &'a ModelResponseCacheReservation,
    ) -> Option<ModelResponseCacheStoreFuture<'a>> {
        None
    }

    /// Extend the lease of an owned miss while its request is still being answered.
    ///
    /// The SDK calls this when it acquires a miss and again after each returned interval, until
    /// provider and tool work ends. Return the time until the next renewal, well within the
    /// lease, or `None` when nothing is left to renew: the adapter has no expiring lease, or the
    /// acquisition was revoked or replaced. The SDK stops renewing after `None`.
    ///
    /// This runs on the async executor and must not block. The default suits adapters whose
    /// reservations do not expire. An adapter whose leases expire must implement it, or a
    /// follower can repeat a request that is still running.
    fn renew_reserved(
        &self,
        _request: &AgentTurnRequest,
        _reservation: &ModelResponseCacheReservation,
    ) -> Option<Duration> {
        None
    }

    /// Release only the supplied acquisition. Legacy adapters delegate to `abort`.
    fn abort_reserved(
        &self,
        request: &AgentTurnRequest,
        _reservation: &ModelResponseCacheReservation,
    ) {
        self.abort(request);
    }

    /// Return a cached response for this request, or `None` on a cache miss.
    ///
    /// # Errors
    ///
    /// Returns an error when cache lookup fails and the application does not want to continue.
    fn get(&self, request: &AgentTurnRequest) -> Result<Option<GenerateTextResponse>>;

    /// Return privacy behavior for this request.
    #[must_use]
    fn privacy(&self, _request: &AgentTurnRequest) -> ModelResponseCachePrivacy {
        ModelResponseCachePrivacy::Private
    }

    /// Return whether requests advertising tools may be cached.
    ///
    /// Defaults to false because a cache hit skips tool execution and therefore must never suppress
    /// side effects implicitly. Applications opting in must version tool implementations in request
    /// metadata and ensure replay is safe.
    #[must_use]
    fn allow_tool_responses(&self) -> bool {
        false
    }

    /// Store a completed response for this request.
    ///
    /// The SDK logs a failure and still returns the response to its caller.
    ///
    /// Responses include complete ordered steps, tool results, provider metadata, and usage. Cache
    /// hits preserve those values; provider usage remains historical and is not billed again.
    ///
    /// # Errors
    ///
    /// Returns an error when cache storage fails.
    fn put(&self, request: &AgentTurnRequest, response: &GenerateTextResponse) -> Result<()>;

    /// Abort a miss reservation after provider/tool/cache processing fails.
    ///
    /// Adapters implementing single-flight stampede control must wake followers so one can become
    /// the next leader. The compatibility default is a no-op.
    /// This may run synchronously when a generation future is dropped; implementations must
    /// perform bounded cleanup without waiting for other requests or panicking.
    fn abort(&self, _request: &AgentTurnRequest) {}

    /// Invalidate this exact request identity.
    ///
    /// # Errors
    ///
    /// Returns an error when invalidation fails. The compatibility default is a no-op.
    fn invalidate(&self, _request: &AgentTurnRequest) -> Result<()> {
        Ok(())
    }
}

/// Bounded application-owned in-memory response cache with expiration and single-flight misses.
#[derive(Debug)]
pub struct InMemoryModelResponseCache {
    ttl: Duration,
    capacity: std::num::NonZeroUsize,
    single_flight_timeout: Duration,
    allow_tool_responses: bool,
    state: Mutex<InMemoryCacheState>,
    changed: Condvar,
    changed_async: tokio::sync::Notify,
}

#[derive(Debug, Default)]
struct InMemoryCacheState {
    entries: BTreeMap<ModelResponseCacheKey, InMemoryCacheEntry>,
    in_flight: BTreeMap<ModelResponseCacheKey, Instant>,
    reservations: BTreeMap<ModelResponseCacheKey, ModelResponseCacheReservation>,
    next_sequence: u64,
}

#[derive(Debug, Clone)]
struct InMemoryCacheEntry {
    response: GenerateTextResponse,
    expires_at: Instant,
    sequence: u64,
}

impl InMemoryModelResponseCache {
    /// Create a bounded cache. Both expiration and capacity are mandatory.
    ///
    /// Capacity independently bounds stored responses and active miss reservations. A lookup
    /// requiring a new reservation fails with [`BcodeError::Cache`] when all reservation slots
    /// are occupied; expired reservations are reclaimed on admission.
    ///
    /// A TTL that cannot be added to the selected clock returns [`BcodeError::Cache`] when
    /// storing a response; construction does not validate the clock range.
    #[must_use]
    pub fn new(ttl: Duration, capacity: std::num::NonZeroUsize) -> Self {
        Self {
            ttl,
            capacity,
            single_flight_timeout: Duration::from_secs(30),
            allow_tool_responses: false,
            state: Mutex::new(InMemoryCacheState::default()),
            changed: Condvar::new(),
            changed_async: tokio::sync::Notify::new(),
        }
    }

    /// Configure how long a miss leader holds its reservation without renewal, 30 seconds by
    /// default.
    ///
    /// The SDK renews the reservation while generation runs, so this need not cover the whole
    /// generation. It bounds how long followers wait for a leader that stopped without releasing
    /// its reservation; after this a follower can replace the leader, whose response is then no
    /// longer stored. Zero lets every follower replace the leader at once.
    /// A duration exceeding the selected clock's range returns [`BcodeError::Cache`] when
    /// acquiring a miss reservation.
    #[must_use]
    pub const fn with_single_flight_timeout(mut self, timeout: Duration) -> Self {
        self.single_flight_timeout = timeout;
        self
    }

    /// Explicitly allow or reject caching requests that advertise tools.
    #[must_use]
    pub const fn with_tool_responses(mut self, allow: bool) -> Self {
        self.allow_tool_responses = allow;
        self
    }

    /// Remove every cached response and wake miss followers.
    ///
    /// # Errors
    ///
    /// Returns an error if cache synchronization was poisoned.
    pub fn invalidate_all(&self) -> Result<()> {
        let mut state = self
            .state
            .lock()
            .map_err(|error| BcodeError::Cache(error.to_string()))?;
        state.entries.clear();
        state.in_flight.clear();
        state.reservations.clear();
        drop(state);
        self.changed.notify_all();
        self.changed_async.notify_waiters();
        Ok(())
    }

    fn key(request: &AgentTurnRequest) -> Result<ModelResponseCacheKey> {
        ModelResponseCacheKey::from_request(request)
    }
}

impl ModelResponseCache for InMemoryModelResponseCache {
    fn put_reserved_async<'a>(
        &'a self,
        request: &'a AgentTurnRequest,
        response: &'a GenerateTextResponse,
        reservation: &'a ModelResponseCacheReservation,
    ) -> Option<ModelResponseCacheStoreFuture<'a>> {
        Some(Box::pin(async move {
            self.store_response(request, response, Some(reservation))
        }))
    }

    fn get_reserved_async<'a>(
        &'a self,
        request: &'a AgentTurnRequest,
        reservation: &'a ModelResponseCacheReservation,
    ) -> Option<ModelResponseCacheLookupFuture<'a>> {
        Some(Box::pin(async move {
            loop {
                // Register before inspecting state so completion cannot be lost between
                // observing a leader and awaiting its notification.
                let notified = self.changed_async.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                match self.lookup_step(request, Some(reservation), false)? {
                    CacheLookupStep::Ready(response) => {
                        return Ok(response.map(|response| *response));
                    }
                    CacheLookupStep::Wait(wait) => {
                        switchy::unsync::select! {
                            biased;
                            () = request.cancellation.cancelled() => return Err(BcodeError::Runtime(RuntimeError::Cancelled)),
                            () = notified => {},
                            () = switchy::unsync::time::sleep(wait) => {},
                        }
                    }
                }
            }
        }))
    }

    fn allow_tool_responses(&self) -> bool {
        self.allow_tool_responses
    }

    fn get(&self, request: &AgentTurnRequest) -> Result<Option<GenerateTextResponse>> {
        self.lookup(request, None)
    }

    fn get_reserved(
        &self,
        request: &AgentTurnRequest,
        reservation: &ModelResponseCacheReservation,
    ) -> Result<Option<GenerateTextResponse>> {
        self.lookup(request, Some(reservation))
    }

    fn put_reserved(
        &self,
        request: &AgentTurnRequest,
        response: &GenerateTextResponse,
        reservation: &ModelResponseCacheReservation,
    ) -> Result<()> {
        self.store_response(request, response, Some(reservation))
    }

    fn renew_reserved(
        &self,
        request: &AgentTurnRequest,
        reservation: &ModelResponseCacheReservation,
    ) -> Option<Duration> {
        if self.single_flight_timeout.is_zero() {
            return None;
        }
        let key = Self::key(request).ok()?;
        let mut state = self.state.lock().ok()?;
        if !state
            .reservations
            .get(&key)
            .is_some_and(|owner| owner.same_acquisition(reservation))
        {
            return None;
        }
        let expires = Instant::now().checked_add(self.single_flight_timeout)?;
        state.in_flight.insert(key, expires);
        drop(state);
        Some(self.single_flight_timeout / 3)
    }

    fn abort_reserved(
        &self,
        request: &AgentTurnRequest,
        reservation: &ModelResponseCacheReservation,
    ) {
        let Ok(key) = Self::key(request) else {
            return;
        };
        if let Ok(mut state) = self.state.lock()
            && state
                .reservations
                .get(&key)
                .is_some_and(|owner| owner.same_acquisition(reservation))
        {
            state.reservations.remove(&key);
            state.in_flight.remove(&key);
            drop(state);
            self.changed.notify_all();
            self.changed_async.notify_waiters();
        }
    }

    fn put(&self, request: &AgentTurnRequest, response: &GenerateTextResponse) -> Result<()> {
        self.store_response(request, response, None)
    }

    fn abort(&self, request: &AgentTurnRequest) {
        let Ok(key) = Self::key(request) else {
            return;
        };
        if let Ok(mut state) = self.state.lock() {
            // Unowned legacy operations cannot release an owned acquisition.
            if !state.reservations.contains_key(&key) {
                state.in_flight.remove(&key);
                drop(state);
                self.changed.notify_all();
                self.changed_async.notify_waiters();
            }
        }
    }

    fn invalidate(&self, request: &AgentTurnRequest) -> Result<()> {
        let key = Self::key(request)?;
        let mut state = self
            .state
            .lock()
            .map_err(|error| BcodeError::Cache(error.to_string()))?;
        state.entries.remove(&key);
        state.in_flight.remove(&key);
        state.reservations.remove(&key);
        drop(state);
        self.changed.notify_all();
        self.changed_async.notify_waiters();
        Ok(())
    }
}

enum CacheLookupStep {
    Ready(Option<Box<GenerateTextResponse>>),
    Wait(Duration),
}

impl InMemoryModelResponseCache {
    fn lookup(
        &self,
        request: &AgentTurnRequest,
        reservation: Option<&ModelResponseCacheReservation>,
    ) -> Result<Option<GenerateTextResponse>> {
        match self.lookup_step(request, reservation, true)? {
            CacheLookupStep::Ready(response) => Ok(response.map(|response| *response)),
            CacheLookupStep::Wait(_) => unreachable!("blocking lookup waits internally"),
        }
    }

    fn lookup_step(
        &self,
        request: &AgentTurnRequest,
        reservation: Option<&ModelResponseCacheReservation>,
        blocking: bool,
    ) -> Result<CacheLookupStep> {
        let key = Self::key(request)?;
        let mut state = self
            .state
            .lock()
            .map_err(|error| BcodeError::Cache(error.to_string()))?;
        loop {
            if request.cancellation.is_cancelled() {
                return Err(BcodeError::Runtime(RuntimeError::Cancelled));
            }
            let now = Instant::now();
            if let Some(entry) = state.entries.get(&key) {
                if entry.expires_at > now {
                    return Ok(CacheLookupStep::Ready(Some(Box::new(
                        entry.response.clone(),
                    ))));
                }
                state.entries.remove(&key);
            }
            let lease_expires = state.in_flight.get(&key).copied();
            if lease_expires.is_none_or(|expires| expires <= now) {
                let expires = now.checked_add(self.single_flight_timeout).ok_or_else(|| {
                    BcodeError::Cache("single-flight duration exceeds clock range".into())
                })?;
                if lease_expires.is_some() {
                    state.in_flight.remove(&key);
                }
                if state.in_flight.len() >= self.capacity.get() {
                    let revoked: Vec<_> = state
                        .in_flight
                        .iter()
                        .filter(|(_, deadline)| **deadline <= now)
                        .map(|(key, _)| key.clone())
                        .collect();
                    for expired_key in revoked {
                        state.in_flight.remove(&expired_key);
                        state.reservations.remove(&expired_key);
                    }
                }
                if state.in_flight.len() >= self.capacity.get() {
                    return Err(BcodeError::Cache("cache miss capacity exhausted".into()));
                }
                state.reservations.remove(&key);
                if let Some(reservation) = reservation {
                    state.reservations.insert(key.clone(), reservation.clone());
                }
                state.in_flight.insert(key, expires);
                return Ok(CacheLookupStep::Ready(None));
            }
            let wait = lease_expires
                .expect("checked in-flight lease")
                .saturating_duration_since(now)
                .min(Duration::from_millis(50));
            if !blocking {
                return Ok(CacheLookupStep::Wait(wait));
            }
            let (next_state, _) = self
                .changed
                .wait_timeout(state, wait)
                .map_err(|error| BcodeError::Cache(error.to_string()))?;
            state = next_state;
        }
    }

    fn store_response(
        &self,
        request: &AgentTurnRequest,
        response: &GenerateTextResponse,
        reservation: Option<&ModelResponseCacheReservation>,
    ) -> Result<()> {
        let key = Self::key(request)?;
        let mut state = self
            .state
            .lock()
            .map_err(|error| BcodeError::Cache(error.to_string()))?;
        if request.cancellation.is_cancelled() {
            return Err(BcodeError::Runtime(RuntimeError::Cancelled));
        }
        // An expired lease only lets a follower take over. Until one does, the owner may store.
        let owns_reservation = reservation.map_or_else(
            || !state.reservations.contains_key(&key),
            |reservation| {
                state
                    .reservations
                    .get(&key)
                    .is_some_and(|owner| owner.same_acquisition(reservation))
            },
        );
        if !owns_reservation {
            return Err(BcodeError::CacheReservationLost);
        }
        let expires_at = Instant::now()
            .checked_add(self.ttl)
            .ok_or_else(|| BcodeError::Cache("cache TTL exceeds clock range".into()))?;
        state.next_sequence = state.next_sequence.saturating_add(1);
        let sequence = state.next_sequence;
        state.entries.insert(
            key.clone(),
            InMemoryCacheEntry {
                response: response.clone(),
                expires_at,
                sequence,
            },
        );
        state.in_flight.remove(&key);
        state.reservations.remove(&key);
        while state.entries.len() > self.capacity.get() {
            let oldest = state
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.sequence)
                .map(|(key, _)| key.clone());
            if let Some(oldest) = oldest {
                state.entries.remove(&oldest);
            }
        }
        drop(state);
        self.changed.notify_all();
        self.changed_async.notify_waiters();
        Ok(())
    }
}

fn record_cache_lookup(request: &AgentTurnRequest, cache_hit: bool) {
    tracing::info!(
        target: "bcode::sdk",
        event = "bcode.cache_lookup",
        cache_hit,
        provider_id = request.provider_plugin_id.as_deref().unwrap_or(""),
        model_id = %request.model_id,
    );
}

fn record_cache_bypass(request: &AgentTurnRequest) {
    tracing::info!(
        target: "bcode::sdk",
        event = "bcode.cache_bypass",
        provider_id = request.provider_plugin_id.as_deref().unwrap_or(""),
        model_id = %request.model_id,
    );
}

fn record_cache_store(request: &AgentTurnRequest) {
    tracing::info!(
        target: "bcode::sdk",
        event = "bcode.cache_store",
        provider_id = request.provider_plugin_id.as_deref().unwrap_or(""),
        model_id = %request.model_id,
    );
}

/// Why a response was not stored, without any text from the adapter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CacheStoreFailure {
    /// The request was cancelled before storage ended.
    Cancelled,
    /// The adapter reported that this request no longer owns the reservation.
    OwnershipLost,
    /// The adapter returned another error.
    Adapter,
    /// The adapter panicked.
    Panic,
}

impl CacheStoreFailure {
    const fn category(self) -> &'static str {
        match self {
            Self::Cancelled => "cancelled",
            Self::OwnershipLost => "ownership_lost",
            Self::Adapter => "adapter_error",
            Self::Panic => "panic",
        }
    }
}

impl From<BcodeError> for CacheStoreFailure {
    fn from(error: BcodeError) -> Self {
        match error {
            BcodeError::CacheReservationLost => Self::OwnershipLost,
            _ => Self::Adapter,
        }
    }
}

fn record_cache_store_failure(request: &AgentTurnRequest, failure: CacheStoreFailure) {
    tracing::warn!(
        target: "bcode::sdk",
        event = "bcode.cache_store_failed",
        cache_failure = failure.category(),
        provider_id = request.provider_plugin_id.as_deref().unwrap_or(""),
        model_id = %request.model_id,
    );
}

fn record_cost_estimate(
    request: &AgentTurnRequest,
    pricing: Option<&ModelPricingInfo>,
    usage: Option<&TokenUsage>,
) {
    let estimate = pricing
        .zip(usage)
        .and_then(|(pricing, usage)| pricing.estimate_cost(usage));
    let (currency, total_micros, source, cost_available) =
        estimate
            .as_ref()
            .map_or(("", 0, "unavailable", false), |estimate| {
                (
                    estimate.currency.as_str(),
                    estimate.total_micros,
                    pricing_source_label(estimate.source),
                    true,
                )
            });
    tracing::info!(
        target: "bcode::sdk",
        event = "bcode.cost_estimate",
        provider_id = request.provider_plugin_id.as_deref().unwrap_or(""),
        model_id = %request.model_id,
        currency,
        total_micros,
        pricing_source = source,
        cost_available,
        estimated = true,
    );
}

const fn pricing_source_label(source: ModelPricingSource) -> &'static str {
    match source {
        ModelPricingSource::UserOverride => "user_override",
        ModelPricingSource::ProviderApi => "provider_api",
        ModelPricingSource::RemoteCatalog => "remote_catalog",
        ModelPricingSource::BundledCatalog => "bundled_catalog",
        ModelPricingSource::PatternMatch => "pattern_match",
        ModelPricingSource::Unknown => "unknown",
    }
}

// The miss owner travels through blocking tasks as well as the caller's future.
// Dropping either side must release the reservation, including an abandoned lookup result.
struct ResponseCacheMiss {
    cache: Arc<dyn ModelResponseCache>,
    request: AgentTurnRequest,
    reservation: ModelResponseCacheReservation,
    completed: bool,
}

/// Shortest wait between two lease renewals, whatever interval an adapter asks for.
const MIN_CACHE_LEASE_RENEWAL_INTERVAL: Duration = Duration::from_millis(1);

impl ResponseCacheMiss {
    fn renew(&self) -> Option<Duration> {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.cache.renew_reserved(&self.request, &self.reservation)
        }))
        .unwrap_or_else(|_| {
            tracing::error!(
                target: "bcode::sdk",
                event = "bcode.cache_renew_failed",
                "cache renewal callback panicked; a follower may repeat this request"
            );
            None
        })
    }

    /// Drive `work` to completion, renewing this miss's lease for as long as `work` is polled.
    async fn hold_during<F>(&self, work: F) -> F::Output
    where
        F: std::future::Future + Unpin,
    {
        let renewal = async {
            while let Some(interval) = self.renew() {
                switchy::unsync::time::sleep(interval.max(MIN_CACHE_LEASE_RENEWAL_INTERVAL)).await;
            }
            std::future::pending::<std::convert::Infallible>().await
        };
        switchy::unsync::select! {
            biased;
            output = work => output,
            never = renewal => match never {},
        }
    }

    fn store(
        mut self,
        response: &GenerateTextResponse,
    ) -> std::result::Result<(), CacheStoreFailure> {
        if self.request.cancellation.is_cancelled() {
            return Err(CacheStoreFailure::Cancelled);
        }
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.cache
                .put_reserved(&self.request, response, &self.reservation)
        }))
        .map_err(|_| CacheStoreFailure::Panic)??;
        self.completed = true;
        Ok(())
    }
}

impl Drop for ResponseCacheMiss {
    fn drop(&mut self) {
        if !self.completed
            && std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                self.cache.abort_reserved(&self.request, &self.reservation);
            }))
            .is_err()
        {
            tracing::error!(
                target: "bcode::sdk",
                event = "bcode.cache_abort_failed",
                "cache abort callback panicked; reservation cleanup is unverified"
            );
        }
    }
}

async fn response_cache_get(
    cache: Arc<dyn ModelResponseCache>,
    request: AgentTurnRequest,
) -> Result<(Option<GenerateTextResponse>, Option<ResponseCacheMiss>)> {
    let cancellation = request.cancellation.clone();
    if cancellation.is_cancelled() {
        return Err(BcodeError::Runtime(RuntimeError::Cancelled));
    }
    let reservation = ModelResponseCacheReservation::new();
    // Own cleanup before polling: a custom asynchronous adapter can acquire work
    // and subsequently yield, fail, or panic.
    let mut miss = ResponseCacheMiss {
        cache: Arc::clone(&cache),
        request: request.clone(),
        reservation: reservation.clone(),
        completed: false,
    };
    {
        use futures::FutureExt as _;
        let asynchronous = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            cache.get_reserved_async(&request, &reservation)
        }))
        .map_err(|_| BcodeError::Cache("cache lookup task failed".into()))?;
        if let Some(lookup) = asynchronous {
            let response = switchy::unsync::select! {
                biased;
                () = cancellation.cancelled() => return Err(BcodeError::Runtime(RuntimeError::Cancelled)),
                result = std::panic::AssertUnwindSafe(lookup).catch_unwind() => result
                    .map_err(|_| BcodeError::Cache("cache lookup task failed".into()))??,
            };
            if response.is_some() {
                miss.completed = true;
                return Ok((response, None));
            }
            return Ok((response, Some(miss)));
        }
    }
    // No async operation was admitted. The blocking path owns its own miss guard.
    miss.completed = true;
    drop(miss);
    let lookup = switchy::unsync::task::spawn_blocking(move || {
        // The request may have been cancelled while this task waited for a worker.
        if request.cancellation.is_cancelled() {
            return Err(BcodeError::Runtime(RuntimeError::Cancelled));
        }
        let mut miss = ResponseCacheMiss {
            cache,
            request,
            reservation: ModelResponseCacheReservation::new(),
            completed: false,
        };
        let response = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            miss.cache.get_reserved(&miss.request, &miss.reservation)
        }))
        .map_err(|_| BcodeError::Cache("cache lookup task failed".into()))??;
        if response.is_some() {
            miss.completed = true;
            return Ok((response, None));
        }
        Ok((response, Some(miss)))
    });
    switchy::unsync::select! {
        biased;
        () = cancellation.cancelled() => Err(BcodeError::Runtime(RuntimeError::Cancelled)),
        result = lookup => result
            .map_err(|_| BcodeError::Cache("cache lookup task failed".into()))?,
    }
}

async fn response_cache_put(
    mut miss: ResponseCacheMiss,
    response: GenerateTextResponse,
) -> std::result::Result<(), CacheStoreFailure> {
    let cancellation = miss.request.cancellation.clone();
    if cancellation.is_cancelled() {
        return Err(CacheStoreFailure::Cancelled);
    }
    {
        use futures::FutureExt as _;
        let asynchronous = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            miss.cache
                .put_reserved_async(&miss.request, &response, &miss.reservation)
        }))
        .map_err(|_| CacheStoreFailure::Panic)?;
        if let Some(storage) = asynchronous {
            switchy::unsync::select! {
                biased;
                () = cancellation.cancelled() => return Err(CacheStoreFailure::Cancelled),
                result = std::panic::AssertUnwindSafe(storage).catch_unwind() => result
                    .map_err(|_| CacheStoreFailure::Panic)??,
            }
            miss.completed = true;
            return Ok(());
        }
    }
    let storage = switchy::unsync::task::spawn_blocking(move || miss.store(&response));
    switchy::unsync::select! {
        biased;
        () = cancellation.cancelled() => Err(CacheStoreFailure::Cancelled),
        result = storage => result
            .map_err(|_| CacheStoreFailure::Panic)?,
    }
}

/// Store an answer whose status is already `Stored`, and return it with the status that holds.
///
/// The model answered and was paid, so only cancellation of the request loses the answer.
async fn store_answer(
    miss: ResponseCacheMiss,
    request: &AgentTurnRequest,
    mut response: GenerateTextResponse,
) -> Result<GenerateTextResponse> {
    match response_cache_put(miss, response.clone()).await {
        Ok(()) => record_cache_store(request),
        Err(_) if request.cancellation.is_cancelled() => {
            return Err(BcodeError::Runtime(RuntimeError::Cancelled));
        }
        Err(failure) => {
            response.cache_status = ModelResponseCacheStatus::Bypassed;
            record_cache_store_failure(request, failure);
        }
    }
    Ok(response)
}

/// Typed application-owned model rate-limit decision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApplicationRateLimitDecision {
    /// Admit this request.
    Allow,
    /// Reject this request before provider execution.
    Deny {
        /// Actionable application-defined reason.
        reason: String,
        /// Absolute Unix retry timestamp when known.
        retry_at_unix: Option<u64>,
    },
}

/// Storage-agnostic application model rate limiter.
///
/// Implementations own synchronization, persistence, keying, windows, and distributed semantics.
/// The complete request exposes provider/model/config identity and application metadata.
pub trait ApplicationRateLimiter: Send + Sync {
    /// Atomically admit or deny one complete model request.
    ///
    /// # Errors
    ///
    /// Returns an error when limiter storage or evaluation fails. Bcode treats this as terminal and
    /// never starts the provider.
    fn check(
        &self,
        request: &AgentTurnRequest,
    ) -> std::result::Result<ApplicationRateLimitDecision, String>;
}

/// Model middleware backed by an application-owned rate limiter.
#[derive(Clone)]
pub struct RateLimitMiddleware {
    limiter_id: String,
    limiter: Arc<dyn ApplicationRateLimiter>,
}

impl fmt::Debug for RateLimitMiddleware {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("RateLimitMiddleware")
            .field("limiter_id", &self.limiter_id)
            .field("limiter", &"<application limiter>")
            .finish()
    }
}

impl RateLimitMiddleware {
    /// Create middleware around an application-owned limiter.
    #[must_use]
    pub fn new(limiter_id: impl Into<String>, limiter: Arc<dyn ApplicationRateLimiter>) -> Self {
        Self {
            limiter_id: limiter_id.into(),
            limiter,
        }
    }
}

impl ModelMiddleware for RateLimitMiddleware {
    fn before_request(&self, request: AgentTurnRequest) -> Result<AgentTurnRequest> {
        match self
            .limiter
            .check(&request)
            .map_err(|message| BcodeError::RateLimiter {
                limiter_id: self.limiter_id.clone(),
                message,
            })? {
            ApplicationRateLimitDecision::Allow => Ok(request),
            ApplicationRateLimitDecision::Deny {
                reason,
                retry_at_unix,
            } => {
                tracing::info!(
                    target: "bcode::sdk",
                    event = "bcode.rate_limit",
                    limiter_id = %self.limiter_id,
                    provider_id = request.provider_plugin_id.as_deref().unwrap_or(""),
                    model_id = %request.model_id,
                    retry_at_unix = retry_at_unix.unwrap_or_default(),
                    reset_available = retry_at_unix.is_some(),
                );
                Err(BcodeError::RateLimited {
                    limiter_id: self.limiter_id.clone(),
                    reason,
                    retry_at_unix,
                })
            }
        }
    }
}

/// Middleware for transport-independent model request and response processing.
///
/// Middleware runs in registration order before provider invocation and in reverse registration
/// order after a successful response. Implementations can enforce budgets/rate limits, redact or
/// transform prompts and messages, attach metadata, inspect usage, populate caches, and emit
/// tracing without depending on TUI or daemon internals.
///
/// Middleware runs once per generation, not for each provider round or retry within it.
pub trait ModelMiddleware: Send + Sync {
    /// Transform or reject a complete model request before provider invocation.
    ///
    /// Middleware can remove tools from the request; a removed tool is neither offered nor run.
    /// Tools that the agent does not enable are dropped from the returned request.
    ///
    /// # Errors
    ///
    /// Returns an error to stop the request before provider execution.
    fn before_request(&self, request: AgentTurnRequest) -> Result<AgentTurnRequest> {
        Ok(request)
    }

    /// Inspect, transform, or reject a successful model response.
    ///
    /// `response.text` is the canonical transformed assistant text. After all response middleware
    /// completes, Bcode synchronizes `response.runtime.text` and rebuilds ordered steps from the
    /// retained runtime events plus that canonical text.
    ///
    /// # Errors
    ///
    /// Returns an error to replace the successful response with a middleware failure.
    fn after_response(
        &self,
        _request: &AgentTurnRequest,
        response: GenerateTextResponse,
    ) -> Result<GenerateTextResponse> {
        Ok(response)
    }
}

/// Ordered collection of model middleware.
#[derive(Clone, Default)]
pub struct ModelMiddlewareStack {
    middleware: Vec<Arc<dyn ModelMiddleware>>,
}

impl fmt::Debug for ModelMiddlewareStack {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ModelMiddlewareStack")
            .field("middleware", &self.middleware.len())
            .finish()
    }
}

impl ModelMiddlewareStack {
    /// Create an empty middleware stack.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Append middleware to the stack.
    #[must_use]
    pub fn layer<M>(mut self, middleware: M) -> Self
    where
        M: ModelMiddleware + 'static,
    {
        self.middleware.push(Arc::new(middleware));
        self
    }

    /// Append shared middleware to the stack.
    #[must_use]
    pub fn shared(mut self, middleware: Arc<dyn ModelMiddleware>) -> Self {
        self.middleware.push(middleware);
        self
    }

    fn before_request(&self, mut request: AgentTurnRequest) -> Result<AgentTurnRequest> {
        for middleware in &self.middleware {
            request = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                middleware.before_request(request)
            }))
            .map_err(|payload| {
                extension_panic("model middleware before_request", payload.as_ref())
            })??;
        }
        Ok(request)
    }

    fn after_response(
        &self,
        request: &AgentTurnRequest,
        mut response: GenerateTextResponse,
    ) -> Result<GenerateTextResponse> {
        for middleware in self.middleware.iter().rev() {
            response = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                middleware.after_response(request, response)
            }))
            .map_err(|payload| {
                extension_panic("model middleware after_response", payload.as_ref())
            })??;
        }
        response.runtime.text.clone_from(&response.text);
        response.steps = generation_steps(&response.runtime);
        Ok(response)
    }
}

/// Typed SDK hook callbacks for logging, tracing, budgets, and safety checks.
#[derive(Clone, Default)]
pub struct AgentHooks {
    before_model: Vec<ModelBeforeHook>,
    after_model: Vec<ModelAfterHook>,
    before_tool: Vec<ToolBeforeHook>,
    after_tool: Vec<ToolAfterHook>,
}

impl fmt::Debug for AgentHooks {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("AgentHooks")
            .field("before_model", &self.before_model.len())
            .field("after_model", &self.after_model.len())
            .field("before_tool", &self.before_tool.len())
            .field("after_tool", &self.after_tool.len())
            .finish()
    }
}

impl AgentHooks {
    /// Create an empty hook set.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Add a hook that runs once before each generation, not before every provider round.
    #[must_use]
    pub fn on_before_model<F>(mut self, hook: F) -> Self
    where
        F: Fn(&ModelCallContext) -> Result<()> + Send + Sync + 'static,
    {
        self.before_model.push(Arc::new(hook));
        self
    }

    /// Add a hook that runs once after each successful generation, not after every provider round.
    #[must_use]
    pub fn on_after_model<F>(mut self, hook: F) -> Self
    where
        F: Fn(&ModelCallContext, &ModelCallOutcome) -> Result<()> + Send + Sync + 'static,
    {
        self.after_model.push(Arc::new(hook));
        self
    }

    /// Add a hook that runs before tool calls.
    #[must_use]
    pub fn on_before_tool<F>(mut self, hook: F) -> Self
    where
        F: Fn(&ToolCallContext) -> Result<()> + Send + Sync + 'static,
    {
        self.before_tool.push(Arc::new(hook));
        self
    }

    /// Add a hook that runs after tool calls that return a response, including error results.
    #[must_use]
    pub fn on_after_tool<F>(mut self, hook: F) -> Self
    where
        F: Fn(&ToolCallContext, &ToolCallOutcome) -> Result<()> + Send + Sync + 'static,
    {
        self.after_tool.push(Arc::new(hook));
        self
    }

    fn run_before_model(&self, context: &ModelCallContext) -> Result<()> {
        for hook in &self.before_model {
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| hook(context)))
                .map_err(|payload| extension_panic("before-model hook", payload.as_ref()))??;
        }
        Ok(())
    }

    fn run_after_model(
        &self,
        context: &ModelCallContext,
        outcome: &ModelCallOutcome,
    ) -> Result<()> {
        for hook in &self.after_model {
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| hook(context, outcome)))
                .map_err(|payload| extension_panic("after-model hook", payload.as_ref()))??;
        }
        Ok(())
    }

    fn run_before_tool(&self, context: &ToolCallContext) -> Result<()> {
        for hook in &self.before_tool {
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| hook(context)))
                .map_err(|payload| extension_panic("before-tool hook", payload.as_ref()))??;
        }
        Ok(())
    }

    fn run_after_tool(&self, context: &ToolCallContext, outcome: &ToolCallOutcome) -> Result<()> {
        for hook in &self.after_tool {
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| hook(context, outcome)))
                .map_err(|payload| extension_panic("after-tool hook", payload.as_ref()))??;
        }
        Ok(())
    }
}

fn extension_panic(boundary: &'static str, payload: &(dyn std::any::Any + Send)) -> BcodeError {
    let detail = payload
        .downcast_ref::<&str>()
        .map_or_else(
            || payload.downcast_ref::<String>().map(String::as_str),
            |message| Some(*message),
        )
        .unwrap_or("non-string panic payload");
    BcodeError::Hook(format!("{boundary} panicked: {detail}"))
}

type InlineToolFuture = std::pin::Pin<
    Box<
        dyn std::future::Future<Output = std::result::Result<ToolInvocationResponse, String>>
            + Send,
    >,
>;
type InlineToolHandler =
    Arc<dyn Fn(ToolInvocationDescriptor, InvocationScope) -> InlineToolFuture + Send + Sync>;
type InlineToolPolicyPreparationFn =
    dyn Fn(&ToolPreparationRequest) -> ToolPolicyPreparation + Send + Sync;
type InlineToolPolicyPreparation = Arc<InlineToolPolicyPreparationFn>;
type ProviderFactory = Arc<dyn Fn() -> Box<dyn ModelProviderInvoker> + Send + Sync>;

#[derive(Debug, Default)]
struct DiscardingSdkTurnEventSink;

impl TurnEventSink for DiscardingSdkTurnEventSink {
    fn emit(&self, _event: ScopedTurnEvent) -> bool {
        true
    }
}

/// Explicit policy for renderer-free invocation exchanges.
#[derive(Clone)]
pub enum HeadlessExchangePolicy {
    /// Reject every exchange with a structured failure.
    Reject,
    /// Resolve exchanges with a caller callback.
    Callback(Arc<dyn Fn(ToolExchangeRequest) -> ToolExchangeResolution + Send + Sync>),
    /// Forward exchanges to another broker.
    Forward(Arc<dyn InvocationExchangeBroker>),
    /// Respond to every exchange with the configured opaque payload.
    AutoResponse(serde_json::Value),
}

impl fmt::Debug for HeadlessExchangePolicy {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Reject => formatter.write_str("Reject"),
            Self::Callback(_) => formatter.write_str("Callback(<callback>)"),
            Self::Forward(_) => formatter.write_str("Forward(<broker>)"),
            Self::AutoResponse(payload) => formatter
                .debug_tuple("AutoResponse")
                .field(payload)
                .finish(),
        }
    }
}

impl InvocationExchangeBroker for HeadlessExchangePolicy {
    fn request(
        &self,
        request: ToolExchangeRequest,
    ) -> InvocationCapabilityFuture<'_, ToolExchangeResolution> {
        match self {
            Self::Reject => Box::pin(async {
                ToolExchangeResolution::Failed {
                    code: "headless_exchange_rejected".to_string(),
                    message: "headless host rejected the invocation exchange".to_string(),
                }
            }),
            Self::Callback(callback) => {
                let resolution = callback(request);
                Box::pin(async move { resolution })
            }
            Self::Forward(broker) => broker.request(request),
            Self::AutoResponse(payload) => {
                let payload = payload.clone();
                Box::pin(async move { ToolExchangeResolution::Responded { payload } })
            }
        }
    }
}

fn finish_text_response(
    finalizer: &mut Option<TextStreamFinalizer>,
    response: AgentTurnResponse,
) -> TextStreamItem {
    let Some(finalizer) = finalizer.take() else {
        let error = BcodeError::Hook(
            "text stream terminal response was finalized more than once".to_string(),
        );
        record_sdk_error(&error);
        return TextStreamItem::Error(error);
    };
    let response = GenerateTextResponse::from(response);
    record_cost_estimate(
        &finalizer.request,
        finalizer.model_pricing.as_ref(),
        response.runtime.usage.as_ref(),
    );
    let response = finalizer
        .middleware
        .after_response(&finalizer.request, response)
        .and_then(|response| {
            finalizer.hooks.run_after_model(
                &finalizer.context,
                &ModelCallOutcome {
                    response: response.clone(),
                },
            )?;
            Ok(response)
        });
    match response {
        Ok(response) => TextStreamItem::Finished(response),
        Err(error) => {
            record_sdk_error(&error);
            TextStreamItem::Error(error)
        }
    }
}

fn record_sdk_error(error: &BcodeError) {
    tracing::info!(
        target: "bcode::sdk",
        event = "bcode.error",
        error_origin = bcode_error_origin(error),
    );
}

const fn bcode_error_origin(error: &BcodeError) -> &'static str {
    match error {
        BcodeError::Runtime(_) => "runtime",
        BcodeError::Hook(_) => "hook",
        BcodeError::Cache(_) | BcodeError::CacheReservationLost => "cache",
        BcodeError::RateLimited { .. } | BcodeError::RateLimiter { .. } => "rate_limit",
        BcodeError::ToolExecution(_) => "tool",
        BcodeError::StructuredOutput(_)
        | BcodeError::StructuredInvalidJson(_)
        | BcodeError::StructuredInvalidSchema(_)
        | BcodeError::StructuredSchemaValidation(_)
        | BcodeError::StructuredDecode(_)
        | BcodeError::StructuredRepairExhausted(_)
        | BcodeError::StructuredStreamingRepairsUnsupported { .. } => "structured_output",
        _ => "sdk",
    }
}

/// Keep only the tools of `request` that `available` has, and return exactly those.
fn narrow_offered_tools(
    request: &mut AgentTurnRequest,
    available: &UnifiedToolCatalog,
) -> UnifiedToolCatalog {
    let mut offered = UnifiedToolCatalog::new();
    request.tools.retain(|definition| {
        available
            .find_tool(&definition.name)
            .map(|tool| offered.insert(tool))
            .is_some()
    });
    offered
}

/// Planner and tool catalog of one turn, kept in step with each other.
///
/// The host's planner may return another request for each round. As a planner, this narrows that
/// request to the tools of the turn. As a catalog, it then resolves only the tools of the request
/// planned last, which is the one that produced the calls being run.
struct RoundTools {
    planner: Arc<dyn ProviderRoundPlanner>,
    turn: UnifiedToolCatalog,
    round: Mutex<UnifiedToolCatalog>,
}

impl RoundTools {
    fn new(planner: Arc<dyn ProviderRoundPlanner>, turn: UnifiedToolCatalog) -> Self {
        Self {
            planner,
            turn,
            round: Mutex::new(UnifiedToolCatalog::new()),
        }
    }

    fn round(&self) -> std::sync::MutexGuard<'_, UnifiedToolCatalog> {
        self.round
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl ProviderRoundPlanner for RoundTools {
    fn plan_round<'a>(
        &'a self,
        context: ProviderRoundPlanContext<'a>,
    ) -> RuntimeFuture<'a, ProviderRoundPlan> {
        let plan = self.planner.plan_round(context);
        Box::pin(async move {
            let mut plan = plan.await?;
            if let ProviderRoundPlan::Proceed { request }
            | ProviderRoundPlan::RetryAfter { request, .. } = &mut plan
            {
                *self.round() = narrow_offered_tools(request, &self.turn);
            }
            Ok(plan)
        })
    }
}

impl ToolCatalog for RoundTools {
    fn tools(&self) -> Vec<RegisteredTool> {
        self.round().tools()
    }

    fn find_tool(&self, name: &str) -> Option<RegisteredTool> {
        self.round().find_tool(name)
    }
}

/// Item produced by the generic scoped agent stream.
#[derive(Debug)]
pub enum ScopedAgentStreamItem {
    /// Runtime, invocation lifecycle, or contribution event accepted by the canonical turn scope.
    Event(ScopedTurnEvent),
    /// Completed provider/tool orchestration response.
    Finished(GenerateTextResponse),
    /// Error that terminated provider/tool orchestration.
    Error(BcodeError),
}

pin_project! {
    /// Generic stream for one complete provider/tool turn across every scoped event family.
    pub struct ScopedAgentStream {
        #[pin]
        stream: Option<bcode_agent_runtime::AgentLoopStream>,
        observer: Arc<SdkToolRoundObserver>,
        finalizer: Option<TextStreamFinalizer>,
        pending: Option<ScopedAgentStreamItem>,
    }
}

impl fmt::Debug for ScopedAgentStream {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ScopedAgentStream")
            .field("active", &self.stream.is_some())
            .field("pending", &self.pending.is_some())
            .finish_non_exhaustive()
    }
}

impl ScopedAgentStream {
    /// Request cancellation while retaining terminal-outcome observation.
    ///
    /// This is idempotent and does not acknowledge provider resource release.
    pub fn cancel(&self) {
        if let Some(stream) = &self.stream {
            stream.cancel();
        }
    }

    fn map_item(
        &mut self,
        item: bcode_agent_runtime::AgentLoopStreamItem,
    ) -> ScopedAgentStreamItem {
        match item {
            bcode_agent_runtime::AgentLoopStreamItem::Event(event) => {
                ScopedAgentStreamItem::Event(event)
            }
            bcode_agent_runtime::AgentLoopStreamItem::Finished(response) => {
                match finish_text_response(&mut self.finalizer, response) {
                    TextStreamItem::Finished(response) => ScopedAgentStreamItem::Finished(response),
                    TextStreamItem::Error(error) => ScopedAgentStreamItem::Error(error),
                    TextStreamItem::Event(_) | TextStreamItem::ScopedEvent(_) => {
                        unreachable!("finalization cannot produce an event")
                    }
                }
            }
            bcode_agent_runtime::AgentLoopStreamItem::Error(error) => {
                self.finalizer = None;
                ScopedAgentStreamItem::Error(
                    self.observer
                        .take_error()
                        .unwrap_or(BcodeError::Runtime(error)),
                )
            }
        }
    }

    /// Receive the next scoped stream item.
    ///
    /// This convenience method is equivalent to `futures::StreamExt::next` and does not require
    /// importing the extension trait.
    pub async fn next(&mut self) -> Option<ScopedAgentStreamItem> {
        if let Some(item) = self.pending.take() {
            return Some(item);
        }
        let item = self.stream.as_mut()?.next().await?;
        let item = self.map_item(item);
        if matches!(
            item,
            ScopedAgentStreamItem::Finished(_) | ScopedAgentStreamItem::Error(_)
        ) {
            self.stream = None;
        }
        Some(item)
    }
}

impl Stream for ScopedAgentStream {
    type Item = ScopedAgentStreamItem;

    fn poll_next(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let mut this = self.project();
        if let Some(item) = this.pending.take() {
            return Poll::Ready(Some(item));
        }
        let item = match this.stream.as_mut().as_pin_mut() {
            Some(stream) => match stream.poll_next(context) {
                Poll::Ready(Some(item)) => item,
                Poll::Ready(None) => return Poll::Ready(None),
                Poll::Pending => return Poll::Pending,
            },
            None => return Poll::Ready(None),
        };
        let item = map_scoped_stream_item(this.observer, this.finalizer, item);
        if matches!(
            item,
            ScopedAgentStreamItem::Finished(_) | ScopedAgentStreamItem::Error(_)
        ) {
            this.stream.set(None);
        }
        Poll::Ready(Some(item))
    }
}

fn map_scoped_stream_item(
    observer: &SdkToolRoundObserver,
    finalizer: &mut Option<TextStreamFinalizer>,
    item: bcode_agent_runtime::AgentLoopStreamItem,
) -> ScopedAgentStreamItem {
    match item {
        bcode_agent_runtime::AgentLoopStreamItem::Event(event) => {
            ScopedAgentStreamItem::Event(event)
        }
        bcode_agent_runtime::AgentLoopStreamItem::Finished(response) => {
            match finish_text_response(finalizer, response) {
                TextStreamItem::Finished(response) => ScopedAgentStreamItem::Finished(response),
                TextStreamItem::Error(error) => ScopedAgentStreamItem::Error(error),
                TextStreamItem::Event(_) | TextStreamItem::ScopedEvent(_) => {
                    unreachable!("finalization cannot produce an event")
                }
            }
        }
        bcode_agent_runtime::AgentLoopStreamItem::Error(error) => {
            *finalizer = None;
            ScopedAgentStreamItem::Error(
                observer.take_error().unwrap_or(BcodeError::Runtime(error)),
            )
        }
    }
}

struct SdkToolRoundObserver {
    agent_name: Option<String>,
    hooks: AgentHooks,
    /// Inline tools whose handler failures end the turn.
    turn_failing_tools: BTreeSet<String>,
    error: Mutex<Option<BcodeError>>,
}

impl fmt::Debug for SdkToolRoundObserver {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SdkToolRoundObserver")
            .field("agent_name", &self.agent_name)
            .field("hooks", &self.hooks)
            .field("turn_failing_tools", &self.turn_failing_tools)
            .finish_non_exhaustive()
    }
}

impl SdkToolRoundObserver {
    fn new(agent: &Agent) -> Self {
        // A custom invoker decides itself what a failure is.
        let turn_failing_tools = if agent.tool_failure_policy == ToolFailurePolicy::FailTurn
            && agent.tool_invoker.is_none()
        {
            agent
                .tool_catalog
                .tools()
                .into_iter()
                .filter(|tool| matches!(tool.source, ToolSource::Inline))
                .map(|tool| tool.definition.name)
                .collect()
        } else {
            BTreeSet::new()
        };
        Self {
            agent_name: agent.name.clone(),
            hooks: agent.hooks.clone(),
            turn_failing_tools,
            error: Mutex::new(None),
        }
    }
    fn record_error(&self, error: BcodeError) -> RuntimeError {
        let message = error.to_string();
        *self
            .error
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(error);
        RuntimeError::HostExtension(message)
    }

    fn take_error(&self) -> Option<BcodeError> {
        self.error
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
    }
}

impl ToolRoundObserver for SdkToolRoundObserver {
    fn before_tool_batch(&self, calls: &[ToolCall]) -> bcode_agent_runtime::Result<()> {
        for call in calls {
            self.hooks
                .run_before_tool(&ToolCallContext {
                    agent_name: self.agent_name.clone(),
                    call: call.clone(),
                })
                .map_err(|error| self.record_error(error))?;
        }
        Ok(())
    }

    fn after_tool_call(
        &self,
        call: &ToolCall,
        output: &ToolExecutionOutput,
    ) -> bcode_agent_runtime::Result<()> {
        self.hooks
            .run_after_tool(
                &ToolCallContext {
                    agent_name: self.agent_name.clone(),
                    call: call.clone(),
                },
                &ToolCallOutcome {
                    output: output.clone(),
                },
            )
            .map_err(|error| self.record_error(error))
    }

    fn failure_ends_turn(&self, call: &ToolCall, error: &RuntimeError) -> bool {
        // Denied, unprepared and unknown calls never reached a handler.
        matches!(error, RuntimeError::ToolExecution { .. })
            && self.turn_failing_tools.contains(&call.name)
    }
}

fn structured_prompt(prompt: &str, options: &StructuredOutputOptions) -> String {
    format!(
        "{prompt}\n\nReturn only a JSON object that matches this JSON Schema. Do not wrap it in Markdown fences or include explanatory text.\nSchema name: {name}\nSchema:\n{schema}",
        name = options.name,
        schema = options.schema
    )
}

fn repair_prompt(
    original_prompt: &str,
    options: &StructuredOutputOptions,
    invalid_output: &str,
    error: &BcodeError,
) -> String {
    format!(
        "{base}\n\nThe previous response was invalid. Error: {error}\nPrevious response:\n{invalid_output}\n\nReturn a corrected JSON object only.",
        base = structured_prompt(original_prompt, options),
    )
}

fn decode_structured_output<T>(schema: &serde_json::Value, text: &str) -> Result<T>
where
    T: DeserializeOwned,
{
    let value = match extract_structured_json(schema, text) {
        Ok(value) => value,
        Err(BcodeError::StructuredInvalidJson(original)) => {
            match bcode_model_provider_runtime::extract_structured_json_candidate(text, |_| true) {
                Ok(value) => value,
                Err(_) => return Err(BcodeError::StructuredInvalidJson(original)),
            }
        }
        Err(error) => return Err(error),
    };
    validate_json_schema(schema, &value)?;
    serde_json::from_value(value).map_err(|error| BcodeError::StructuredDecode(error.to_string()))
}

fn extract_structured_json(schema: &serde_json::Value, text: &str) -> Result<serde_json::Value> {
    let validator = jsonschema::validator_for(schema)
        .map_err(|error| BcodeError::StructuredInvalidSchema(error.to_string()))?;
    bcode_model_provider_runtime::extract_structured_json_candidate(text, |value| {
        validator.is_valid(value)
    })
    .map_err(BcodeError::StructuredInvalidJson)
}

fn json_object_slice(text: &str) -> Option<&str> {
    let start = text.find('{')?;
    let end = text.rfind('}')?;
    (start <= end).then_some(&text[start..=end])
}

/// Validate and decode what the model sent to a typed tool.
///
/// The inner `Err` is the answer to wrong arguments. They are the model's mistake, so it gets to
/// correct them whatever the [`ToolFailurePolicy`]. The outer `Err` is a tool that cannot work.
fn decode_typed_tool_input<I>(
    schema: &serde_json::Value,
    arguments: serde_json::Value,
) -> std::result::Result<std::result::Result<I, ToolInvocationResponse>, String>
where
    I: DeserializeOwned,
{
    let validator = jsonschema::validator_for(schema)
        .map_err(|error| format!("invalid generated typed tool schema: {error}"))?;
    let errors = validator
        .iter_errors(&arguments)
        .map(|error| error.to_string())
        .collect::<Vec<_>>()
        .join("; ");
    let decoded = if errors.is_empty() {
        serde_json::from_value(arguments)
            .map_err(|error| format!("invalid typed tool arguments: {error}"))
    } else {
        Err(format!(
            "typed tool input failed schema validation: {errors}"
        ))
    };
    Ok(decoded.map_err(|output| ToolInvocationResponse {
        output,
        is_error: true,
        content: Vec::new(),
        full_output: None,
        result: None,
    }))
}

fn typed_tool_success_response<O>(output: O) -> std::result::Result<ToolInvocationResponse, String>
where
    O: Serialize,
{
    let value = serde_json::to_value(output)
        .map_err(|error| format!("failed to serialize typed tool result: {error}"))?;
    let encoded = serde_json::to_string(&value)
        .map_err(|error| format!("failed to encode typed tool result: {error}"))?;
    Ok(ToolInvocationResponse {
        output: encoded.clone(),
        is_error: false,
        content: Vec::new(),
        full_output: None,
        result: Some(ToolInvocationResult::Json { value: encoded }),
    })
}

fn typed_tool_error_response<D>(
    error: ToolApplicationError<D>,
) -> std::result::Result<ToolInvocationResponse, String>
where
    D: Serialize,
{
    let model_message = error.model_message.clone();
    let mut value = serde_json::to_value(error)
        .map_err(|error| format!("failed to serialize typed tool application error: {error}"))?;
    value
        .as_object_mut()
        .expect("ToolApplicationError must serialize as an object")
        .insert(
            "status".to_string(),
            serde_json::Value::String("error".to_string()),
        );
    let encoded = serde_json::to_string(&value)
        .map_err(|error| format!("failed to encode typed tool application error: {error}"))?;
    Ok(ToolInvocationResponse {
        output: model_message,
        is_error: true,
        content: Vec::new(),
        full_output: None,
        result: Some(ToolInvocationResult::Json { value: encoded }),
    })
}

fn json_value_from_text(text: &str) -> Option<serde_json::Value> {
    if let Some(slice) = json_object_slice(text) {
        return serde_json::from_str(slice).ok();
    }
    let start = text.find('{')?;
    let partial = &text[start..];
    let error = serde_json::from_str::<serde_json::Value>(partial).expect_err(
        "a partial structured value without a closing object delimiter cannot be valid JSON",
    );
    if error.classify() != serde_json::error::Category::Eof {
        return None;
    }
    serde_json::from_str(&partial_json_fixer::fix_json(partial)).ok()
}

fn validate_json_schema(schema: &serde_json::Value, value: &serde_json::Value) -> Result<()> {
    let validator = jsonschema::validator_for(schema)
        .map_err(|error| BcodeError::StructuredInvalidSchema(error.to_string()))?;
    if validator.is_valid(value) {
        Ok(())
    } else {
        let errors = validator
            .iter_errors(value)
            .map(|error| error.to_string())
            .collect::<Vec<_>>()
            .join("; ");
        Err(BcodeError::StructuredSchemaValidation(errors))
    }
}

fn user_message(text: impl Into<String>) -> ModelMessage {
    ModelMessage {
        role: MessageRole::User,
        content: vec![ModelContentBlock::Text { text: text.into() }],
    }
}

fn assistant_message(text: impl Into<String>) -> ModelMessage {
    ModelMessage {
        role: MessageRole::Assistant,
        content: vec![ModelContentBlock::Text { text: text.into() }],
    }
}

fn transcript_messages_from_response(response: &GenerateTextResponse) -> Vec<ModelMessage> {
    let mut messages = Vec::new();
    let mut assistant_content = Vec::new();
    for step in &response.steps {
        match step {
            GenerationStep::Model { text, .. } => {
                if !text.is_empty() {
                    assistant_content.push(ModelContentBlock::Text { text: text.clone() });
                }
            }
            GenerationStep::ToolCall { call, .. } => {
                assistant_content.push(ModelContentBlock::ToolCall { call: call.clone() });
            }
            GenerationStep::ToolResult { result, .. } => {
                if !assistant_content.is_empty() {
                    messages.push(ModelMessage {
                        role: MessageRole::Assistant,
                        content: std::mem::take(&mut assistant_content),
                    });
                }
                messages.push(ModelMessage {
                    role: MessageRole::Tool,
                    content: vec![ModelContentBlock::ToolResult {
                        result: result.clone(),
                    }],
                });
            }
            GenerationStep::FinalResponse { .. } => {}
        }
    }
    if !assistant_content.is_empty() {
        messages.push(ModelMessage {
            role: MessageRole::Assistant,
            content: assistant_content,
        });
    }
    if messages.is_empty() && !response.text.is_empty() {
        messages.push(assistant_message(response.text.clone()));
    }
    messages
}

fn text_from_message(message: &ModelMessage) -> Option<String> {
    message.content.iter().find_map(|block| match block {
        ModelContentBlock::Text { text } => Some(text.clone()),
        _ => None,
    })
}

/// Policy for inline tool handler failures.
///
/// A handler fails by returning an `Err` with a message.
///
/// The policy does not apply to plugin-backed tools or to a custom
/// [`AgentBuilder::tool_invoker`]. A [`ToolApplicationError`] and arguments that do not match a
/// typed tool are always returned to the model.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ToolFailurePolicy {
    /// End the turn with [`RuntimeError::ToolExecution`]; the model does not see the failure.
    ///
    /// The other tool calls of the same model response still run first, also those that had not
    /// started. An [`AgentSession`] records nothing of the turn, whatever its tools did.
    /// [`Agent::execute_tool_call`] returns the error as well.
    #[default]
    FailTurn,
    /// Convert the failure into an error tool result so the model can recover.
    ReturnToModel,
}

#[derive(Clone)]
struct SdkToolInvoker {
    handlers: BTreeMap<String, InlineToolHandler>,
    policy_preparations: BTreeMap<String, InlineToolPolicyPreparation>,
    failure_policy: ToolFailurePolicy,
    #[cfg(feature = "embedded-plugins")]
    session_id: SessionId,
    #[cfg(feature = "embedded-plugins")]
    plugins: Option<bcode_plugin::PluginRuntimeHost>,
    #[cfg(feature = "embedded-plugins")]
    read_policy: Option<ReadPolicy>,
}

/// The policy that judged a plugin tool's call, for the paths the call finds.
#[cfg(feature = "embedded-plugins")]
#[derive(Clone)]
struct ReadPolicy {
    policy: Arc<dyn PermissionPolicy>,
    context: RuntimePermissionContext,
}

impl fmt::Debug for SdkToolInvoker {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut debug = formatter.debug_struct("SdkToolInvoker");
        debug.field("tools", &self.handlers.keys().collect::<Vec<_>>());
        debug.field(
            "policy_preparations",
            &self.policy_preparations.keys().collect::<Vec<_>>(),
        );
        debug.field("failure_policy", &self.failure_policy);
        #[cfg(feature = "embedded-plugins")]
        debug.field("session_id", &self.session_id);
        #[cfg(feature = "embedded-plugins")]
        debug.field("plugins", &self.plugins.is_some());
        #[cfg(feature = "embedded-plugins")]
        debug.field("read_policy", &self.read_policy.is_some());
        debug.finish()
    }
}

impl ToolInvoker for SdkToolInvoker {
    fn prepare_tool<'a>(
        &'a self,
        tool: &'a RegisteredTool,
        request: &'a ToolPreparationRequest,
        _scope: &'a PreparationScope,
    ) -> RuntimeFuture<'a, ToolPreparationResponse> {
        match &tool.source {
            ToolSource::Inline => {
                let result = self
                    .policy_preparations
                    .get(&tool.definition.name)
                    .ok_or_else(|| RuntimeError::ToolPreparation {
                        tool_name: request.invocation.tool_name.clone(),
                        message: "inline tool policy preparation not registered".to_owned(),
                    })
                    .and_then(|prepare_policy| {
                        bcode_agent_profile::prepare_tool_policy(
                            request,
                            &tool.definition,
                            prepare_policy(request),
                        )
                        .map_err(|message| RuntimeError::ToolPreparation {
                            tool_name: request.invocation.tool_name.clone(),
                            message,
                        })
                    });
                Box::pin(async move { result })
            }
            ToolSource::Plugin { plugin_id } => {
                #[cfg(feature = "embedded-plugins")]
                {
                    Box::pin(prepare_plugin_tool(
                        self.plugins.as_ref(),
                        plugin_id,
                        request,
                        self.session_id,
                    ))
                }
                #[cfg(not(feature = "embedded-plugins"))]
                {
                    Box::pin(async move {
                        Err(RuntimeError::ToolPreparation {
                            tool_name: request.invocation.tool_name.clone(),
                            message: format!(
                                "plugin-backed preparation for plugin '{plugin_id}' requires embedded-plugins"
                            ),
                        })
                    })
                }
            }
            ToolSource::Client { provider_id, .. } => Box::pin(async move {
                Err(RuntimeError::ToolPreparation {
                    tool_name: request.invocation.tool_name.clone(),
                    message: format!(
                        "client tools of '{provider_id}' run only in daemon sessions; register an inline tool instead"
                    ),
                })
            }),
        }
    }

    fn invoke_tool<'a>(
        &'a self,
        tool: &'a RegisteredTool,
        invocation: &'a PreparedToolInvocation,
        scope: &'a InvocationScope,
    ) -> RuntimeFuture<'a, ToolInvocationResponse> {
        let descriptor = invocation.invocation.clone();
        Box::pin(async move {
            match &tool.source {
                ToolSource::Inline => {
                    let handler = self.handlers.get(&tool.definition.name).ok_or_else(|| {
                        RuntimeError::ToolExecution {
                            tool_name: tool.definition.name.clone(),
                            message: "inline tool handler not found".to_string(),
                        }
                    })?;
                    match handler(descriptor, scope.clone()).await {
                        Ok(response) => Ok(response),
                        Err(message) if self.failure_policy == ToolFailurePolicy::ReturnToModel => {
                            Ok(ToolInvocationResponse {
                                output: message,
                                is_error: true,
                                content: Vec::new(),
                                full_output: None,
                                result: None,
                            })
                        }
                        Err(message) => Err(RuntimeError::ToolExecution {
                            tool_name: tool.definition.name.clone(),
                            message,
                        }),
                    }
                }
                ToolSource::Plugin { plugin_id } => {
                    #[cfg(feature = "embedded-plugins")]
                    {
                        let preparation_descriptor = invocation.preparation.descriptor.clone();
                        let reads = self.read_policy.clone().map(|policy| {
                            let call = ToolCall {
                                id: descriptor.invocation_id.clone(),
                                name: descriptor.tool_name.clone(),
                                arguments: descriptor.arguments.clone(),
                            };
                            let request = RuntimePermissionRequest {
                                context: policy.context,
                                call,
                                tool: tool.clone(),
                                facts: invocation.preparation.authorization.clone(),
                            };
                            (policy.policy, request)
                        });
                        execute_plugin_tool(
                            self.plugins.as_ref(),
                            plugin_id,
                            &descriptor,
                            preparation_descriptor,
                            scope,
                            self.session_id,
                            reads,
                        )
                        .await
                    }
                    #[cfg(not(feature = "embedded-plugins"))]
                    {
                        Err(RuntimeError::ToolExecution {
                            tool_name: descriptor.tool_name.clone(),
                            message: format!(
                                "plugin-backed tool routing for plugin '{plugin_id}' requires embedded-plugins"
                            ),
                        })
                    }
                }
                ToolSource::Client { provider_id, .. } => Err(RuntimeError::ToolExecution {
                    tool_name: descriptor.tool_name.clone(),
                    message: format!(
                        "client tools of '{provider_id}' run only in daemon sessions; register an inline tool instead"
                    ),
                }),
            }
        })
    }
}

#[cfg(feature = "embedded-plugins")]
async fn prepare_plugin_tool(
    plugins: Option<&bcode_plugin::PluginRuntimeHost>,
    plugin_id: &str,
    request: &ToolPreparationRequest,
    session_id: SessionId,
) -> std::result::Result<ToolPreparationResponse, RuntimeError> {
    let plugins = plugins.ok_or_else(|| RuntimeError::ToolPreparation {
        tool_name: request.invocation.tool_name.clone(),
        message: "embedded plugin runtime is not configured".to_string(),
    })?;
    tokio::runtime::Handle::try_current().map_err(|_| RuntimeError::ToolPreparation {
        tool_name: request.invocation.tool_name.clone(),
        message: "embedded plugin preparation requires a native Tokio runtime; no compatible execution host is configured".to_owned(),
    })?;
    plugins
        .invoke_endpoint_scoped::<bcode_tool::contract::client::PrepareToolEndpoint>(
            plugin_id,
            &bcode_tool::contract::client::PrepareToolRequest {
                request: request.clone(),
            },
            bcode_plugin::PluginInvocationScope::session(session_id.to_string())
                .with_work_id(request.invocation.invocation_id.clone()),
        )
        .await
        .map_err(|error| RuntimeError::ToolPreparation {
            tool_name: request.invocation.tool_name.clone(),
            message: error.to_string(),
        })
}

#[cfg(feature = "embedded-plugins")]
async fn execute_plugin_tool(
    plugins: Option<&bcode_plugin::PluginRuntimeHost>,
    plugin_id: &str,
    descriptor: &ToolInvocationDescriptor,
    preparation_descriptor: serde_json::Value,
    scope: &InvocationScope,
    session_id: SessionId,
    reads: Option<JudgedCall>,
) -> std::result::Result<ToolInvocationResponse, RuntimeError> {
    let plugins = plugins.ok_or_else(|| RuntimeError::ToolExecution {
        tool_name: descriptor.tool_name.clone(),
        message: "embedded plugin runtime is not configured".to_string(),
    })?;
    let request = bcode_tool::ToolInvocationRequest {
        tool_call_id: descriptor.invocation_id.clone(),
        name: descriptor.tool_name.clone(),
        arguments: descriptor.arguments.clone(),
        preparation_descriptor,
    };
    let request = bcode_plugin::endpoint_service_request::<
        bcode_tool::contract::client::InvokeToolEndpoint,
    >(&bcode_tool::contract::client::InvokeToolRequest { request })
    .map_err(|error| RuntimeError::ToolExecution {
        tool_name: descriptor.tool_name.clone(),
        message: error.to_string(),
    })?;
    let plugin_scope = bcode_plugin::PluginInvocationScope::session(session_id.to_string())
        .with_turn_id(scope.turn().turn_id())
        .with_work_id(scope.invocation_id());
    let runtime = tokio::runtime::Handle::try_current().map_err(|_| RuntimeError::ToolExecution {
        tool_name: descriptor.tool_name.clone(),
        message: "embedded plugin bridge requires a native Tokio runtime; no compatible execution host is configured".to_owned(),
    })?;
    let bridge = scope_bridge(scope, runtime, reads);
    let mut invocation = plugins
        .invoke_service_with_events_and_bridge_scoped(
            plugin_id,
            request.interface_id,
            request.operation,
            request.payload,
            plugin_scope,
            Some(bridge),
        )
        .await
        .map_err(|error| RuntimeError::ToolExecution {
            tool_name: descriptor.tool_name.clone(),
            message: error.to_string(),
        })?;
    if !scope.register_cancellation(Arc::new(PluginInvocationCancellation(
        invocation.cancel.clone(),
    ))) {
        return Ok(invocation.settle_cancelled_tool().await);
    }
    let cancellation = scope.cancellation();
    loop {
        let event = tokio::select! {
            biased;
            () = cancellation.cancelled() => {
                return Ok(invocation.settle_cancelled_tool().await);
            }
            event = invocation.next_event() => event,
        };
        match event.map_err(|error| RuntimeError::ToolExecution {
            tool_name: descriptor.tool_name.clone(),
            message: error.to_string(),
        })? {
            bcode_plugin::StreamingServiceInvocationEvent::Event(payload) => {
                match bcode_tool::decode_tool_event(&payload) {
                    Ok(bcode_tool::TypedToolEvent::Lifecycle(event)) => {
                        let _ = scope.emit_lifecycle(event);
                    }
                    Ok(bcode_tool::TypedToolEvent::Presentation(update)) => {
                        let _ = scope.emit_presentation_update(update);
                    }
                    Ok(bcode_tool::TypedToolEvent::Contribution(event)) => {
                        let _ = scope.emit_contribution(event);
                    }
                    // Session-routed contribution envelopes have no headless consumer.
                    Ok(bcode_tool::TypedToolEvent::ContributionEnvelope(_)) | Err(_) => {}
                }
            }
            bcode_plugin::StreamingServiceInvocationEvent::Response(response) => {
                drop(invocation);
                let response = response.map_err(|error| RuntimeError::ToolExecution {
                    tool_name: descriptor.tool_name.clone(),
                    message: error.to_string(),
                })?;
                return bcode_plugin::decode_endpoint_service_response::<
                    bcode_tool::contract::client::InvokeToolEndpoint,
                >(&response)
                .map_err(|error| RuntimeError::ToolExecution {
                    tool_name: descriptor.tool_name.clone(),
                    message: error.to_string(),
                });
            }
        }
    }
}

#[cfg(feature = "embedded-plugins")]
#[derive(Debug)]
struct PluginInvocationCancellation(bcode_plugin::PluginInvocationCancelHandle);

#[cfg(feature = "embedded-plugins")]
impl bcode_agent_runtime::InvocationCancellation for PluginInvocationCancellation {
    fn request_cancel(&self) {
        self.0.cancel();
    }
}

/// A running call and the policy that judged it.
#[cfg(feature = "embedded-plugins")]
type JudgedCall = (Arc<dyn PermissionPolicy>, RuntimePermissionRequest);

/// Answer `request` when it asks which of the paths that the call found it may read, by the
/// policy that judged the call.
#[cfg(feature = "embedded-plugins")]
async fn admit_reads(
    (policy, call): &JudgedCall,
    request: &bcode_tool::ToolInvocationServiceRequest,
) -> Option<bcode_tool::ToolInvocationServiceResolution> {
    if request.invocation_id != call.call.id || request.route_id.is_some() {
        return None;
    }
    let paths = bcode_tool::read_admission_paths(request)?;
    let readable = policy.readable_paths(call, &paths).await.ok().flatten();
    Some(bcode_tool::read_admission_resolution(paths.len(), readable))
}

/// The nested services and the host services of one plugin invocation within `scope`.
#[cfg(feature = "embedded-plugins")]
fn scope_bridge(
    scope: &InvocationScope,
    runtime: tokio::runtime::Handle,
    reads: Option<JudgedCall>,
) -> bcode_plugin::PluginInvocationBridge {
    let host = plugin_invocation_host::ScopeHost::new(scope.clone(), runtime.clone());
    let scope = scope.clone();
    bcode_plugin::PluginInvocationBridge::new(move |request, _| {
        let ServiceBridgeRequest::InvokeService(request) = request;
        drive_plugin_bridge_callback(&runtime, async {
            if let Some(reads) = &reads
                && let Some(resolution) = admit_reads(reads, &request).await
            {
                return Ok(ServiceBridgeResponse::Service(resolution));
            }
            let resolution = scope.invoke_service(request).await;
            Ok(ServiceBridgeResponse::Service(resolution))
        })
    })
    .with_host(Arc::new(host))
}

// The bridge is synchronous, but its caller may be polling a native plugin
// future on a Tokio worker. Never nest Handle::block_on on that thread. Scope
// the worker so borrowed invocation authority cannot outlive the callback.
#[cfg(feature = "embedded-plugins")]
fn drive_plugin_bridge_callback(
    handle: &tokio::runtime::Handle,
    work: impl std::future::Future<Output = std::result::Result<ServiceBridgeResponse, String>> + Send,
) -> std::result::Result<ServiceBridgeResponse, String> {
    std::thread::scope(|scope| {
        let worker = std::thread::Builder::new()
            .name("bcode-plugin-bridge".to_owned())
            .spawn_scoped(scope, move || handle.block_on(work))
            .map_err(|_| "plugin bridge callback worker could not start".to_owned())?;
        worker.join().unwrap_or_else(|_| {
            Err("plugin bridge callback panicked; effects may be unresolved".to_owned())
        })
    })
}

#[cfg(all(test, feature = "embedded-plugins"))]
mod plugin_bridge_callback_tests {
    use super::*;

    #[tokio::test]
    async fn synchronous_bridge_can_drive_work_from_an_async_worker() {
        let caller = std::thread::current().id();
        let result = drive_plugin_bridge_callback(&tokio::runtime::Handle::current(), async move {
            assert_ne!(std::thread::current().id(), caller);
            tokio::task::yield_now().await;
            Err("bridge response".to_owned())
        });
        assert!(matches!(result, Err(message) if message == "bridge response"));
    }

    #[tokio::test]
    async fn bridge_panic_is_not_unwound_through_callback_authority() {
        let handle = tokio::runtime::Handle::current();
        let authority = std::sync::Mutex::new(());
        let result = {
            let _guard = authority.lock().unwrap();
            drive_plugin_bridge_callback(&handle, async {
                panic!("private callback panic detail");
            })
        };
        assert!(matches!(result, Err(message)
            if message == "plugin bridge callback panicked; effects may be unresolved"));
        // The invocation callback remains usable after a worker panic.
        let _guard = authority
            .lock()
            .expect("callback authority must not be poisoned");
        let result =
            drive_plugin_bridge_callback(&handle, async { Err("later callback".to_owned()) });
        assert!(matches!(result, Err(message) if message == "later callback"));
    }
}

#[cfg(all(feature = "embedded-plugins", feature = "config"))]
fn provider_auth_bridge_resolution(
    plugins: &bcode_plugin::PluginRuntimeHost,
    caller_plugin_id: &str,
    request: bcode_tool::ToolInvocationServiceRequest,
    inputs: Option<&(
        bcode_config::BcodeConfig,
        bcode_config::RuntimeAuthSubscriptions,
    )>,
    custody: Option<&dyn bcode_provider_auth::operations::AuthCredentialCustody>,
) -> bcode_tool::ToolInvocationServiceResolution {
    let acquired;
    let (config, runtime) = if let Some(inputs) = inputs {
        inputs
    } else {
        let Ok(config) = bcode_config::load_config() else {
            return bcode_tool::ToolInvocationServiceResolution::Failed {
                code: "auth_config_unavailable".to_owned(),
                message: "authentication configuration is unavailable".to_owned(),
            };
        };
        let Ok(subscriptions) = bcode_config::try_load_runtime_auth_subscriptions() else {
            return bcode_tool::ToolInvocationServiceResolution::Failed {
                code: "auth_state_unavailable".to_owned(),
                message: "authentication state is unavailable".to_owned(),
            };
        };
        acquired = (config, subscriptions);
        &acquired
    };
    bcode_provider_auth::operations::resolve_credential_update_service_request_with_custody(
        config,
        runtime,
        caller_plugin_id,
        |provider_id| {
            plugins.auth_provider(provider_id).map(|registered| {
                bcode_provider_auth::operations::RegisteredAuthProviderOwner {
                    plugin_id: &registered.plugin_id,
                    methods: &registered.contribution.methods,
                }
            })
        },
        request,
        custody,
    )
}

#[cfg(feature = "embedded-plugins")]
fn provider_invocation_bridge(
    plugins: bcode_plugin::PluginRuntimeHost,
    caller_plugin_id: String,
    invocation_id: String,
    #[cfg(feature = "config")] auth_inputs: Option<
        Arc<(
            bcode_config::BcodeConfig,
            bcode_config::RuntimeAuthSubscriptions,
        )>,
    >,
    #[cfg(feature = "config")] auth_store: Option<Arc<bcode_provider_auth::store::AuthStore>>,
    #[cfg(feature = "config")] custody: Option<
        Arc<dyn bcode_provider_auth::operations::AuthCredentialCustody>,
    >,
) -> bcode_plugin::PluginInvocationBridge {
    bcode_plugin::PluginInvocationBridge::new(
        move |ServiceBridgeRequest::InvokeService(request), _| {
            if request.invocation_id != invocation_id {
                return Ok(ServiceBridgeResponse::Service(
                    bcode_tool::ToolInvocationServiceResolution::Failed {
                        code: "invocation_id_mismatch".to_owned(),
                        message: "service request does not belong to the provider invocation"
                            .to_owned(),
                    },
                ));
            }
            #[cfg(feature = "config")]
            let current_inputs = if let Some(store) = &auth_store {
                match (store.snapshot(), auth_inputs.as_deref()) {
                    (Ok(snapshot), Some((config, _))) => {
                        Some((config.clone(), snapshot.subscriptions))
                    }
                    _ => {
                        return Ok(ServiceBridgeResponse::Service(
                            bcode_tool::ToolInvocationServiceResolution::Failed {
                                code: "auth_state_unavailable".to_owned(),
                                message: "authentication state is unavailable".to_owned(),
                            },
                        ));
                    }
                }
            } else {
                None
            };
            #[cfg(feature = "config")]
            let resolution = provider_auth_bridge_resolution(
                &plugins,
                &caller_plugin_id,
                request,
                current_inputs.as_ref().or(auth_inputs.as_deref()),
                custody.as_deref(),
            );
            #[cfg(not(feature = "config"))]
            let resolution = {
                let _ = (&plugins, &caller_plugin_id, request);
                bcode_tool::ToolInvocationServiceResolution::Unsupported
            };
            Ok(ServiceBridgeResponse::Service(resolution))
        },
    )
    .with_refresh_settlement()
}

/// Provider invoker backed by a loaded Bcode plugin runtime.
#[cfg(feature = "embedded-plugins")]
#[derive(Clone)]
pub struct PluginModelProviderInvoker {
    plugins: bcode_plugin::PluginRuntimeHost,
    #[cfg(feature = "config")]
    auth_inputs: Option<
        Arc<(
            bcode_config::BcodeConfig,
            bcode_config::RuntimeAuthSubscriptions,
        )>,
    >,
    #[cfg(feature = "config")]
    auth_store: Option<Arc<bcode_provider_auth::store::AuthStore>>,
    #[cfg(feature = "config")]
    custody: Option<Arc<dyn bcode_provider_auth::operations::AuthCredentialCustody>>,
    #[cfg(feature = "config")]
    request_custody: Option<Arc<dyn bcode_provider_auth::operations::AuthRequestCustody>>,
}

#[cfg(feature = "embedded-plugins")]
impl std::fmt::Debug for PluginModelProviderInvoker {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PluginModelProviderInvoker")
            .finish_non_exhaustive()
    }
}

#[cfg(feature = "embedded-plugins")]
impl PluginModelProviderInvoker {
    /// Create a provider invoker from a loaded plugin runtime host.
    #[must_use]
    pub const fn new(plugins: bcode_plugin::PluginRuntimeHost) -> Self {
        Self {
            plugins,
            #[cfg(feature = "config")]
            auth_inputs: None,
            #[cfg(feature = "config")]
            auth_store: None,
            #[cfg(feature = "config")]
            custody: None,
            #[cfg(feature = "config")]
            request_custody: None,
        }
    }

    /// Use caller-resolved configuration and subscriptions for provider credential updates.
    ///
    /// These snapshots replace ambient input discovery for this invoker's service bridge.
    /// Native credential storage and ownership checks still run in the provider-auth domain;
    /// this is not a simulated vault. Provider request credentials are configured separately.
    #[cfg(feature = "config")]
    #[must_use]
    pub fn auth_inputs(
        mut self,
        config: bcode_config::BcodeConfig,
        subscriptions: bcode_config::RuntimeAuthSubscriptions,
    ) -> Self {
        self.auth_store = None;
        self.auth_inputs = Some(Arc::new((config, subscriptions)));
        self
    }

    /// Retain trusted custody and materialize fresh credentials before every provider start.
    ///
    /// The service verifies destination/profile ownership. Failure prevents dispatch rather
    /// than falling back to request credentials. Selected custody replaces the auth environment;
    /// unrelated request settings remain unchanged. This does not configure credential writes.
    #[cfg(feature = "config")]
    #[must_use]
    pub fn request_custody(
        mut self,
        custody: Arc<dyn bcode_provider_auth::operations::AuthRequestCustody>,
    ) -> Self {
        self.request_custody = Some(custody);
        self
    }

    /// Bind one retained profile owner to both request reads and provider credential updates.
    ///
    /// This replaces both custody selections together so refresh writes and subsequent reads
    /// use the same owner. Configuration/subscriptions still require explicit `auth_inputs` or
    /// `auth_store` selection; authorization and profile validation remain provider-auth-owned.
    #[cfg(all(feature = "config", unix))]
    #[must_use]
    pub fn retained_custody(
        mut self,
        custody: Arc<bcode_provider_auth::operations::RetainedAuthRequestCustody>,
    ) -> Self {
        self.request_custody = Some(custody.clone());
        self.custody = Some(custody);
        self
    }

    /// Select trusted host custody for credential updates without changing authorization.
    ///
    /// The service must enforce profile confinement, atomic persistence, and device-seal policy.
    /// This does not select a credential materializer for model requests.
    #[cfg(feature = "config")]
    #[must_use]
    pub fn credential_custody(
        mut self,
        custody: Arc<dyn bcode_provider_auth::operations::AuthCredentialCustody>,
    ) -> Self {
        self.custody = Some(custody);
        self
    }

    /// Retain an owned subscription store for each credential-update bridge request.
    ///
    /// Native credential custody and canonical provider ownership validation remain active.
    /// This replaces snapshot inputs; unavailable store data fails closed without discovery.
    #[cfg(feature = "config")]
    #[must_use]
    pub fn auth_store(
        mut self,
        config: bcode_config::BcodeConfig,
        store: Arc<bcode_provider_auth::store::AuthStore>,
    ) -> Self {
        self.auth_inputs = Some(Arc::new((
            config,
            bcode_config::RuntimeAuthSubscriptions::default(),
        )));
        self.auth_store = Some(store);
        self
    }

    fn resolve_provider(
        &self,
        provider_plugin_id: Option<&str>,
    ) -> std::result::Result<String, RuntimeError> {
        provider_plugin_id.map_or_else(
            || {
                self.plugins
                    .registry()
                    .service_registry()
                    .unique_provider(bcode_model::contract::INTERFACE_ID_STR)
                    .map(str::to_string)
                    .map_err(|error| RuntimeError::ProviderInvocation(error.to_string()))
            },
            |provider_plugin_id| Ok(provider_plugin_id.to_string()),
        )
    }
}

#[cfg(all(test, feature = "embedded-plugins", feature = "config"))]
mod explicit_provider_auth_tests {
    use super::*;

    #[test]
    fn sdk_preserves_explicit_invoker_after_configuring_tool_runtime() {
        let plugins = bcode_plugin::PluginRuntimeHost::from(bcode_plugin::PluginHost::default());
        let provider = PluginModelProviderInvoker::new(plugins.clone()).auth_inputs(
            bcode_config::BcodeConfig::default(),
            bcode_config::RuntimeAuthSubscriptions::default(),
        );
        let inputs = provider.auth_inputs.clone().expect("explicit inputs");
        let sdk = Bcode::builder()
            .plugin_runtime(plugins.clone())
            .provider_invoker(provider.clone())
            .build();
        let builders = [
            sdk.agent(),
            sdk.agent_from_context(SessionId::new(), PathBuf::from("/fixture")),
        ];
        drop(sdk);
        for builder in builders {
            let inherited = builder.provider.expect("inherited provider");
            assert!(Arc::ptr_eq(
                inherited.auth_inputs.as_ref().expect("preserved inputs"),
                &inputs,
            ));
            drop(inherited);
        }
        let replaced = Bcode::builder()
            .provider_invoker(provider.clone())
            .plugin_runtime(plugins)
            .build();
        assert!(
            replaced
                .agent()
                .provider
                .expect("native provider")
                .auth_inputs
                .is_none()
        );
        drop(replaced);
        drop(provider);
    }

    #[test]
    fn sdk_retains_owned_auth_store_until_invoker_release() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("auth");
        let store = Arc::new(bcode_provider_auth::store::AuthStore::create(&path).unwrap());
        let weak = Arc::downgrade(&store);
        let plugins = bcode_plugin::PluginRuntimeHost::from(bcode_plugin::PluginHost::default());
        let provider = PluginModelProviderInvoker::new(plugins)
            .auth_store(bcode_config::BcodeConfig::default(), store);
        let sdk = Bcode::builder().provider_invoker(provider).build();
        let agent = sdk.agent();
        drop(sdk);
        assert!(weak.upgrade().is_some());
        assert!(bcode_provider_auth::store::AuthStore::open(&path).is_err());
        drop(agent);
        assert!(weak.upgrade().is_none());
        assert!(bcode_provider_auth::store::AuthStore::open(&path).is_ok());
    }

    #[test]
    fn explicit_inputs_use_shared_auth_validation_without_discovery() {
        let plugins = bcode_plugin::PluginRuntimeHost::from(bcode_plugin::PluginHost::default());
        let provider = PluginModelProviderInvoker::new(plugins).auth_inputs(
            bcode_config::BcodeConfig::default(),
            bcode_config::RuntimeAuthSubscriptions::default(),
        );
        let bridge = provider_invocation_bridge(
            provider.plugins.clone(),
            "unregistered".to_owned(),
            "turn".to_owned(),
            provider.auth_inputs.clone(),
            provider.auth_store.clone(),
            provider.custody.clone(),
        );
        let resolution = bridge
            .request(
                ServiceBridgeRequest::InvokeService(bcode_tool::ToolInvocationServiceRequest {
                    invocation_id: "turn".to_owned(),
                    request_id: "update".to_owned(),
                    route_id: None,
                    interface_id: bcode_provider_auth_models::host_contract::INTERFACE_ID_STR
                        .to_owned(),
                    operation: bcode_provider_auth_models::host_contract::OP_UPDATE_CREDENTIALS
                        .as_str()
                        .to_owned(),
                    payload: serde_json::Value::Null,
                }),
                bcode_plugin_sdk::ServiceCancellation::default(),
            )
            .expect("bridge request");
        drop(bridge);
        assert!(matches!(resolution,
            ServiceBridgeResponse::Service(bcode_tool::ToolInvocationServiceResolution::Failed { code, .. })
            if code == "invalid_request"
        ));
        assert!(!format!("{provider:?}").contains("auth_inputs"));
        drop(provider);
    }
}

/// How long a cancelled plugin provider turn may take to return its final response.
#[cfg(feature = "embedded-plugins")]
const PROVIDER_TURN_SETTLEMENT: std::time::Duration = std::time::Duration::from_secs(2);

#[cfg(feature = "embedded-plugins")]
fn plugin_run_turn_response(
    response: bcode_plugin::ServiceResponse,
) -> bcode_agent_runtime::Result<RunTurnResponse> {
    if let Some(error) = response.error {
        return Err(RuntimeError::ProviderInvocation(format!(
            "{}: {}",
            error.code, error.message
        )));
    }
    bcode_model::decode_run_turn_response(&response.payload)
        .map_err(RuntimeError::ProviderInvocation)
}

#[cfg(feature = "embedded-plugins")]
impl ModelProviderInvoker for PluginModelProviderInvoker {
    // The streaming invocation is the turn itself: it must live until the stream ends, which
    // `significant_drop_tightening` cannot see through the event loop.
    #[allow(clippy::significant_drop_tightening)]
    fn run_turn<'a>(
        &'a mut self,
        provider_plugin_id: Option<&'a str>,
        request: &'a ModelTurnRequest,
        events: ProviderTurnEventSink,
        cancellation: CancellationToken,
    ) -> RuntimeFuture<'a, RunTurnResponse> {
        Box::pin(async move {
            let provider_plugin_id = self.resolve_provider(provider_plugin_id)?;
            #[cfg(feature = "config")]
            let materialized_request = if let Some(custody) = &self.request_custody {
                let auth = custody
                    .materialize(&provider_plugin_id, &request.provider_context)
                    .map_err(|_| {
                        RuntimeError::ProviderInvocation(
                            "request credential custody unavailable".into(),
                        )
                    })?;
                let mut fresh = request.clone();
                fresh.provider_context.env = auth.env;
                fresh.provider_context.auth = Some(auth.auth);
                Some(fresh)
            } else {
                None
            };
            #[cfg(feature = "config")]
            let request = materialized_request.as_ref().unwrap_or(request);
            let payload =
                bcode_model::run_turn_payload(request).map_err(RuntimeError::ProviderInvocation)?;
            let bridge = provider_invocation_bridge(
                self.plugins.clone(),
                provider_plugin_id.clone(),
                request.turn_id.clone(),
                #[cfg(feature = "config")]
                self.auth_inputs.clone(),
                #[cfg(feature = "config")]
                self.auth_store.clone(),
                #[cfg(feature = "config")]
                self.custody.clone(),
            );
            // Dropping the invocation before its final response requests cancellation, so
            // abandoning this future cancels the plugin's turn as well. The invocation is the
            // turn's live stream and must outlive the loop below.
            let mut invocation = self
                .plugins
                .invoke_service_with_events_and_bridge_scoped(
                    &provider_plugin_id,
                    bcode_model::contract::INTERFACE_ID_STR,
                    bcode_model::contract::OP_RUN_TURN.as_str(),
                    payload,
                    bcode_plugin::PluginInvocationScope::Global,
                    Some(bridge),
                )
                .await
                .map_err(|error| RuntimeError::ProviderInvocation(error.to_string()))?;
            loop {
                let event = tokio::select! {
                    biased;
                    () = cancellation.cancelled() => {
                        return match invocation.cancel_and_settle(PROVIDER_TURN_SETTLEMENT).await {
                            bcode_plugin::PluginInvocationSettlement::Settled(response) => {
                                plugin_run_turn_response(response)
                            }
                            bcode_plugin::PluginInvocationSettlement::Unknown => {
                                Err(RuntimeError::ProviderExecutionUnverified(
                                    "provider turn did not settle after cancellation".into(),
                                ))
                            }
                        };
                    }
                    event = invocation.next_event() => event,
                };
                match event.map_err(|error| RuntimeError::ProviderInvocation(error.to_string()))? {
                    bcode_plugin::StreamingServiceInvocationEvent::Event(payload) => {
                        let event = bcode_model::decode_turn_event(&payload).map_err(|error| {
                            RuntimeError::ProviderInvocation(format!(
                                "invalid provider turn event: {error}"
                            ))
                        })?;
                        if !events.emit(event) {
                            // The runtime stopped consuming this turn; dropping the invocation
                            // cancels the plugin's work.
                            return Ok(RunTurnResponse::stopped(
                                bcode_model::StopReason::Cancelled,
                            ));
                        }
                    }
                    bcode_plugin::StreamingServiceInvocationEvent::Response(response) => {
                        let response = response
                            .map_err(|error| RuntimeError::ProviderInvocation(error.to_string()))?;
                        return plugin_run_turn_response(response);
                    }
                }
            }
        })
    }
}

/// Source that registered a provider in the SDK registry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ProviderRegistrationSource {
    /// Provider registration came from composed configuration.
    Configuration,
    /// Application code registered the provider explicitly.
    Explicit,
    /// Provider discovery registered the provider.
    Discovery,
}

/// Provider registry entry used by the SDK facade.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderRegistration {
    /// Provider plugin ID.
    pub provider_plugin_id: String,
    /// Provider registration provenance.
    pub source: ProviderRegistrationSource,
    /// Provider capability metadata, when discovered or supplied.
    pub capabilities: Option<ProviderCapabilities>,
    /// Provider model metadata, when discovered or supplied.
    pub models: Option<ModelList>,
}

/// Public provenance for one resolved provider/model choice.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ModelSelectionSource {
    /// Base configuration selected the value.
    Config,
    /// A named model profile selected the value.
    Profile {
        /// Selected profile name.
        name: String,
    },
    /// A model alias selected or rewrote the value.
    Alias {
        /// Alias that selected or rewrote the value.
        name: String,
    },
    /// Provider authentication configuration implied the provider.
    AuthConfig,
    /// An exact environment variable selected the value.
    Environment {
        /// Environment variable that selected the value.
        variable: String,
    },
    /// An SDK registry default explicitly selected the value.
    ExplicitRegistration,
    /// An agent/request builder overrode the inherited value.
    PerRequest,
}

/// Winning source for provider and model components of a selection.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelSelectionProvenance {
    /// Winning provider source, or `None` for an unqualified model.
    pub provider: Option<ModelSelectionSource>,
    /// Winning model source.
    pub model: Option<ModelSelectionSource>,
}

#[cfg(feature = "config")]
impl From<bcode_config::ModelSelectionSource> for ModelSelectionSource {
    fn from(source: bcode_config::ModelSelectionSource) -> Self {
        match source {
            bcode_config::ModelSelectionSource::Config => Self::Config,
            bcode_config::ModelSelectionSource::Profile { name } => Self::Profile { name },
            bcode_config::ModelSelectionSource::Alias { name } => Self::Alias { name },
            bcode_config::ModelSelectionSource::AuthConfig => Self::AuthConfig,
            bcode_config::ModelSelectionSource::Environment { variable } => {
                Self::Environment { variable }
            }
        }
    }
}

/// Final effective provider/model selection report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelSelectionReport {
    /// Final effective provider/model selector.
    pub selector: ModelSelector,
    /// Winning source of each selector component.
    pub provenance: ModelSelectionProvenance,
    /// How the selected provider entered the registry, when known.
    pub registration_source: Option<ProviderRegistrationSource>,
    /// Source of selected model metadata, when known.
    pub model_metadata_source: Option<ModelMetadataSource>,
    /// Selected model pricing metadata used for labeled SDK cost estimates, when known.
    pub model_pricing: Option<ModelPricingInfo>,
}

/// Explicit SDK provider registry/default facade.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProviderRegistry {
    providers: BTreeMap<String, ProviderRegistration>,
    default_model: Option<ModelSelector>,
    default_provenance: Option<ModelSelectionProvenance>,
}

impl ProviderRegistry {
    /// Create an empty provider registry.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Build provider defaults from an already loaded Bcode configuration.
    ///
    /// Process environment provider/model overrides are applied using the same resolution rules as
    /// the Bcode application.
    #[cfg(feature = "config")]
    #[must_use]
    pub fn from_config(config: &bcode_config::BcodeConfig) -> Self {
        Self::from_config_environment(config, &bcode_config::ProcessConfigEnvironment)
    }

    /// Build provider defaults from a Bcode configuration and explicit environment.
    ///
    /// This deterministic variant is useful for applications that snapshot their environment and
    /// for tests that must not mutate process-global environment variables.
    #[cfg(feature = "config")]
    #[must_use]
    pub fn from_config_environment(
        config: &bcode_config::BcodeConfig,
        environment: &impl bcode_config::ConfigEnvironment,
    ) -> Self {
        let selection = config.resolved_model_selection_with_environment(environment);
        Self::from_resolved_model_selection(&selection)
    }

    /// Load Bcode configuration from its normal layered paths and build provider defaults.
    ///
    /// # Errors
    ///
    /// Returns an error if an existing config layer cannot be read, parsed, or composed.
    #[cfg(feature = "config")]
    pub fn load() -> Result<Self> {
        Ok(Self::from_config(&bcode_config::load_config()?))
    }

    #[cfg(feature = "config")]
    fn from_resolved_model_selection(selection: &bcode_config::ResolvedModelSelection) -> Self {
        let mut registry = Self::new();
        if let Some(provider_plugin_id) = selection.provider_plugin_id.as_deref() {
            registry = registry.provider(provider_plugin_id);
            if let Some(registration) = registry.providers.get_mut(provider_plugin_id) {
                registration.source = ProviderRegistrationSource::Configuration;
            }
        }
        if let Some(model_id) = selection.model_id.as_deref() {
            registry.default_model = Some(selection.provider_plugin_id.as_deref().map_or_else(
                || ModelSelector::new(model_id),
                |provider_plugin_id| ModelSelector::with_provider(provider_plugin_id, model_id),
            ));
            registry.default_provenance = Some(ModelSelectionProvenance {
                provider: selection.provider_source.clone().map(Into::into),
                model: selection.model_source.clone().map(Into::into),
            });
        }
        registry
    }

    /// Negotiate one granular feature for a selected provider/model.
    #[must_use]
    pub fn feature_support(
        &self,
        selector: &ModelSelector,
        feature: RequestedModelFeature,
    ) -> NegotiatedFeatureSupport {
        let Some(provider_id) = selector.provider_plugin_id.as_deref() else {
            return NegotiatedFeatureSupport::Unknown {
                scope: CapabilityScope::Provider,
            };
        };
        let Some(registration) = self.providers.get(provider_id) else {
            return NegotiatedFeatureSupport::Unknown {
                scope: CapabilityScope::Provider,
            };
        };
        let Some(provider) = registration.capabilities.as_ref() else {
            return NegotiatedFeatureSupport::Unknown {
                scope: CapabilityScope::Provider,
            };
        };
        let Some(model) = registration.models.as_ref().and_then(|models| {
            models
                .models
                .iter()
                .find(|model| model.model_id == selector.model_id)
        }) else {
            return NegotiatedFeatureSupport::Unknown {
                scope: CapabilityScope::Model,
            };
        };
        provider
            .feature_support
            .negotiate(&model.feature_support, feature)
    }

    /// Return the execution shape required for structured output by the selected provider/model.
    #[must_use]
    pub fn structured_output_execution(
        &self,
        selector: &ModelSelector,
        strict: bool,
    ) -> bcode_model::CapabilityExecution {
        let mode = if strict {
            StructuredOutputMode::StrictJsonSchema
        } else {
            StructuredOutputMode::JsonSchema
        };
        match self.feature_support(selector, RequestedModelFeature::StructuredOutput(mode)) {
            NegotiatedFeatureSupport::Guaranteed { execution, .. } => execution,
            NegotiatedFeatureSupport::Unsupported { .. }
            | NegotiatedFeatureSupport::Unknown { .. } => bcode_model::CapabilityExecution::Direct,
        }
    }

    /// Return selected provider/model capability support for parallel tool calls.
    #[must_use]
    pub fn parallel_tool_capabilities(
        &self,
        selector: &ModelSelector,
    ) -> bcode_model::ParallelToolCallCapabilities {
        let feature = RequestedModelFeature::ToolChoice(ToolChoiceMode::Parallel);
        let support = self.feature_support(selector, feature);
        let supported = match support {
            NegotiatedFeatureSupport::Guaranteed { .. } => Some(true),
            NegotiatedFeatureSupport::Unsupported { .. } => Some(false),
            NegotiatedFeatureSupport::Unknown { .. } => None,
        };
        bcode_model::ParallelToolCallCapabilities {
            provider: supported,
            model: supported,
            runtime: true,
        }
    }

    /// Register a provider by plugin ID.
    #[must_use]
    pub fn provider(mut self, provider_plugin_id: impl Into<String>) -> Self {
        let provider_plugin_id = provider_plugin_id.into();
        self.providers
            .entry(provider_plugin_id.clone())
            .or_insert_with(|| ProviderRegistration {
                provider_plugin_id,
                source: ProviderRegistrationSource::Explicit,
                capabilities: None,
                models: None,
            });
        self
    }

    /// Mark one provider registration as discovered rather than explicitly supplied.
    #[must_use]
    pub fn discovered_provider(mut self, provider_plugin_id: impl Into<String>) -> Self {
        let provider_plugin_id = provider_plugin_id.into();
        self.providers
            .entry(provider_plugin_id.clone())
            .and_modify(|registration| registration.source = ProviderRegistrationSource::Discovery)
            .or_insert_with(|| ProviderRegistration {
                provider_plugin_id,
                source: ProviderRegistrationSource::Discovery,
                capabilities: None,
                models: None,
            });
        self
    }

    /// Discover and register one embedded provider's capabilities and model metadata.
    ///
    /// # Errors
    ///
    /// Returns an error when either typed provider operation cannot be invoked or decoded.
    #[cfg(feature = "embedded-plugins")]
    pub async fn discover_provider(
        mut self,
        plugins: &bcode_plugin::PluginRuntimeHost,
        provider_plugin_id: impl Into<String>,
        provider_context: ProviderRequestContext,
        selected_model_id: Option<String>,
    ) -> Result<Self> {
        let provider_plugin_id = provider_plugin_id.into();
        let capabilities = plugins
            .invoke_endpoint_scoped::<bcode_model::contract::client::CapabilitiesEndpoint>(
                &provider_plugin_id,
                &bcode_model::contract::client::CapabilitiesRequest {
                    request: ProviderCapabilitiesRequest {
                        provider_context: provider_context.clone(),
                        selected_model_id: selected_model_id.clone(),
                    },
                },
                bcode_plugin::PluginInvocationScope::Global,
            )
            .await
            .map_err(|error| BcodeError::ProviderConfiguration(error.to_string()))?;
        let models = plugins
            .invoke_endpoint_scoped::<bcode_model::contract::client::ModelsEndpoint>(
                &provider_plugin_id,
                &bcode_model::contract::client::ModelsRequest {
                    request: bcode_model::ModelListRequest {
                        provider_context,
                        selected_model_id: selected_model_id.clone(),
                    },
                },
                bcode_plugin::PluginInvocationScope::Global,
            )
            .await
            .map_err(|error| BcodeError::ProviderConfiguration(error.to_string()))?;
        let models = bcode_model_catalog::ModelCatalogResolver::embedded()
            .resolve_selection(
                models,
                selected_model_id.as_deref(),
                selected_model_id.as_deref(),
            )
            .await;
        self = self
            .discovered_provider(&provider_plugin_id)
            .provider_capabilities(capabilities)
            .provider_models(&provider_plugin_id, models);
        if let Some(registration) = self.providers.get_mut(&provider_plugin_id) {
            registration.source = ProviderRegistrationSource::Discovery;
        }
        Ok(self)
    }

    /// Register provider capabilities under the plugin ID in their `provider_id`.
    #[must_use]
    pub fn provider_capabilities(mut self, capabilities: ProviderCapabilities) -> Self {
        let provider_plugin_id = capabilities.provider_id.clone();
        let entry = self
            .providers
            .entry(provider_plugin_id.clone())
            .or_insert_with(|| ProviderRegistration {
                provider_plugin_id,
                source: ProviderRegistrationSource::Explicit,
                capabilities: None,
                models: None,
            });
        entry.capabilities = Some(capabilities);
        self
    }

    /// Register provider model metadata.
    #[must_use]
    pub fn provider_models(
        mut self,
        provider_plugin_id: impl Into<String>,
        models: ModelList,
    ) -> Self {
        let provider_plugin_id = provider_plugin_id.into();
        let entry = self
            .providers
            .entry(provider_plugin_id.clone())
            .or_insert_with(|| ProviderRegistration {
                provider_plugin_id,
                source: ProviderRegistrationSource::Explicit,
                capabilities: None,
                models: None,
            });
        entry.models = Some(models);
        self
    }

    /// Configure the default provider/model selector used by agents built from [`Bcode`].
    #[must_use]
    pub fn default_model(mut self, model: impl Into<ModelSelector>) -> Self {
        let model = model.into();
        let has_provider = model.provider_plugin_id.is_some();
        self.default_model = Some(model);
        self.default_provenance = Some(ModelSelectionProvenance {
            provider: has_provider.then_some(ModelSelectionSource::ExplicitRegistration),
            model: Some(ModelSelectionSource::ExplicitRegistration),
        });
        self
    }

    /// Return the default model selector.
    #[must_use]
    pub const fn default_model_selector(&self) -> Option<&ModelSelector> {
        self.default_model.as_ref()
    }

    /// Return the winning sources for the default provider/model selection.
    #[must_use]
    pub const fn default_selection_provenance(&self) -> Option<&ModelSelectionProvenance> {
        self.default_provenance.as_ref()
    }

    /// Report the effective default provider/model and all available provenance.
    #[must_use]
    pub fn default_selection_report(&self) -> Option<ModelSelectionReport> {
        let selector = self.default_model.clone()?;
        Some(self.selection_report(
            selector,
            self.default_provenance.clone().unwrap_or_default(),
        ))
    }

    /// Report an effective per-request selector and provenance.
    #[must_use]
    pub fn selection_report(
        &self,
        selector: ModelSelector,
        provenance: ModelSelectionProvenance,
    ) -> ModelSelectionReport {
        let registration = selector
            .provider_plugin_id
            .as_deref()
            .and_then(|provider_id| self.providers.get(provider_id));
        let model_metadata_source = registration
            .and_then(|registration| registration.models.as_ref())
            .and_then(|models| {
                models
                    .models
                    .iter()
                    .find(|model| model.model_id == selector.model_id)
            })
            .and_then(|model| model.metadata_source);
        let model_pricing = registration
            .and_then(|registration| registration.models.as_ref())
            .and_then(|models| {
                models
                    .models
                    .iter()
                    .find(|model| model.model_id == selector.model_id)
            })
            .and_then(|model| model.pricing.clone());
        ModelSelectionReport {
            selector,
            provenance,
            registration_source: registration.map(|registration| registration.source),
            model_metadata_source,
            model_pricing,
        }
    }

    /// Return a registered provider by plugin ID.
    #[must_use]
    pub fn provider_registration(&self, provider_plugin_id: &str) -> Option<&ProviderRegistration> {
        self.providers.get(provider_plugin_id)
    }

    /// Return registered provider IDs.
    pub fn provider_ids(&self) -> impl Iterator<Item = &str> {
        self.providers.keys().map(String::as_str)
    }

    /// Return all registered providers.
    pub fn providers(&self) -> impl Iterator<Item = &ProviderRegistration> {
        self.providers.values()
    }
}

/// Bcode SDK runtime mode.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum BcodeMode {
    /// Run directly in-process without daemon IPC.
    #[default]
    Embedded,
    /// Give the handle a daemon client (with the `daemon-client` feature) for daemon operations.
    /// Agents built from the handle still run in-process.
    Daemon,
}

/// Plugin-owned tool discovered from a manifest-declared tool service.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredPluginTool {
    /// Plugin that owns and executes the tool.
    pub plugin_id: String,
    /// Complete plugin-provided tool definition.
    pub definition: ToolDefinition,
}

/// Non-secret authentication method advertised by an enabled provider plugin.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderSetupAuthMethod {
    /// Provider-local authentication method ID.
    pub method_id: String,
    /// Human-readable method name supplied by the provider plugin.
    pub display_name: String,
}

/// Non-secret authentication status for one configured model candidate.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderSetupAuthReport {
    /// Plugin-owned authentication provider ID, when one can be selected safely.
    pub provider_id: Option<String>,
    /// Human-readable provider name supplied by the provider plugin.
    pub display_name: Option<String>,
    /// Plugin that owns the authentication provider.
    pub owner_plugin_id: Option<String>,
    /// Resolved profile name, when configured declaratively or at runtime.
    pub profile: Option<String>,
    /// Whether non-secret configuration indicates usable authentication.
    pub ready: bool,
    /// Authentication methods advertised by the enabled provider plugin.
    pub methods: Vec<ProviderSetupAuthMethod>,
}

/// One effective or named model candidate from Bcode configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderSetupCandidateReport {
    /// Named model profile behind the candidate; `None` when the effective default selection
    /// uses no profile.
    pub model_profile: Option<String>,
    /// Selected model provider plugin ID.
    pub provider_plugin_id: String,
    /// Selected provider-native model ID.
    pub model_id: String,
    /// Authentication readiness and provider-owned setup metadata.
    pub auth: ProviderSetupAuthReport,
}

/// Safe read-only provider setup report for embedding applications.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderSetupReport {
    /// Effective default followed by configured named model profiles. Profiles without a model
    /// ID, or repeating a listed provider/model pair, are omitted.
    pub candidates: Vec<ProviderSetupCandidateReport>,
}

#[cfg(all(feature = "config", feature = "embedded-plugins"))]
struct ProviderSetupCandidateInput<'a> {
    model_profile: Option<String>,
    provider_plugin_id: String,
    model_id: String,
    explicit_auth_profile: Option<&'a str>,
    auth_pool: Option<&'a str>,
}

#[derive(Clone)]
struct SdkProviderFactory(Arc<dyn Fn() -> Box<dyn ModelProviderInvoker> + Send + Sync>);

impl std::fmt::Debug for SdkProviderFactory {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("SdkProviderFactory")
    }
}

/// Top-level SDK handle.
#[derive(Debug, Clone)]
pub struct Bcode {
    provider_factory: Option<SdkProviderFactory>,
    tool_artifact_root: Option<PathBuf>,
    mode: BcodeMode,
    runtime: AgentRuntime,
    provider_registry: ProviderRegistry,
    provider_context: ProviderRequestContext,
    #[cfg(feature = "daemon-client")]
    daemon_client: Option<BcodeClient>,
    #[cfg(feature = "embedded-plugins")]
    provider: Option<PluginModelProviderInvoker>,
    #[cfg(feature = "embedded-plugins")]
    plugins: Option<bcode_plugin::PluginRuntimeHost>,
}

impl Bcode {
    /// Start building a Bcode SDK handle.
    #[must_use]
    pub fn builder() -> BcodeBuilder {
        BcodeBuilder::default()
    }

    /// Build an SDK handle using provider/model defaults from Bcode's layered configuration.
    ///
    /// Enable the `config` feature to use this constructor. This configures selection defaults;
    /// embedded provider execution still requires `embedded-plugins` and a plugin runtime.
    ///
    /// # Errors
    ///
    /// Returns an error if an existing config layer cannot be read, parsed, or composed, or if
    /// required runtime authentication metadata is invalid.
    #[cfg(feature = "config")]
    pub fn configured() -> Result<Self> {
        Ok(Self::builder().load_provider_defaults()?.build())
    }

    /// Build an embedded SDK with central selection and authentication resolution.
    /// This does not contact a provider; callers may explicitly discover capabilities afterward.
    ///
    /// # Errors
    /// Returns a secret-safe configuration error for an invalid selection, a missing model or
    /// provider, or unavailable authentication, and a plugin error when plugin discovery or
    /// loading fails.
    #[cfg(all(feature = "config", feature = "embedded-plugins"))]
    pub async fn configured_embedded_with_options(
        options: &ConfiguredModelOptions,
        static_plugins: &[bcode_plugin::StaticBundledPlugin],
    ) -> Result<Self> {
        let load_options = options.clone();
        let config = tokio::task::spawn_blocking(move || load_options.load())
            .await
            .map_err(|_| {
                BcodeError::ProviderConfiguration("model configuration loading interrupted".into())
            })??;
        let defaults = bcode_plugin::static_bundled_default_plugin_ids(static_plugins)?;
        let selection = bcode_config::plugin_selection_with_default_plugin_ids(&config, &defaults);
        let plugins =
            load_configured_plugins(&config, &selection, static_plugins, &options.plugin_config)?;
        let resolved = options.selection(&config);
        if resolved.model_id.is_none() || resolved.provider_plugin_id.is_none() {
            return Err(BcodeError::ProviderConfiguration(
                "no model selected; choose a configured profile or model and provider".into(),
            ));
        }
        let mut auth = bcode_provider_auth::try_resolve_provider_request_context(
            bcode_provider_auth::ProviderRequestContextResolution {
                config: &config,
                selection: resolved.clone(),
            },
        )
        .map_err(|_| {
            BcodeError::ProviderConfiguration(
                "selected authentication unavailable; check Bcode auth configuration".into(),
            )
        })?;
        if options.settings.contains_key("openai.base_url") {
            let safe = |auth: &bcode_model::ProviderAuthContext| {
                auth.scheme.as_deref() == Some("api_key")
                    && auth
                        .credentials
                        .get("api_key")
                        .is_some_and(|key| !key.value.trim().is_empty())
                    && auth.credentials.keys().all(|key| key == "api_key")
            };
            if auth.auth.as_ref().is_none_or(|selected| !safe(selected))
                || auth
                    .auth_candidates
                    .iter()
                    .any(|candidate| !safe(&candidate.auth))
            {
                return Err(BcodeError::ProviderConfiguration("custom endpoint authentication must contain only the explicitly selected API key; OAuth/subscription credentials cannot be redirected".into()));
            }
        }
        auth.settings.extend(options.settings.clone());
        let mut builder = Self::builder().plugin_runtime(plugins);
        builder.provider_registry = ProviderRegistry::from_resolved_model_selection(&resolved);
        Ok(builder.provider_context(auth).build())
    }

    /// Build an embedded SDK handle from layered configuration and caller-provided static plugins.
    ///
    /// This is the application-facing setup path for an in-process Bcode runtime. It applies
    /// Bcode's configured plugin selection, provider/model defaults, and provider authentication
    /// context without requiring callers to assemble those lower-level pieces themselves.
    ///
    /// # Errors
    ///
    /// Returns an error if configuration, static plugin discovery, or plugin loading fails.
    #[cfg(all(feature = "config", feature = "embedded-plugins"))]
    pub fn configured_embedded_with_static_bundled(
        static_plugins: &[bcode_plugin::StaticBundledPlugin],
    ) -> Result<Self> {
        let config = bcode_config::load_config()?;
        let default_plugin_ids = bcode_plugin::static_bundled_default_plugin_ids(static_plugins)?;
        let plugin_selection =
            bcode_config::plugin_selection_with_default_plugin_ids(&config, &default_plugin_ids);
        let plugins =
            load_configured_plugins(&config, &plugin_selection, static_plugins, &BTreeMap::new())?;
        Ok(Self::builder()
            .plugin_runtime(plugins)
            .provider_defaults_from_config(&config)
            .build())
    }

    /// Configure embedded execution from one explicit file and request-only selection overrides.
    /// No process environment or global configuration overrides are mutated.
    ///
    /// # Errors
    /// Returns an error for invalid configuration, missing selection, plugin loading or discovery.
    #[cfg(all(feature = "config", feature = "embedded-plugins"))]
    pub async fn configured_embedded_from_file(
        path: PathBuf,
        profile: Option<&str>,
        context: Option<&str>,
        model: Option<&str>,
        provider: Option<&str>,
        static_plugins: &[bcode_plugin::StaticBundledPlugin],
    ) -> Result<Self> {
        use std::fmt::Write as _;
        let quote = |value: &str| {
            serde_json::to_string(value)
                .map_err(|_| BcodeError::ProviderConfiguration("invalid selection".into()))
        };
        let mut overlay = String::new();
        if let Some(context) = context {
            writeln!(overlay, "active_context = {}", quote(context)?).map_err(|_| {
                BcodeError::ProviderConfiguration("invalid selection overlay".into())
            })?;
        }
        if profile.is_some() || model.is_some() || provider.is_some() {
            overlay.push_str("[model]\n");
            if let Some(profile) = profile {
                writeln!(overlay, "profile = {}", quote(profile)?).map_err(|_| {
                    BcodeError::ProviderConfiguration("invalid selection overlay".into())
                })?;
            }
            if let Some(model) = model {
                writeln!(overlay, "model_id = {}", quote(model)?).map_err(|_| {
                    BcodeError::ProviderConfiguration("invalid selection overlay".into())
                })?;
            }
            if let Some(provider) = provider {
                writeln!(overlay, "provider_plugin_id = {}", quote(provider)?).map_err(|_| {
                    BcodeError::ProviderConfiguration("invalid selection overlay".into())
                })?;
            }
        }
        let overrides = bcode_config::ConfigLoadOverrides {
            exclusive_config_path: Some(path),
            cli_config_toml: Some(overlay),
            ..Default::default()
        };
        let config =
            bcode_config::load_config_from_paths_with_overrides(&[], &overrides).map_err(|_| {
                BcodeError::ProviderConfiguration("invalid explicit model configuration".into())
            })?;
        let defaults = bcode_plugin::static_bundled_default_plugin_ids(static_plugins)?;
        let selection = bcode_config::plugin_selection_with_default_plugin_ids(&config, &defaults);
        let plugins =
            load_configured_plugins(&config, &selection, static_plugins, &BTreeMap::new())?;
        let environment =
            bcode_config::ConfigEnvironmentSnapshot::new(BTreeMap::new(), PathBuf::from("."));
        let resolved = config.resolved_model_selection_with_environment(&environment);
        if model.is_some_and(|requested| resolved.model_id.as_deref() != Some(requested))
            || provider
                .is_some_and(|requested| resolved.provider_plugin_id.as_deref() != Some(requested))
        {
            return Err(BcodeError::ProviderConfiguration(
                "explicit model/provider conflicts with the centrally resolved profile".into(),
            ));
        }
        let auth = bcode_provider_auth::try_resolve_provider_request_context(
            bcode_provider_auth::ProviderRequestContextResolution {
                config: &config,
                selection: resolved.clone(),
            },
        )?;
        let mut builder = Self::builder().plugin_runtime(plugins);
        builder.provider_registry = ProviderRegistry::from_resolved_model_selection(&resolved);
        builder.provider_context = auth;
        let sdk = builder.build();
        let selector = sdk
            .default_model_selector()
            .cloned()
            .ok_or_else(|| BcodeError::ProviderConfiguration("no configured model".into()))?;
        let owner = selector
            .provider_plugin_id()
            .ok_or_else(|| BcodeError::ProviderConfiguration("no configured provider".into()))?
            .to_owned();
        let auth = sdk.provider_context().clone();
        sdk.discover_provider(owner, auth, Some(selector.model_id().to_owned()))
            .await
    }

    /// Build an embedded SDK handle from layered configuration and caller-provided static plugins,
    /// then discover the configured provider's granular capabilities and selected-model metadata.
    ///
    /// This is the application-facing setup path for embedded callers that need capability-
    /// negotiated model operations such as structured output.
    ///
    /// # Errors
    ///
    /// Returns an error if configuration, plugin loading, provider discovery, or model discovery
    /// fails.
    #[cfg(all(feature = "config", feature = "embedded-plugins"))]
    pub async fn configured_embedded_discovered_with_static_bundled(
        static_plugins: &[bcode_plugin::StaticBundledPlugin],
    ) -> Result<Self> {
        let bcode = Self::configured_embedded_with_static_bundled(static_plugins)?;
        let selector = bcode
            .default_model_selector()
            .cloned()
            .ok_or_else(|| BcodeError::ProviderConfiguration("no configured model".to_owned()))?;
        let provider_plugin_id = selector.provider_plugin_id().ok_or_else(|| {
            BcodeError::ProviderConfiguration(
                "configured model does not select a provider plugin".to_owned(),
            )
        })?;
        let provider_context = bcode.provider_context().clone();
        bcode
            .discover_provider(
                provider_plugin_id.to_owned(),
                provider_context,
                Some(selector.model_id().to_owned()),
            )
            .await
    }

    /// Discover one embedded provider into this SDK's registry.
    ///
    /// # Errors
    ///
    /// Returns an error when no embedded runtime is configured or typed discovery fails.
    #[cfg(feature = "embedded-plugins")]
    pub async fn discover_provider(
        mut self,
        provider_plugin_id: impl Into<String>,
        provider_context: ProviderRequestContext,
        selected_model_id: Option<String>,
    ) -> Result<Self> {
        let plugins = self
            .plugins
            .as_ref()
            .ok_or(BcodeError::MissingPluginRuntime)?;
        self.provider_registry = self
            .provider_registry
            .discover_provider(
                plugins,
                provider_plugin_id,
                provider_context,
                selected_model_id,
            )
            .await?;
        Ok(self)
    }

    /// Start building an agent attached to this SDK handle.
    ///
    /// Agents of one handle share its runtime, which runs one generation at a time: starting
    /// another cancels the one in progress. Give agents that run concurrently a new
    /// [`AgentRuntime`] each with [`AgentBuilder::runtime`].
    #[must_use]
    pub fn agent(&self) -> AgentBuilder {
        self.configure_agent(AgentBuilder::default())
    }

    /// Start building an agent with explicit session identity and working directory.
    ///
    /// Inherits the same runtime, provider registry, and plugin configuration as [`Self::agent`],
    /// without generating a session ID or reading the process working directory. Supply an
    /// absolute directory to avoid later relative-path resolution against the process directory.
    /// These explicit inputs alone do not make execution deterministic.
    #[must_use]
    pub fn agent_from_context(&self, session_id: SessionId, cwd: PathBuf) -> AgentBuilder {
        self.configure_agent(AgentBuilder::from_context(session_id, cwd))
    }

    fn configure_agent(&self, mut builder: AgentBuilder) -> AgentBuilder {
        if let Some(factory) = &self.provider_factory {
            builder.provider_factory = Some(Arc::clone(&factory.0));
        }
        let builder = if let Some(root) = &self.tool_artifact_root {
            builder.tool_artifact_root(root)
        } else {
            builder
        };
        let builder = builder
            .runtime(self.runtime.clone())
            .provider_context(self.provider_context.clone());
        #[cfg(feature = "embedded-plugins")]
        let builder = if let Some(plugins) = self.plugins.clone() {
            builder.plugin_runtime(plugins)
        } else {
            builder
        };
        #[cfg(feature = "embedded-plugins")]
        let builder = if let Some(provider) = self.provider.clone() {
            builder.provider_invoker(provider)
        } else {
            builder
        };
        if let Some(report) = self.provider_registry.default_selection_report() {
            let selector = report.selector.clone();
            let structured_output_support = self.provider_registry.feature_support(
                &selector,
                RequestedModelFeature::StructuredOutput(StructuredOutputMode::StrictJsonSchema),
            );
            let structured_output_execution = match &structured_output_support {
                NegotiatedFeatureSupport::Guaranteed { execution, .. } => *execution,
                NegotiatedFeatureSupport::Unsupported { .. }
                | NegotiatedFeatureSupport::Unknown { .. } => {
                    bcode_model::CapabilityExecution::Direct
                }
            };
            builder
                .selection_report(report)
                .structured_output_support(structured_output_support)
                .structured_output_execution(structured_output_execution)
                .parallel_tool_capabilities(
                    self.provider_registry.parallel_tool_capabilities(&selector),
                )
        } else {
            builder
        }
    }

    /// Return the configured provider registry.
    #[must_use]
    pub const fn provider_registry(&self) -> &ProviderRegistry {
        &self.provider_registry
    }

    /// Return the default model selector from the configured provider registry.
    #[must_use]
    pub const fn default_model_selector(&self) -> Option<&ModelSelector> {
        self.provider_registry.default_model_selector()
    }

    /// Return provenance for the configured default model selection.
    #[must_use]
    pub const fn default_selection_provenance(&self) -> Option<&ModelSelectionProvenance> {
        self.provider_registry.default_selection_provenance()
    }

    /// Return the provider request context inherited by agents built from this handle.
    #[must_use]
    pub const fn provider_context(&self) -> &ProviderRequestContext {
        &self.provider_context
    }

    /// Build a safe provider/model/auth setup report for embedding applications.
    ///
    /// The report includes no credential values, vault paths, or provider environment values.
    ///
    /// # Errors
    ///
    /// Returns an error if layered Bcode configuration cannot be loaded.
    #[cfg(all(feature = "config", feature = "embedded-plugins"))]
    pub fn provider_setup_report(&self) -> Result<ProviderSetupReport> {
        let config = bcode_config::load_config()?;
        let runtime_auth = bcode_config::load_runtime_auth_subscriptions();
        Ok(self.provider_setup_report_from_config(&config, &runtime_auth))
    }

    /// Build a safe setup report from explicit configuration and runtime auth state.
    ///
    /// The effective default selection still applies process environment overrides.
    #[cfg(all(feature = "config", feature = "embedded-plugins"))]
    #[must_use]
    pub fn provider_setup_report_from_config(
        &self,
        config: &bcode_config::BcodeConfig,
        runtime_auth: &bcode_config::RuntimeAuthSubscriptions,
    ) -> ProviderSetupReport {
        let mut candidates = Vec::new();
        let selection = config.resolved_model_selection();
        if let (Some(provider_plugin_id), Some(model_id)) =
            (selection.provider_plugin_id, selection.model_id)
        {
            candidates.push(self.provider_setup_candidate(
                config,
                runtime_auth,
                ProviderSetupCandidateInput {
                    model_profile: selection.model_profile,
                    provider_plugin_id,
                    model_id,
                    explicit_auth_profile: selection.auth_profile.as_deref(),
                    auth_pool: selection.auth_pool.as_deref(),
                },
            ));
        }
        for (name, profile) in &config.model.profiles {
            let Some(model_id) = profile.model_id.clone() else {
                continue;
            };
            if candidates.iter().any(|candidate| {
                candidate.provider_plugin_id == profile.provider_plugin_id
                    && candidate.model_id == model_id
            }) {
                continue;
            }
            candidates.push(self.provider_setup_candidate(
                config,
                runtime_auth,
                ProviderSetupCandidateInput {
                    model_profile: Some(name.clone()),
                    provider_plugin_id: profile.provider_plugin_id.clone(),
                    model_id,
                    explicit_auth_profile: profile.auth_profile.as_deref(),
                    auth_pool: profile.auth_pool.as_deref(),
                },
            ));
        }
        ProviderSetupReport { candidates }
    }

    #[cfg(all(feature = "config", feature = "embedded-plugins"))]
    fn provider_setup_candidate(
        &self,
        config: &bcode_config::BcodeConfig,
        runtime_auth: &bcode_config::RuntimeAuthSubscriptions,
        input: ProviderSetupCandidateInput<'_>,
    ) -> ProviderSetupCandidateReport {
        let ProviderSetupCandidateInput {
            model_profile,
            provider_plugin_id,
            model_id,
            explicit_auth_profile,
            auth_pool,
        } = input;
        let registered = self.plugins.as_ref().and_then(|plugins| {
            let exact = plugins.auth_provider(&provider_plugin_id);
            exact.or_else(|| {
                let owned = plugins
                    .auth_provider_registry()
                    .providers()
                    .into_iter()
                    .filter(|provider| provider.plugin_id == provider_plugin_id)
                    .collect::<Vec<_>>();
                owned
                    .iter()
                    .copied()
                    .find(|provider| {
                        bcode_provider_auth::resolve_auth_provider_profile(
                            config,
                            &provider.contribution.provider_id,
                            &provider.plugin_id,
                            explicit_auth_profile,
                            runtime_auth,
                        )
                        .is_ok()
                    })
                    // `then_some(owned[0])` would index before checking the length.
                    .or(match owned.as_slice() {
                        [only] => Some(*only),
                        _ => None,
                    })
            })
        });
        let resolved = registered.and_then(|provider| {
            bcode_provider_auth::resolve_auth_provider_profile(
                config,
                &provider.contribution.provider_id,
                &provider.plugin_id,
                explicit_auth_profile,
                runtime_auth,
            )
            .ok()
        });
        let pool_ready = auth_pool.is_some_and(|pool| {
            config
                .auth
                .pools
                .get(pool)
                .is_some_and(|pool| !pool.profiles.is_empty())
                || runtime_auth
                    .pools
                    .get(pool)
                    .is_some_and(|pool| !pool.profiles.is_empty())
        });
        let auth = registered.map_or_else(
            || ProviderSetupAuthReport {
                provider_id: None,
                display_name: None,
                owner_plugin_id: None,
                profile: explicit_auth_profile.map(str::to_owned),
                ready: pool_ready || self.provider_context.auth.is_some(),
                methods: Vec::new(),
            },
            |provider| ProviderSetupAuthReport {
                provider_id: Some(provider.contribution.provider_id.clone()),
                display_name: Some(provider.contribution.display_name.clone()),
                owner_plugin_id: Some(provider.plugin_id.clone()),
                profile: resolved
                    .as_ref()
                    .map(|profile| profile.profile_name.clone()),
                ready: resolved.is_some() || pool_ready,
                methods: provider
                    .contribution
                    .methods
                    .iter()
                    .map(|method| ProviderSetupAuthMethod {
                        method_id: method.method_id().to_owned(),
                        display_name: match method {
                            bcode_plugin::AuthMethodContribution::SecretFields {
                                display_name,
                                ..
                            }
                            | bcode_plugin::AuthMethodContribution::Interactive {
                                display_name,
                                ..
                            } => display_name.clone(),
                        },
                    })
                    .collect(),
            },
        );
        ProviderSetupCandidateReport {
            model_profile,
            provider_plugin_id,
            model_id,
            auth,
        }
    }

    /// Return the configured runtime mode.
    #[must_use]
    pub const fn mode(&self) -> BcodeMode {
        self.mode
    }

    /// Return the configured daemon client when daemon-client mode is enabled.
    #[cfg(feature = "daemon-client")]
    #[must_use]
    pub const fn daemon_client(&self) -> Option<&BcodeClient> {
        self.daemon_client.as_ref()
    }
    /// Return provider capabilities for an embedded provider plugin.
    ///
    /// The request carries an empty provider context, not this handle's.
    ///
    /// # Errors
    ///
    /// Returns an error when no embedded plugin runtime is configured or the provider service
    /// cannot be invoked or decoded.
    #[cfg(feature = "embedded-plugins")]
    pub async fn provider_capabilities(
        &self,
        provider_plugin_id: impl AsRef<str>,
    ) -> Result<ProviderCapabilities> {
        let plugins = self
            .plugins
            .as_ref()
            .ok_or(BcodeError::MissingPluginRuntime)?;
        plugins
            .invoke_endpoint_scoped::<bcode_model::contract::client::CapabilitiesEndpoint>(
                provider_plugin_id.as_ref(),
                &bcode_model::contract::client::CapabilitiesRequest {
                    request: ProviderCapabilitiesRequest::default(),
                },
                bcode_plugin::PluginInvocationScope::Global,
            )
            .await
            .map_err(|error| BcodeError::ProviderConfiguration(error.to_string()))
    }

    /// Build an agent builder with every manifest-discovered embedded plugin tool registered.
    ///
    /// Definitions and routing IDs come from [`Self::discover_tools`]. Callers can continue
    /// configuring policy, exchanges, hooks, and model selection on the returned builder.
    ///
    /// # Errors
    ///
    /// Returns an error when no embedded runtime is configured or tool discovery fails.
    #[cfg(feature = "embedded-plugins")]
    pub async fn agent_with_discovered_tools(&self) -> Result<AgentBuilder> {
        self.register_discovered_tools(self.agent()).await
    }

    /// Build an agent with explicit context and manifest-discovered embedded plugin tools.
    ///
    /// Uses the same configuration and discovery as [`Self::agent_with_discovered_tools`],
    /// without generating a session ID or reading the process working directory.
    /// See [`Self::agent_from_context`] for the limits of explicit initialization.
    ///
    /// # Errors
    ///
    /// Returns an error when no embedded runtime is configured or tool discovery fails.
    #[cfg(feature = "embedded-plugins")]
    pub async fn agent_with_discovered_tools_from_context(
        &self,
        session_id: SessionId,
        cwd: PathBuf,
    ) -> Result<AgentBuilder> {
        self.register_discovered_tools(self.agent_from_context(session_id, cwd))
            .await
    }

    #[cfg(feature = "embedded-plugins")]
    async fn register_discovered_tools(&self, mut builder: AgentBuilder) -> Result<AgentBuilder> {
        let tools = self.discover_tools().await?;
        for tool in tools {
            builder = builder.plugin_tool(tool.definition, tool.plugin_id);
        }
        Ok(builder)
    }

    /// Discover tools from every manifest-declared embedded tool service.
    ///
    /// Tool definitions come directly from the owning plugin. Plugins without a declared
    /// `tool/v2` service are not queried.
    ///
    /// # Errors
    ///
    /// Returns an error when no embedded runtime is configured or any declared tool service cannot
    /// be invoked or decoded.
    #[cfg(feature = "embedded-plugins")]
    pub async fn discover_tools(&self) -> Result<Vec<DiscoveredPluginTool>> {
        let plugin_ids =
            self.plugins
                .as_ref()
                .ok_or(BcodeError::MissingPluginRuntime)?
                .registry()
                .manifests()
                .values()
                .filter(|manifest| {
                    manifest.services.iter().any(|service| {
                        service.interface_id == bcode_tool::contract::INTERFACE_ID_STR
                    })
                })
                .map(|manifest| manifest.id.clone())
                .collect::<Vec<_>>();
        let mut discovered = Vec::new();
        for plugin_id in plugin_ids {
            let list = self
                .plugins
                .as_ref()
                .ok_or(BcodeError::MissingPluginRuntime)?
                .invoke_endpoint::<bcode_tool::contract::client::ListToolsEndpoint>(&plugin_id, &())
                .await
                .map_err(|error| BcodeError::ToolExecution(error.to_string()))?;
            discovered.extend(
                list.tools
                    .into_iter()
                    .map(|definition| DiscoveredPluginTool {
                        plugin_id: plugin_id.clone(),
                        definition,
                    }),
            );
        }
        Ok(discovered)
    }

    /// Execute one manifest-discovered embedded plugin tool through the canonical agent tool path.
    ///
    /// This application-facing boundary preserves plugin-owned preparation, authorization,
    /// execution, result normalization, cancellation, and lifecycle events while allowing an
    /// embedding application to invoke a known tool without first asking a model to select it.
    ///
    /// # Errors
    ///
    /// Returns an error when plugin discovery fails, the requested tool is unavailable or
    /// ambiguous, policy preparation denies the call, or tool execution fails.
    #[cfg(feature = "embedded-plugins")]
    pub async fn execute_embedded_tool(
        &self,
        tool_name: &str,
        arguments: serde_json::Value,
    ) -> Result<ToolExecutionOutput> {
        let mut matching = self
            .discover_tools()
            .await?
            .into_iter()
            .filter(|tool| tool.definition.name == tool_name);
        let tool = matching.next().ok_or_else(|| {
            BcodeError::ToolExecution(format!("embedded tool `{tool_name}` is unavailable"))
        })?;
        if matching.next().is_some() {
            return Err(BcodeError::ToolExecution(format!(
                "embedded tool `{tool_name}` is ambiguous"
            )));
        }
        let agent = self
            .agent()
            .plugin_tool(tool.definition, tool.plugin_id)
            .build();
        agent
            .execute_tool_call(&ToolCall {
                id: format!("sdk-{tool_name}"),
                name: tool_name.to_owned(),
                arguments,
            })
            .await
    }

    /// Return the provider's subscription or account usage (quota meters and windows) for the
    /// SDK's configured authentication.
    ///
    /// Like [`Self::provider_models`], the configured provider request context is sent only to
    /// the provider it was resolved for; other providers receive an empty context. Providers
    /// without usage discovery answer with `supported: false` or refuse the operation.
    ///
    /// # Errors
    ///
    /// Returns an error when no embedded plugin runtime is configured, the provider refuses the
    /// operation, or its service cannot be invoked or decoded.
    #[cfg(feature = "embedded-plugins")]
    pub async fn provider_auth_usage(
        &self,
        provider_plugin_id: impl AsRef<str>,
    ) -> Result<bcode_model::AuthUsageResponse> {
        let provider_plugin_id = provider_plugin_id.as_ref();
        let owns_context = self
            .default_model_selector()
            .is_some_and(|selector| selector.provider_plugin_id() == Some(provider_plugin_id));
        let request = bcode_model::AuthUsageRequest {
            provider_context: if owns_context {
                self.provider_context.clone()
            } else {
                ProviderRequestContext::default()
            },
            meter_ids: Vec::new(),
        };
        self.plugins
            .as_ref()
            .ok_or(BcodeError::MissingPluginRuntime)?
            .invoke_endpoint_scoped::<bcode_model::contract::client::AuthUsageEndpoint>(
                provider_plugin_id,
                &bcode_model::contract::client::AuthUsageRequest {
                    request: request.clone(),
                },
                bcode_plugin::PluginInvocationScope::Global,
            )
            .await
            .map_err(|error| BcodeError::ProviderConfiguration(error.to_string()))
    }

    /// Return models advertised by an embedded provider plugin, enriched with the embedded model
    /// catalog (context windows, reasoning controls, pricing).
    ///
    /// The SDK's provider request context (configured settings and credentials) is sent only to
    /// the provider it was resolved for, the default selection's provider; other providers
    /// receive an empty context, so credentials never cross providers.
    ///
    /// # Errors
    ///
    /// Returns an error when no embedded plugin runtime is configured or the provider service
    /// cannot be invoked or decoded.
    #[cfg(feature = "embedded-plugins")]
    pub async fn provider_models(&self, provider_plugin_id: impl AsRef<str>) -> Result<ModelList> {
        let provider_plugin_id = provider_plugin_id.as_ref();
        let selector = self
            .default_model_selector()
            .filter(|selector| selector.provider_plugin_id() == Some(provider_plugin_id));
        let selected_model_id = selector.map(|selector| selector.model_id().to_owned());
        let request = bcode_model::ModelListRequest {
            provider_context: if selector.is_some() {
                self.provider_context.clone()
            } else {
                ProviderRequestContext::default()
            },
            selected_model_id: selected_model_id.clone(),
        };
        let models = self
            .plugins
            .as_ref()
            .ok_or(BcodeError::MissingPluginRuntime)?
            .invoke_endpoint_scoped::<bcode_model::contract::client::ModelsEndpoint>(
                provider_plugin_id,
                &bcode_model::contract::client::ModelsRequest {
                    request: request.clone(),
                },
                bcode_plugin::PluginInvocationScope::Global,
            )
            .await
            .map_err(|error| BcodeError::ProviderConfiguration(error.to_string()))?;
        Ok(bcode_model_catalog::ModelCatalogResolver::embedded()
            .resolve_selection(
                models,
                selected_model_id.as_deref(),
                selected_model_id.as_deref(),
            )
            .await)
    }
}

/// Load plugins the way the daemon does: each with its `bcode.toml` section,
/// a state directory, and invocation-time credentials (see
/// [`bcode_plugin_config`]). Embedded hosts keep plugin state apart from any
/// daemon's.
#[cfg(all(feature = "config", feature = "embedded-plugins"))]
fn load_configured_plugins(
    config: &bcode_config::BcodeConfig,
    selection: &bcode_plugin::PluginSelection,
    static_plugins: &[bcode_plugin::StaticBundledPlugin],
    overlays: &BTreeMap<String, serde_json::Value>,
) -> Result<bcode_plugin::PluginRuntimeHost> {
    let state_base = bcode_config::default_state_dir()
        .join("derived")
        .join("plugins")
        .join("embedded");
    let configs = bcode_plugin_config::resolve_plugin_configs_with_overlays(
        config,
        static_plugins,
        &state_base,
        overlays,
    );
    Ok(bcode_plugin_config::load_plugin_runtime_host(
        selection,
        bcode_plugin::discover_plugins()?,
        static_plugins,
        configs,
    )?)
}

/// Builder for [`Bcode`].
#[derive(Debug, Clone)]
pub struct BcodeBuilder {
    provider_factory: Option<SdkProviderFactory>,
    tool_artifact_root: Option<PathBuf>,
    mode: BcodeMode,
    runtime: AgentRuntime,
    provider_registry: ProviderRegistry,
    provider_context: ProviderRequestContext,
    #[cfg(feature = "daemon-client")]
    daemon_client: Option<BcodeClient>,
    #[cfg(feature = "embedded-plugins")]
    provider: Option<PluginModelProviderInvoker>,
    #[cfg(feature = "embedded-plugins")]
    plugins: Option<bcode_plugin::PluginRuntimeHost>,
}

impl Default for BcodeBuilder {
    fn default() -> Self {
        Self {
            provider_factory: None,
            tool_artifact_root: None,
            mode: BcodeMode::Embedded,
            runtime: AgentRuntime::new(),
            provider_registry: ProviderRegistry::new(),
            provider_context: ProviderRequestContext::default(),
            #[cfg(feature = "daemon-client")]
            daemon_client: None,
            #[cfg(feature = "embedded-plugins")]
            provider: None,
            #[cfg(feature = "embedded-plugins")]
            plugins: None,
        }
    }
}

impl BcodeBuilder {
    /// Configure provider acquisition inherited by this handle's agents.
    ///
    /// Each generation or stream acquires its own invoker through the existing agent
    /// factory boundary. Building or cloning the SDK does not invoke the factory.
    /// This takes precedence over plugin-backed provider execution without changing
    /// plugin tool discovery or model selection. An agent can override the factory.
    /// The caller owns acquisition effects; no plugin runtime is required.
    #[must_use]
    pub fn provider_factory<F>(mut self, factory: F) -> Self
    where
        F: Fn() -> Box<dyn ModelProviderInvoker> + Send + Sync + 'static,
    {
        self.provider_factory = Some(SdkProviderFactory(Arc::new(factory)));
        self
    }

    /// Supply the caller-owned absolute tool-artifact root inherited by this handle's agents.
    ///
    /// This setter performs no filesystem access. Tool execution rejects relative roots;
    /// tool owners remain responsible for path confinement. The caller owns retention and
    /// cleanup. An agent may override this default with [`AgentBuilder::tool_artifact_root`].
    /// This does not select or relocate canonical session storage or configure a daemon.
    #[must_use]
    pub fn tool_artifact_root(mut self, root: impl Into<PathBuf>) -> Self {
        self.tool_artifact_root = Some(root.into());
        self
    }

    /// Configure the runtime mode.
    #[must_use]
    pub const fn mode(mut self, mode: BcodeMode) -> Self {
        self.mode = mode;
        self
    }

    /// Configure the reusable agent runtime used by agents built from this handle.
    #[must_use]
    pub fn runtime(mut self, runtime: AgentRuntime) -> Self {
        self.runtime = runtime;
        self
    }

    /// Configure the provider registry/defaults used by this SDK handle.
    #[must_use]
    pub fn provider_registry(mut self, provider_registry: ProviderRegistry) -> Self {
        self.provider_registry = provider_registry;
        self
    }

    /// Configure already-resolved provider request context inherited by this handle's agents.
    ///
    /// This performs no authentication or configuration lookup. Callers own resolution through
    /// the provider-auth domain. Later configuration-loading methods may replace this context;
    /// individual agent builders can override it.
    #[must_use]
    pub fn provider_context(mut self, context: ProviderRequestContext) -> Self {
        self.provider_context = context;
        self
    }

    /// Configure provider/model defaults from an already loaded Bcode configuration.
    ///
    /// Process environment provider/model overrides are applied using Bcode's standard resolution
    /// rules. Explicit builder calls made after this method can replace these defaults.
    #[cfg(feature = "config")]
    #[must_use]
    pub fn provider_defaults_from_config(mut self, config: &bcode_config::BcodeConfig) -> Self {
        let selection = config.resolved_model_selection();
        self.provider_registry = ProviderRegistry::from_resolved_model_selection(&selection);
        self.provider_context = bcode_provider_auth::resolve_provider_request_context(
            bcode_provider_auth::ProviderRequestContextResolution { config, selection },
        );
        self
    }

    /// Configure provider/model defaults, rejecting invalid runtime auth selections.
    ///
    /// # Errors
    /// Returns configuration or authentication-metadata errors before installing defaults.
    #[cfg(feature = "config")]
    pub fn try_provider_defaults_from_config(
        mut self,
        config: &bcode_config::BcodeConfig,
    ) -> Result<Self> {
        let selection = config.resolved_model_selection();
        let context = bcode_provider_auth::try_resolve_provider_request_context(
            bcode_provider_auth::ProviderRequestContextResolution {
                config,
                selection: selection.clone(),
            },
        )?;
        self.provider_registry = ProviderRegistry::from_resolved_model_selection(&selection);
        self.provider_context = context;
        Ok(self)
    }

    /// Configure provider/model defaults from a Bcode configuration and explicit environment.
    ///
    /// The provider request context is left unchanged.
    #[cfg(feature = "config")]
    #[must_use]
    pub fn provider_defaults_from_config_environment(
        mut self,
        config: &bcode_config::BcodeConfig,
        environment: &impl bcode_config::ConfigEnvironment,
    ) -> Self {
        self.provider_registry = ProviderRegistry::from_config_environment(config, environment);
        self
    }

    /// Configure provider/model and auth defaults from explicit initialization inputs.
    ///
    /// Model selection uses the supplied environment, and auth pool ordering uses the
    /// supplied subscription registry instead of discovering that registry on disk.
    /// Auth profile materialization still uses native effects: `sshenv` profiles may
    /// reconcile vault security, read credentials, and consult process environment.
    /// This is not an effect-free or fully simulated initialization path. Callers with
    /// already-resolved auth can use [`Self::provider_context`] instead. This does not
    /// load plugins; later builder calls may override the resulting defaults.
    #[cfg(feature = "config")]
    #[must_use]
    pub fn provider_defaults_from_inputs(
        self,
        config: &bcode_config::BcodeConfig,
        environment: &impl bcode_config::ConfigEnvironment,
        subscriptions: &bcode_config::RuntimeAuthSubscriptions,
    ) -> Self {
        self.provider_defaults_with_auth_resolver(
            config,
            environment,
            subscriptions,
            bcode_provider_auth::resolve_auth_profile,
        )
    }

    /// Configure model and auth defaults with caller-owned credential acquisition.
    ///
    /// One canonical model selection supplies both registry defaults and auth resolution.
    /// Subscription discovery and native credential acquisition are not invoked; effects
    /// and credential custody of the supplied resolver remain the caller's responsibility.
    /// Later builder calls may override these defaults. No plugins are loaded.
    #[cfg(feature = "config")]
    #[must_use]
    pub fn provider_defaults_with_auth_resolver(
        mut self,
        config: &bcode_config::BcodeConfig,
        environment: &impl bcode_config::ConfigEnvironment,
        subscriptions: &bcode_config::RuntimeAuthSubscriptions,
        resolve: impl FnMut(
            &str,
            &bcode_config::AuthProfileConfig,
        ) -> bcode_provider_auth::ResolvedProviderAuth,
    ) -> Self {
        let selection = config.resolved_model_selection_with_environment(environment);
        self.provider_registry = ProviderRegistry::from_resolved_model_selection(&selection);
        self.provider_context = bcode_provider_auth::resolve_provider_request_context_with_resolver(
            bcode_provider_auth::ProviderRequestContextResolution { config, selection },
            subscriptions,
            resolve,
        );
        self
    }

    /// Configure defaults with fallible, caller-selected credential materialization.
    ///
    /// Uses canonical model and auth-pool selection. A materialization failure aborts the
    /// builder operation; it never substitutes native credentials or returns partial defaults.
    /// This snapshots credentials at initialization, not on every request.
    ///
    /// # Errors
    /// Returns the first selected resolver error, without invoking it for further candidates.
    #[cfg(feature = "config")]
    pub fn try_provider_defaults_with_auth_resolver<E>(
        self,
        config: &bcode_config::BcodeConfig,
        environment: &impl bcode_config::ConfigEnvironment,
        subscriptions: &bcode_config::RuntimeAuthSubscriptions,
        mut resolve: impl FnMut(
            &str,
            &bcode_config::AuthProfileConfig,
        )
            -> std::result::Result<bcode_provider_auth::ResolvedProviderAuth, E>,
    ) -> std::result::Result<Self, E> {
        let mut failure = None;
        let builder = self.provider_defaults_with_auth_resolver(
            config,
            environment,
            subscriptions,
            |name, profile| {
                if failure.is_some() {
                    return bcode_provider_auth::ResolvedProviderAuth::default();
                }
                match resolve(name, profile) {
                    Ok(auth) => auth,
                    Err(error) => {
                        failure = Some(error);
                        bcode_provider_auth::ResolvedProviderAuth::default()
                    }
                }
            },
        );
        failure.map_or_else(|| Ok(builder), Err)
    }

    /// Configure model and auth defaults from an exclusively owned auth store.
    ///
    /// Resolves one current snapshot without ambient subscription or credential discovery.
    /// This configures initial defaults; it does not retain the store or refresh per turn.
    /// The caller retains ownership and supplies credential materialization effects.
    ///
    /// # Errors
    /// Returns storage access or snapshot validation errors without ambient fallback.
    #[cfg(feature = "config")]
    pub fn provider_defaults_from_store(
        mut self,
        config: &bcode_config::BcodeConfig,
        environment: &impl bcode_config::ConfigEnvironment,
        store: &bcode_provider_auth::store::AuthStore,
        resolve: impl FnMut(
            &str,
            &bcode_config::AuthProfileConfig,
        ) -> bcode_provider_auth::ResolvedProviderAuth,
    ) -> std::result::Result<Self, bcode_provider_auth::store::AuthStoreError> {
        let selection = config.resolved_model_selection_with_environment(environment);
        self.provider_registry = ProviderRegistry::from_resolved_model_selection(&selection);
        self.provider_context = store.resolve_provider_context(
            bcode_provider_auth::ProviderRequestContextResolution { config, selection },
            resolve,
        )?;
        Ok(self)
    }

    /// Load Bcode's layered configuration and configure its provider/model defaults.
    ///
    /// # Errors
    ///
    /// Returns an error if an existing config layer cannot be read, parsed, or composed, or if
    /// required runtime authentication metadata is invalid.
    #[cfg(feature = "config")]
    pub fn load_provider_defaults(self) -> Result<Self> {
        let config = bcode_config::load_config()?;
        self.try_provider_defaults_from_config(&config)
    }

    /// Configure the default provider/model selector for agents built from this SDK handle.
    #[must_use]
    pub fn default_model(mut self, model: impl Into<ModelSelector>) -> Self {
        self.provider_registry = self.provider_registry.default_model(model);
        self
    }

    /// Register a provider plugin ID in this SDK handle's provider registry.
    #[must_use]
    pub fn provider(mut self, provider_plugin_id: impl Into<String>) -> Self {
        self.provider_registry = self.provider_registry.provider(provider_plugin_id);
        self
    }

    /// Configure a daemon-backed programmatic client path.
    ///
    /// For a host-owned server at an explicit durable location, pass a client constructed
    /// with [`BcodeClient::for_state_location`]. This preserves its location identity across
    /// handshakes and reconnections without changing process state or SDK session persistence.
    #[cfg(feature = "daemon-client")]
    #[must_use]
    pub fn daemon_client(mut self, client: BcodeClient) -> Self {
        self.mode = BcodeMode::Daemon;
        self.daemon_client = Some(client);
        self
    }

    /// Configure the default local daemon-backed programmatic client path.
    #[cfg(feature = "daemon-client")]
    #[must_use]
    pub fn default_daemon_client(self) -> Self {
        self.daemon_client(BcodeClient::default_endpoint())
    }

    /// Configure the embedded provider invoker inherited by this handle's agents.
    ///
    /// Preserves caller-resolved authentication inputs when the `config` feature is enabled.
    /// This does not change the runtime used for tool
    /// discovery or execution. A later [`Self::plugin_runtime`] call replaces this invoker.
    #[cfg(feature = "embedded-plugins")]
    #[must_use]
    pub fn provider_invoker(mut self, provider: PluginModelProviderInvoker) -> Self {
        self.provider = Some(provider);
        self
    }

    /// Configure a plugin-backed embedded provider invoker.
    #[cfg(feature = "embedded-plugins")]
    #[must_use]
    pub fn plugin_runtime(mut self, plugins: bcode_plugin::PluginRuntimeHost) -> Self {
        self.provider = Some(PluginModelProviderInvoker::new(plugins.clone()));
        self.plugins = Some(plugins);
        self
    }

    /// Build the SDK handle.
    #[cfg(all(not(feature = "embedded-plugins"), not(feature = "daemon-client")))]
    #[must_use]
    pub fn build(self) -> Bcode {
        Bcode {
            provider_factory: self.provider_factory,
            tool_artifact_root: self.tool_artifact_root,
            mode: self.mode,
            runtime: self.runtime,
            provider_registry: self.provider_registry,
            provider_context: self.provider_context,
        }
    }

    /// Build the SDK handle.
    #[cfg(all(not(feature = "embedded-plugins"), feature = "daemon-client"))]
    #[must_use]
    pub fn build(self) -> Bcode {
        let daemon_client = self
            .daemon_client
            .or_else(|| (self.mode == BcodeMode::Daemon).then(BcodeClient::default_endpoint));
        Bcode {
            tool_artifact_root: self.tool_artifact_root,
            mode: self.mode,
            runtime: self.runtime,
            provider_registry: self.provider_registry,
            provider_context: self.provider_context,
            provider_factory: self.provider_factory,
            daemon_client,
        }
    }

    /// Build the SDK handle.
    #[cfg(all(feature = "embedded-plugins", not(feature = "daemon-client")))]
    #[must_use]
    pub fn build(self) -> Bcode {
        Bcode {
            provider_factory: self.provider_factory,
            tool_artifact_root: self.tool_artifact_root,
            mode: self.mode,
            runtime: self.runtime,
            provider_registry: self.provider_registry,
            provider_context: self.provider_context,
            provider: self.provider,
            plugins: self.plugins,
        }
    }

    /// Build the SDK handle.
    #[cfg(all(feature = "embedded-plugins", feature = "daemon-client"))]
    #[must_use]
    pub fn build(self) -> Bcode {
        let daemon_client = self
            .daemon_client
            .or_else(|| (self.mode == BcodeMode::Daemon).then(BcodeClient::default_endpoint));
        Bcode {
            tool_artifact_root: self.tool_artifact_root,
            mode: self.mode,
            runtime: self.runtime,
            provider_registry: self.provider_registry,
            provider_context: self.provider_context,
            provider_factory: self.provider_factory,
            daemon_client,
            provider: self.provider,
            plugins: self.plugins,
        }
    }
}

/// Current renderer-neutral frontend event/snapshot schema version.
pub const FRONTEND_CONTRACT_SCHEMA_VERSION: u32 = 3;

/// Provider/plugin-independent transcript content for frontend snapshots.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum FrontendContentBlock {
    /// Plain visible text.
    Text {
        /// Visible text content.
        text: String,
    },
    /// Provider-neutral image content.
    Image {
        /// Provider-neutral image content.
        image: bcode_model::ImageContent,
    },
    /// Complete model-requested tool call.
    ToolCall {
        /// Complete tool call.
        call: ToolCall,
    },
    /// Complete model-visible tool result.
    ToolResult {
        /// Complete model-visible tool result.
        result: ToolResult,
    },
}

/// Provider/plugin-independent visible transcript message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrontendMessage {
    /// Message role.
    pub role: MessageRole,
    /// Visible neutral content. Provider extensions and cache points are omitted.
    pub content: Vec<FrontendContentBlock>,
}

impl From<&ModelMessage> for FrontendMessage {
    fn from(message: &ModelMessage) -> Self {
        Self {
            role: message.role,
            content: message
                .content
                .iter()
                .filter_map(|content| match content {
                    ModelContentBlock::Text { text } => {
                        Some(FrontendContentBlock::Text { text: text.clone() })
                    }
                    ModelContentBlock::Image { image } => Some(FrontendContentBlock::Image {
                        image: image.clone(),
                    }),
                    ModelContentBlock::ToolCall { call } => {
                        Some(FrontendContentBlock::ToolCall { call: call.clone() })
                    }
                    ModelContentBlock::ToolResult { result } => {
                        Some(FrontendContentBlock::ToolResult {
                            result: result.clone(),
                        })
                    }
                    ModelContentBlock::CachePoint { .. }
                    | ModelContentBlock::ProviderExtension { .. } => None,
                })
                .collect(),
        }
    }
}

/// Renderer-neutral event safe for terminal, desktop, web, and service frontends.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub enum FrontendEvent {
    /// Provider turn started.
    TurnStarted,
    /// Positioned semantic output, as plugin providers emit it.
    Output {
        /// Stable semantic output position within the provider round.
        position: bcode_session_models::TurnOutputPosition,
        /// Provider-neutral output payload.
        event: bcode_model::ProviderOutputEvent,
    },
    /// Final structured-output deltas are beginning after any tool/work rounds.
    StructuredOutputFinalizationStarted,
    /// Visible assistant text delta without a position, as in-process providers emit it.
    TextDelta(String),
    /// Ordered assistant text stream operation.
    ///
    /// Stream generation, revision, and byte offset are independent from the enclosing frontend
    /// delivery `sequence`.
    TextStreamUpdated {
        /// Stable assistant segment identifier scoped to the owning turn.
        segment_id: String,
        /// Semantic segment order within the turn.
        segment_order: u32,
        /// Generation-scoped ordered text operation.
        update: bcode_session_models::TextStreamUpdate,
    },
    /// Legacy visible reasoning delta.
    ///
    /// This compatibility projection loses representation kind, part identity, order, and
    /// lifecycle. New frontends should consume [`Self::ReasoningActivity`].
    ReasoningDelta(String),
    /// Provider-neutral reasoning activity operation.
    ReasoningActivity(bcode_session_models::ReasoningActivityEvent),
    /// Ordered readable text operation for one structured reasoning part.
    ReasoningTextStreamUpdated {
        /// Stable activity identifier scoped to the owning turn.
        activity_id: String,
        /// Stable activity order within the turn.
        activity_order: u32,
        /// Stable readable part identifier scoped to the activity.
        part_id: String,
        /// Portable reasoning representation kind.
        kind: bcode_session_models::ReasoningContentKind,
        /// Portable semantic role.
        role: bcode_session_models::ReasoningContentRole,
        /// Stable part order within the activity.
        part_order: u32,
        /// Generation-scoped ordered text operation.
        update: bcode_session_models::TextStreamUpdate,
    },
    /// Tool call began.
    ToolCallStarted {
        /// Provider call ID.
        call_id: String,
        /// Requested tool name.
        name: String,
    },
    /// Incremental tool-call argument data.
    ToolCallDelta {
        /// Provider call ID.
        call_id: String,
        /// Argument delta.
        delta: String,
    },
    /// Complete tool call.
    ToolCallFinished(ToolCall),
    /// Complete model-visible tool result.
    ToolResult(ToolResult),
    /// Provider usage update.
    Usage(TokenUsage),
    /// Provider-confirmed complete request input tokens.
    ExactRequestInputTokens {
        /// Exact token count.
        tokens: u64,
    },
    /// Provider context was compacted.
    ContextCompacted,
    /// Provider retry was scheduled.
    RetryScheduled {
        /// Human-readable retry reason.
        message: String,
        /// Scheduled Unix timestamp.
        retry_at_unix: u64,
    },
    /// Visible warning.
    Warning(String),
    /// Visible provider error.
    Error {
        /// Safe error message.
        message: String,
    },
    /// Provider round completed successfully.
    ///
    /// A turn that runs tools has one for each round, so this does not always end the turn.
    Finished {
        /// Stop reason of the round.
        stop_reason: StopReason,
        /// Provider usage of the round when available.
        usage: Option<TokenUsage>,
        /// Latency of the round in milliseconds.
        latency_ms: u64,
    },
    /// Turn was cancelled.
    Cancelled,
}

impl FrontendEvent {
    /// Project one normalized runtime event, omitting provider metadata and request-projection
    /// internals by construction.
    #[must_use]
    pub fn from_agent_event(event: &AgentEvent) -> Option<Self> {
        match event {
            AgentEvent::TurnStarted => Some(Self::TurnStarted),
            AgentEvent::Output { position, event } => Some(Self::Output {
                position: *position,
                event: event.clone(),
            }),
            AgentEvent::StructuredOutputFinalizationStarted => {
                Some(Self::StructuredOutputFinalizationStarted)
            }
            AgentEvent::TextDelta(text) => Some(Self::TextDelta(text.clone())),
            AgentEvent::ReasoningDelta(text) => Some(Self::ReasoningDelta(text.clone())),
            AgentEvent::ReasoningActivity(event) => Some(Self::ReasoningActivity(event.clone())),
            AgentEvent::ToolCallStarted { call_id, name } => Some(Self::ToolCallStarted {
                call_id: call_id.clone(),
                name: name.clone(),
            }),
            AgentEvent::ToolCallDelta { call_id, delta } => Some(Self::ToolCallDelta {
                call_id: call_id.clone(),
                delta: delta.clone(),
            }),
            AgentEvent::ToolCallFinished(call) => Some(Self::ToolCallFinished(call.clone())),
            AgentEvent::ToolResult(result) => Some(Self::ToolResult(result.clone())),
            AgentEvent::Usage(usage) => Some(Self::Usage(usage.clone())),
            AgentEvent::ExactRequestInputTokens(tokens) => Some(Self::ExactRequestInputTokens {
                tokens: tokens.get(),
            }),
            AgentEvent::ContextCompacted => Some(Self::ContextCompacted),
            AgentEvent::RetryScheduled {
                message,
                retry_at_unix,
            } => Some(Self::RetryScheduled {
                message: message.clone(),
                retry_at_unix: *retry_at_unix,
            }),
            AgentEvent::Warning(message) => Some(Self::Warning(message.clone())),
            AgentEvent::ProviderError { message, .. } => Some(Self::Error {
                message: message.clone(),
            }),
            AgentEvent::Finished {
                stop_reason,
                usage,
                latency_ms,
            } => Some(Self::Finished {
                stop_reason: *stop_reason,
                usage: usage.clone(),
                latency_ms: *latency_ms,
            }),
            AgentEvent::Cancelled => Some(Self::Cancelled),
            AgentEvent::RequestProjection(_) | AgentEvent::ProviderMetadata { .. } => None,
        }
    }
}

/// Versioned, correlated frontend event envelope.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrontendEventEnvelope {
    /// Frontend contract schema version.
    pub schema_version: u32,
    /// Session correlated with this event.
    pub session_id: SessionId,
    /// Turn correlated with this event.
    pub turn_id: String,
    /// Monotonic sequence within the correlated turn cursor.
    pub sequence: u64,
    /// Renderer-neutral event payload.
    pub event: FrontendEvent,
}

/// Sequence allocator and provider-safe projector for one frontend turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FrontendEventCursor {
    session_id: SessionId,
    turn_id: String,
    next_sequence: u64,
}

impl FrontendEventCursor {
    /// Create a cursor at an application-selected resume sequence.
    #[must_use]
    pub fn new(session_id: SessionId, turn_id: impl Into<String>, next_sequence: u64) -> Self {
        Self {
            session_id,
            turn_id: turn_id.into(),
            next_sequence,
        }
    }

    /// Return the next sequence that will be assigned to a projected event.
    #[must_use]
    pub const fn next_sequence(&self) -> u64 {
        self.next_sequence
    }

    /// Project one runtime event. Provider-internal events return `None` and consume no sequence.
    #[must_use]
    pub fn project(&mut self, event: &AgentEvent) -> Option<FrontendEventEnvelope> {
        let event = FrontendEvent::from_agent_event(event)?;
        let envelope = FrontendEventEnvelope {
            schema_version: FRONTEND_CONTRACT_SCHEMA_VERSION,
            session_id: self.session_id,
            turn_id: self.turn_id.clone(),
            sequence: self.next_sequence,
            event,
        };
        self.next_sequence = self.next_sequence.saturating_add(1);
        Some(envelope)
    }
}

/// Frontend turn lifecycle status.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FrontendTurnStatus {
    /// The turn may still produce events.
    Active,
    /// A provider round of the turn completed successfully.
    ///
    /// A turn that runs tools can still continue.
    Completed,
    /// The turn was cancelled.
    Cancelled,
    /// The turn ended with an error.
    Failed,
}

/// Materialized renderer-neutral state for one turn.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrontendTurnSnapshot {
    /// Correlated turn ID.
    pub turn_id: String,
    /// Current materialized lifecycle status.
    pub status: FrontendTurnStatus,
    /// Concatenated visible assistant text from output and text-delta events.
    /// [`FrontendEvent::TextStreamUpdated`] operations are not added to it.
    pub text: String,
    /// Latest text stream operation per assistant segment, keyed by stable segment identity.
    /// Earlier operations are not accumulated.
    #[serde(default)]
    pub text_streams: BTreeMap<String, bcode_session_models::TextStreamUpdate>,
    /// Concatenated compatibility projection of visible reasoning text.
    ///
    /// Distinct structured parts are separated by blank lines. This field is lossy; use
    /// [`Self::reasoning_events`] when identity, representation, or lifecycle matters.
    pub reasoning: String,
    /// Provider-neutral reasoning operations in provider order.
    #[serde(default)]
    pub reasoning_events: Vec<ReasoningActivityEvent>,
    /// Latest stream operation per structured-reasoning part, keyed by `activity_id/part_id`.
    /// Earlier operations are not accumulated.
    #[serde(default)]
    pub reasoning_text_streams: BTreeMap<String, bcode_session_models::TextStreamUpdate>,
    /// Latest provider usage, which does not include earlier provider rounds of the turn.
    pub usage: Option<TokenUsage>,
    /// Provider-confirmed exact input context for the request.
    pub exact_request_input_tokens: Option<u64>,
    /// Terminal stop reason when known.
    pub stop_reason: Option<StopReason>,
    /// Terminal latency in milliseconds when known.
    pub latency_ms: Option<u64>,
    /// Complete observed tool calls in event order.
    pub tool_calls: Vec<ToolCall>,
    /// Complete observed tool results in event order.
    pub tool_results: Vec<ToolResult>,
    /// Visible warnings in event order.
    pub warnings: Vec<String>,
    /// Last visible terminal error message.
    pub last_error: Option<String>,
}

fn project_reasoning_text(events: &[ReasoningActivityEvent]) -> String {
    #[derive(Default)]
    struct ActivityProjection {
        order: u32,
        parts: BTreeMap<String, (u32, ReasoningContentKind, String)>,
    }

    let mut activities = BTreeMap::<String, ActivityProjection>::new();
    for event in events {
        let activity = activities
            .entry(event.activity_id().to_owned())
            .or_default();
        activity.order = event.activity_order();
        match event {
            ReasoningActivityEvent::PartDelta {
                part_id,
                kind,
                part_order,
                text,
                ..
            } => {
                let part = activity
                    .parts
                    .entry(part_id.clone())
                    .or_insert_with(|| (*part_order, *kind, String::new()));
                part.0 = *part_order;
                part.1 = *kind;
                part.2.push_str(text);
            }
            ReasoningActivityEvent::PartCompleted {
                part_id,
                kind,
                part_order,
                text,
                ..
            } => {
                activity
                    .parts
                    .insert(part_id.clone(), (*part_order, *kind, text.clone()));
            }
            ReasoningActivityEvent::Started { .. }
            | ReasoningActivityEvent::OpaqueObserved { .. }
            | ReasoningActivityEvent::Finished { .. } => {}
        }
    }

    let mut activities = activities.into_iter().collect::<Vec<_>>();
    activities.sort_by_key(|(activity_id, activity)| (activity.order, activity_id.clone()));
    activities
        .into_iter()
        .flat_map(|(_, activity)| {
            let mut parts = activity.parts.into_iter().collect::<Vec<_>>();
            parts.sort_by_key(|(part_id, (order, kind, _))| (*order, *kind, part_id.clone()));
            parts
                .into_iter()
                .map(|(_, (_, _, text))| text)
                .filter(|text| !text.is_empty())
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}

impl FrontendTurnSnapshot {
    const fn new(turn_id: String) -> Self {
        Self {
            turn_id,
            status: FrontendTurnStatus::Active,
            text: String::new(),
            text_streams: BTreeMap::new(),
            reasoning: String::new(),
            reasoning_events: Vec::new(),
            reasoning_text_streams: BTreeMap::new(),
            usage: None,
            exact_request_input_tokens: None,
            stop_reason: None,
            latency_ms: None,
            tool_calls: Vec::new(),
            tool_results: Vec::new(),
            warnings: Vec::new(),
            last_error: None,
        }
    }

    fn apply(&mut self, event: &FrontendEvent) {
        match event {
            FrontendEvent::TurnStarted
            | FrontendEvent::StructuredOutputFinalizationStarted
            | FrontendEvent::ToolCallStarted { .. }
            | FrontendEvent::ToolCallDelta { .. }
            | FrontendEvent::RetryScheduled { .. }
            | FrontendEvent::ContextCompacted => {}
            FrontendEvent::Output { event, .. } => match event {
                bcode_model::ProviderOutputEvent::TextDelta { text } => self.text.push_str(text),
                bcode_model::ProviderOutputEvent::ReasoningActivity { event } => {
                    self.reasoning_events.push(event.clone());
                    self.reasoning = project_reasoning_text(&self.reasoning_events);
                }
                bcode_model::ProviderOutputEvent::ToolCallFinished { call } => {
                    self.tool_calls.push(call.clone());
                }
                bcode_model::ProviderOutputEvent::ToolCallStarted { .. }
                | bcode_model::ProviderOutputEvent::ToolCallDelta { .. } => {}
            },
            FrontendEvent::TextDelta(text) => self.text.push_str(text),
            FrontendEvent::TextStreamUpdated {
                segment_id, update, ..
            } => {
                self.text_streams.insert(segment_id.clone(), update.clone());
            }
            FrontendEvent::ReasoningDelta(text) => self.reasoning.push_str(text),
            FrontendEvent::ReasoningActivity(event) => {
                self.reasoning_events.push(event.clone());
                self.reasoning = project_reasoning_text(&self.reasoning_events);
            }
            FrontendEvent::ReasoningTextStreamUpdated {
                activity_id,
                part_id,
                update,
                ..
            } => {
                self.reasoning_text_streams
                    .insert(format!("{activity_id}/{part_id}"), update.clone());
            }
            FrontendEvent::ToolCallFinished(call) => self.tool_calls.push(call.clone()),
            FrontendEvent::ToolResult(result) => self.tool_results.push(result.clone()),
            FrontendEvent::Usage(usage) => self.usage = Some(usage.clone()),
            FrontendEvent::ExactRequestInputTokens { tokens } => {
                self.exact_request_input_tokens = Some(*tokens);
            }
            FrontendEvent::Warning(message) => self.warnings.push(message.clone()),
            FrontendEvent::Error { message } => {
                self.last_error = Some(message.clone());
                self.status = FrontendTurnStatus::Failed;
            }
            FrontendEvent::Finished {
                stop_reason,
                usage,
                latency_ms,
            } => {
                self.status = FrontendTurnStatus::Completed;
                self.stop_reason = Some(*stop_reason);
                self.usage.clone_from(usage);
                self.latency_ms = Some(*latency_ms);
            }
            FrontendEvent::Cancelled => {
                self.status = FrontendTurnStatus::Cancelled;
                self.stop_reason = Some(StopReason::Cancelled);
            }
        }
    }
}

/// Result of idempotently applying a frontend event envelope.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrontendSnapshotApplyOutcome {
    /// The event was new and changed materialized state.
    Applied,
    /// The event exactly matched one already applied at the same sequence.
    Duplicate,
}

/// Validation failure while materializing a frontend snapshot.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum FrontendSnapshotError {
    /// Envelope uses an unsupported schema version.
    #[error("unsupported frontend schema version {0}")]
    UnsupportedVersion(u32),
    /// Envelope belongs to another session.
    #[error("frontend event belongs to a different session")]
    SessionMismatch,
    /// Envelope skipped the next required sequence.
    #[error("frontend event sequence gap: expected {expected}, received {actual}")]
    SequenceGap {
        /// Next required sequence.
        expected: u64,
        /// Received sequence.
        actual: u64,
    },
    /// Duplicate sequence carried a different payload.
    #[error("frontend duplicate sequence {sequence} has conflicting payload")]
    ConflictingDuplicate {
        /// Conflicting sequence.
        sequence: u64,
    },
    /// Envelope belongs to another active turn.
    #[error("frontend event belongs to turn {actual}, active turn is {expected}")]
    TurnMismatch {
        /// Active turn ID.
        expected: String,
        /// Received turn ID.
        actual: String,
    },
}

/// Serializable renderer-neutral session snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrontendSessionSnapshot {
    /// Frontend contract schema version.
    pub schema_version: u32,
    /// Materialized session ID.
    pub session_id: SessionId,
    /// Provider-neutral visible transcript.
    pub transcript: Vec<FrontendMessage>,
    /// Active or most recently materialized turn.
    pub active_turn: Option<FrontendTurnSnapshot>,
    /// Next event sequence required by this snapshot.
    pub next_sequence: u64,
    #[serde(default)]
    applied_event_digests: BTreeMap<u64, String>,
}

impl FrontendSessionSnapshot {
    /// Create a snapshot from visible neutral transcript messages.
    #[must_use]
    pub fn new(session_id: SessionId, transcript: &[ModelMessage]) -> Self {
        Self {
            schema_version: FRONTEND_CONTRACT_SCHEMA_VERSION,
            session_id,
            transcript: transcript.iter().map(FrontendMessage::from).collect(),
            active_turn: None,
            next_sequence: 0,
            applied_event_digests: BTreeMap::new(),
        }
    }

    /// Replace the visible transcript using the same provider-safe projection.
    pub fn replace_transcript(&mut self, transcript: &[ModelMessage]) {
        self.transcript = transcript.iter().map(FrontendMessage::from).collect();
    }

    /// Idempotently apply one event, rejecting gaps, conflicting duplicates, and mixed turns.
    ///
    /// Sequences continue across turns, so start a later turn's [`FrontendEventCursor`] at
    /// [`Self::next_sequence`].
    ///
    /// A started turn that ends with an error can lack a terminal event. Project an
    /// [`AgentEvent::ProviderError`] or [`AgentEvent::Cancelled`] for it then, or it stays active
    /// and the next turn is rejected.
    ///
    /// # Errors
    ///
    /// Returns a typed contract error for unsupported versions or incoherent delivery.
    pub fn apply_event(
        &mut self,
        envelope: &FrontendEventEnvelope,
    ) -> std::result::Result<FrontendSnapshotApplyOutcome, FrontendSnapshotError> {
        if envelope.schema_version != FRONTEND_CONTRACT_SCHEMA_VERSION {
            return Err(FrontendSnapshotError::UnsupportedVersion(
                envelope.schema_version,
            ));
        }
        if envelope.session_id != self.session_id {
            return Err(FrontendSnapshotError::SessionMismatch);
        }
        let digest = frontend_event_digest(envelope);
        if envelope.sequence < self.next_sequence {
            return if self.applied_event_digests.get(&envelope.sequence) == Some(&digest) {
                Ok(FrontendSnapshotApplyOutcome::Duplicate)
            } else {
                Err(FrontendSnapshotError::ConflictingDuplicate {
                    sequence: envelope.sequence,
                })
            };
        }
        if envelope.sequence > self.next_sequence {
            return Err(FrontendSnapshotError::SequenceGap {
                expected: self.next_sequence,
                actual: envelope.sequence,
            });
        }
        let start_new = self.active_turn.as_ref().is_none_or(|turn| {
            turn.turn_id != envelope.turn_id
                && !matches!(turn.status, FrontendTurnStatus::Active)
                && matches!(envelope.event, FrontendEvent::TurnStarted)
        });
        if start_new {
            self.active_turn = Some(FrontendTurnSnapshot::new(envelope.turn_id.clone()));
        }
        let turn = self
            .active_turn
            .get_or_insert_with(|| FrontendTurnSnapshot::new(envelope.turn_id.clone()));
        if turn.turn_id != envelope.turn_id {
            return Err(FrontendSnapshotError::TurnMismatch {
                expected: turn.turn_id.clone(),
                actual: envelope.turn_id.clone(),
            });
        }
        turn.apply(&envelope.event);
        self.applied_event_digests.insert(envelope.sequence, digest);
        self.next_sequence = self.next_sequence.saturating_add(1);
        Ok(FrontendSnapshotApplyOutcome::Applied)
    }
}

fn frontend_event_digest(envelope: &FrontendEventEnvelope) -> String {
    let encoded =
        serde_json::to_vec(envelope).expect("serializing a frontend event envelope cannot fail");
    hex::encode(Sha256::digest(encoded))
}

/// Current portable SDK session payload schema version.
pub const PERSISTED_SESSION_SCHEMA_VERSION: u32 = 1;

const fn persisted_session_schema_version() -> u32 {
    PERSISTED_SESSION_SCHEMA_VERSION
}

/// On-disk payload used by [`LocalSessionStore`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedSession {
    /// Portable payload schema version. Older unversioned payloads decode as version 1.
    #[serde(default = "persisted_session_schema_version")]
    pub schema_version: u32,
    /// Session ID associated with the transcript.
    pub session_id: SessionId,
    /// Caller-managed conversation transcript.
    pub messages: Vec<ModelMessage>,
    /// Explicit transcript-persisted memory records. Older payloads default to none.
    #[serde(default)]
    pub memories: Vec<MemoryItem>,
}

/// Persistence adapter for SDK-managed conversation sessions.
///
/// Adapters must serialize concurrent saves for one logical session, atomically replace a complete
/// payload (never expose a partial one), and make successful `save` data visible to later `load`
/// calls. Bcode does not impose a database, locking backend, or async runtime. Applications migrate
/// older/newer schema versions inside their adapter before returning a validated payload.
/// Corrupt, stale, conflicting, or otherwise unusable state should return a descriptive
/// [`BcodeError`] rather than silently discarding data.
pub trait SessionPersistenceAdapter: Send + Sync {
    /// Load a persisted session, or return `Ok(None)` when it does not exist.
    ///
    /// # Errors
    ///
    /// Returns an error when persisted state exists but cannot be read or safely decoded.
    fn load(&self) -> Result<Option<PersistedSession>>;

    /// Save the complete persisted session as one atomic replacement.
    ///
    /// Implementations must serialize concurrent writes for this logical session and must not
    /// return success until a subsequent `load` can observe the complete payload.
    ///
    /// # Errors
    ///
    /// Returns an error when the session cannot be encoded or durably stored by the adapter.
    fn save(&self, session: &PersistedSession) -> Result<()>;
}

fn validate_persisted_session(session: &PersistedSession) -> Result<()> {
    if session.schema_version != PERSISTED_SESSION_SCHEMA_VERSION {
        return Err(BcodeError::SessionState(format!(
            "unsupported SDK session schema version {}; current version is {}; migrate with the application adapter before opening",
            session.schema_version, PERSISTED_SESSION_SCHEMA_VERSION
        )));
    }
    if session.memories.iter().any(|memory| {
        memory.retention != MemoryRetention::SessionTranscript
            || !session.messages.contains(&memory.message)
    }) {
        return Err(BcodeError::SessionState(
            "persisted memory metadata is inconsistent with the visible transcript".to_string(),
        ));
    }
    Ok(())
}

/// Explicit local JSON session store for SDK-managed persistence.
///
/// This adapter uses same-directory temporary-file replacement. Callers must serialize concurrent
/// writers to the same path; the last completed save wins. It is a portable convenience adapter,
/// not a multi-process transactional database.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalSessionStore {
    path: PathBuf,
}

impl LocalSessionStore {
    /// Create a local session store at an explicit file path.
    #[must_use]
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    /// Return the configured store path.
    #[must_use]
    pub fn path(&self) -> &std::path::Path {
        &self.path
    }

    /// Load the session, returning `Ok(None)` when the file does not exist.
    ///
    /// # Errors
    ///
    /// Returns an error when the session file cannot be read, is stale/empty, or contains corrupt
    /// JSON that requires caller attention.
    pub fn load(&self) -> Result<Option<PersistedSession>> {
        let contents = match std::fs::read_to_string(&self.path) {
            Ok(contents) => contents,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(BcodeError::SessionPersistence(format!(
                    "failed to read session store {}: {error}",
                    display_from_current_dir(&self.path)
                )));
            }
        };
        if contents.trim().is_empty() {
            return Err(BcodeError::SessionState(format!(
                "session store {} is empty and requires repair or replacement",
                display_from_current_dir(&self.path)
            )));
        }
        let session: PersistedSession = serde_json::from_str(&contents).map_err(|error| {
            BcodeError::SessionState(format!(
                "session store {} is corrupt and requires repair or replacement: {error}",
                display_from_current_dir(&self.path)
            ))
        })?;
        validate_persisted_session(&session)?;
        Ok(Some(session))
    }

    /// Save the complete session payload atomically enough for local SDK use.
    ///
    /// # Errors
    ///
    /// Returns an error when the session has an unsupported schema version or memory records
    /// inconsistent with its transcript, cannot be encoded, or parent directories or files cannot
    /// be written.
    pub fn save(&self, session: &PersistedSession) -> Result<()> {
        validate_persisted_session(session)?;
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent).map_err(|error| {
                BcodeError::SessionPersistence(format!(
                    "failed to create session store directory {}: {error}",
                    display_from_current_dir(parent)
                ))
            })?;
        }
        let encoded = serde_json::to_string_pretty(session).map_err(|error| {
            BcodeError::SessionPersistence(format!("failed to encode session store JSON: {error}"))
        })?;
        let temporary_path = self.path.with_extension("tmp");
        std::fs::write(&temporary_path, encoded).map_err(|error| {
            BcodeError::SessionPersistence(format!(
                "failed to write temporary session store {}: {error}",
                display_from_current_dir(&temporary_path)
            ))
        })?;
        std::fs::rename(&temporary_path, &self.path).map_err(|error| {
            BcodeError::SessionPersistence(format!(
                "failed to replace session store {}: {error}",
                display_from_current_dir(&self.path)
            ))
        })
    }
}

impl SessionPersistenceAdapter for LocalSessionStore {
    fn load(&self) -> Result<Option<PersistedSession>> {
        Self::load(self)
    }

    fn save(&self, session: &PersistedSession) -> Result<()> {
        Self::save(self, session)
    }
}

/// In-memory SDK session state for continuing conversations without persistence.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InMemorySession {
    messages: Vec<ModelMessage>,
    persisted_memories: Vec<MemoryItem>,
}

impl InMemorySession {
    /// Create an empty in-memory session.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Create a session from caller-managed model messages.
    #[must_use]
    pub const fn from_messages(messages: Vec<ModelMessage>) -> Self {
        Self {
            messages,
            persisted_memories: Vec::new(),
        }
    }

    /// Restore a transcript and its explicit persisted memory records.
    #[must_use]
    pub const fn from_persisted(
        messages: Vec<ModelMessage>,
        persisted_memories: Vec<MemoryItem>,
    ) -> Self {
        Self {
            messages,
            persisted_memories,
        }
    }

    /// Return the current session transcript.
    #[must_use]
    pub fn messages(&self) -> &[ModelMessage] {
        &self.messages
    }

    /// Return explicit transcript-persisted memory records.
    #[must_use]
    pub fn persisted_memories(&self) -> &[MemoryItem] {
        &self.persisted_memories
    }

    /// Export the session transcript for caller-managed persistence.
    #[must_use]
    pub fn into_messages(self) -> Vec<ModelMessage> {
        self.messages
    }

    /// Add a message to the session transcript.
    pub fn push_message(&mut self, message: ModelMessage) {
        self.messages.push(message);
    }

    /// Add one explicit transcript-persisted memory record and its visible message.
    pub fn push_persisted_memory(&mut self, memory: MemoryItem) {
        self.messages.push(memory.message.clone());
        self.persisted_memories.push(memory);
    }

    /// Clear the in-memory transcript and explicit persisted-memory metadata.
    pub fn clear(&mut self) {
        self.messages.clear();
        self.persisted_memories.clear();
    }
}

/// Privacy classification for application-owned memory.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryPrivacy {
    /// Memory may be supplied under ordinary application policy.
    #[default]
    Public,
    /// Memory contains private application/user context.
    Private,
    /// Memory contains sensitive context requiring explicit policy opt-in.
    Sensitive,
}

/// Whether memory is ephemeral retrieval context or an explicit transcript entry.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryRetention {
    /// Use only for one model request; never mutate or persist the transcript.
    #[default]
    RequestOnly,
    /// Persist explicitly through [`AgentSession::remember`]; retrieval providers cannot silently
    /// request this retention.
    SessionTranscript,
}

/// Stable application-owned source identity for retrieved memory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryProvenance {
    /// Memory provider/index identity.
    pub provider_id: String,
    /// Stable source/document/record identity within that provider.
    pub source_id: String,
}

/// One typed memory item.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryItem {
    /// Stable item identity used in reports and diagnostics.
    pub id: String,
    /// Model context contributed by this item.
    pub message: ModelMessage,
    /// Provider-owned relevance score from zero (least) through 1,000 (most).
    pub relevance_millis: u16,
    /// Source provenance.
    pub provenance: MemoryProvenance,
    /// Privacy classification evaluated by [`MemoryPolicy`].
    #[serde(default)]
    pub privacy: MemoryPrivacy,
    /// Request-only retrieval or explicitly persisted transcript memory.
    #[serde(default)]
    pub retention: MemoryRetention,
}

/// Query passed to an application memory provider.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryRetrievalRequest {
    /// Current user query/prompt.
    pub query: String,
    /// Visible transcript before the current user query.
    pub transcript: Vec<ModelMessage>,
}

/// Application-extensible memory retrieval contract.
pub trait MemoryProvider: Send + Sync {
    /// Retrieve candidate memories. Bcode validates, ranks, filters, and bounds the result.
    ///
    /// # Errors
    ///
    /// Returns an error when retrieval fails. [`MemoryFailurePolicy`] determines whether the model
    /// request fails or continues without this provider's items.
    fn retrieve(&self, request: &MemoryRetrievalRequest) -> Result<Vec<MemoryItem>>;
}

/// Future returned by an application-owned memory ranking adapter.
pub type MemoryRankingFuture<'a> =
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<Option<Vec<String>>>> + Send + 'a>>;

/// Application-owned adapter to central optional judgement and plugin-owned ranking policy.
///
/// Implementations must resolve off/no-key/error, cancellation and timeouts through the central
/// application boundary, not a provider transport. Inputs are request-only and must not persist.
/// A missing or invalid permutation preserves ordinary relevance ranking.
pub trait MemoryContextRanker: Send + Sync {
    /// Rank original bounded candidates; `None` means advisory ranking is unavailable.
    ///
    /// # Errors
    ///
    /// An advisory failure is ignored by the SDK and preserves baseline memory incorporation.
    fn rank<'a>(
        &'a self,
        task: &'a str,
        candidates: &'a [bcode_session_models::JudgementContextCandidate],
        budget_bytes: usize,
    ) -> MemoryRankingFuture<'a>;
}

/// Daemon-backed adapter using the public application context-ranking boundary.
///
/// Central access owns configuration, credentials, cancellation and timeouts; SDK code never
/// constructs provider requests. Attach explicitly with [`AgentSession::with_memory_context_ranker`]
/// to grant a separate judgement-transfer privacy policy. Private/sensitive memory is not
/// transferred unless the caller explicitly grants that additional transfer.
///
/// With the `daemon-client` feature, attach it to a session that already has memory providers:
///
/// ```no_run
/// # #[cfg(feature = "daemon-client")]
/// # {
/// use bcode::{Agent, BcodeClient, DaemonMemoryContextRanker, MemoryPrivacy};
/// use std::sync::Arc;
///
/// // Use your existing caller-resolved client when targeting a particular state location.
/// let client = BcodeClient::default_endpoint();
/// let session = Agent::builder().build().session().with_memory_context_ranker(
///     Arc::new(DaemonMemoryContextRanker::new(client)),
///     MemoryPrivacy::Public, // Separate consent; does not change chat memory admission.
/// );
/// # let _ = session;
/// # }
/// ```
///
/// Ranking is awaited before the conversational runtime starts. Dropping the SDK send future
/// drops this local wait; this adapter does not propagate a remote cancellation request or prove
/// remote judgement has stopped. Central application access remains responsible for its timeout
/// and cancellation policy.
#[cfg(feature = "daemon-client")]
pub struct DaemonMemoryContextRanker {
    client: BcodeClient,
}

#[cfg(feature = "daemon-client")]
impl DaemonMemoryContextRanker {
    /// Use a caller-resolved client, preserving its artifact and state-location identity.
    #[must_use]
    pub const fn new(client: BcodeClient) -> Self {
        Self { client }
    }
}

#[cfg(feature = "daemon-client")]
impl MemoryContextRanker for DaemonMemoryContextRanker {
    fn rank<'a>(
        &'a self,
        task: &'a str,
        candidates: &'a [bcode_session_models::JudgementContextCandidate],
        _budget_bytes: usize,
    ) -> MemoryRankingFuture<'a> {
        Box::pin(async move {
            // Advisory transport failure is not a conversational model failure.
            Ok(self
                .client
                .rank_optional_context(task, candidates)
                .await
                .ok()
                .flatten())
        })
    }
}

/// Behavior when one memory provider fails or returns invalid items.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum MemoryFailurePolicy {
    /// Fail the model request before provider invocation.
    #[default]
    FailTurn,
    /// Record the failure and continue without the failed provider or invalid item.
    ContinueWithoutMemory,
}

/// Bounds and privacy policy for retrieved memory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryPolicy {
    /// Maximum accepted items across all providers.
    pub max_items: usize,
    /// Maximum serialized bytes for one item message.
    pub max_item_bytes: usize,
    /// Maximum serialized bytes across accepted item messages.
    pub max_total_bytes: usize,
    /// Most sensitive privacy class admitted to model context. A more sensitive item is invalid
    /// and handled according to `failure_policy`.
    pub max_privacy: MemoryPrivacy,
    /// Failure behavior for retrieval and validation.
    pub failure_policy: MemoryFailurePolicy,
}

impl Default for MemoryPolicy {
    fn default() -> Self {
        Self {
            max_items: 16,
            max_item_bytes: 32 * 1024,
            max_total_bytes: 128 * 1024,
            max_privacy: MemoryPrivacy::Private,
            failure_policy: MemoryFailurePolicy::FailTurn,
        }
    }
}

/// Accepted memory evidence for one request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetrievedMemoryEvidence {
    /// Stable memory item identity.
    pub id: String,
    /// Source provenance.
    pub provenance: MemoryProvenance,
    /// Relevance used for ranking.
    pub relevance_millis: u16,
    /// Serialized message size admitted to context.
    pub byte_len: usize,
}

/// Report for the latest successful memory assembly.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MemoryRetrievalReport {
    /// Accepted items in admission order: by relevance, unless a context ranker reordered them.
    pub accepted: Vec<RetrievedMemoryEvidence>,
    /// Stable non-secret failure/filter diagnostics.
    pub diagnostics: Vec<String>,
    /// Total serialized bytes accepted.
    pub accepted_bytes: usize,
}

/// Application-owned request-context extension for SDK sessions.
///
/// Providers can return summaries, profile context, or application state as normal model messages
/// for the next turn. Returned messages are request context only: they are not appended to or
/// persisted with the visible session transcript. New memory integrations that need relevance,
/// provenance, privacy, bounds, and diagnostics should implement [`MemoryProvider`].
pub trait SessionContextProvider: Send + Sync {
    /// Return context messages for the next turn.
    ///
    /// # Errors
    ///
    /// Returns an error when context retrieval or construction fails.
    fn context_messages(&self, session: &InMemorySession) -> Result<Vec<ModelMessage>>;
}

/// Stateful agent wrapper that keeps conversation history in memory.
#[derive(Clone)]
pub struct AgentSession {
    agent: Agent,
    session: InMemorySession,
    persistence: Option<Arc<dyn SessionPersistenceAdapter>>,
    context_providers: Vec<Arc<dyn SessionContextProvider>>,
    #[cfg(feature = "daemon-client")]
    history_providers: Vec<DaemonHistoryContextProvider>,
    memory_providers: Vec<Arc<dyn MemoryProvider>>,
    memory_policy: MemoryPolicy,
    memory_report: MemoryRetrievalReport,
    memory_ranker: Option<Arc<dyn MemoryContextRanker>>,
    memory_judgement_privacy: MemoryPrivacy,
}

impl fmt::Debug for AgentSession {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut debug = formatter.debug_struct("AgentSession");
        #[cfg(feature = "daemon-client")]
        debug.field("history_providers", &self.history_providers.len());
        debug
            .field("agent", &self.agent)
            .field("session", &self.session)
            .field("persistence", &self.persistence.is_some())
            .field("context_providers", &self.context_providers.len())
            .field("memory_providers", &self.memory_providers.len())
            .field("memory_ranker", &self.memory_ranker.is_some())
            .field("memory_judgement_privacy", &self.memory_judgement_privacy)
            .field("memory_policy", &self.memory_policy)
            .field("memory_report", &self.memory_report)
            .finish()
    }
}

impl AgentSession {
    /// Create a stateful wrapper around an agent and in-memory session.
    #[must_use]
    pub const fn new(agent: Agent, session: InMemorySession) -> Self {
        Self {
            agent,
            session,
            persistence: None,
            context_providers: Vec::new(),
            #[cfg(feature = "daemon-client")]
            history_providers: Vec::new(),
            memory_providers: Vec::new(),
            memory_policy: MemoryPolicy {
                max_items: 16,
                max_item_bytes: 32 * 1024,
                max_total_bytes: 128 * 1024,
                max_privacy: MemoryPrivacy::Private,
                failure_policy: MemoryFailurePolicy::FailTurn,
            },
            memory_ranker: None,
            memory_judgement_privacy: MemoryPrivacy::Public,
            memory_report: MemoryRetrievalReport {
                accepted: Vec::new(),
                diagnostics: Vec::new(),
                accepted_bytes: 0,
            },
        }
    }

    /// Attach an application-owned context/memory provider.
    #[must_use]
    pub fn with_context_provider<P>(mut self, provider: P) -> Self
    where
        P: SessionContextProvider + 'static,
    {
        self.context_providers.push(Arc::new(provider));
        self
    }

    /// Attach a shared application-owned context/memory provider.
    #[must_use]
    pub fn with_shared_context_provider(
        mut self,
        provider: Arc<dyn SessionContextProvider>,
    ) -> Self {
        self.context_providers.push(provider);
        self
    }

    /// Attach explicitly scoped indexed-history retrieval for normal SDK requests.
    ///
    /// Retain a clone of the provider to inspect bounded search coverage/failure reports.
    /// This does not hydrate hits, persist retrieved context, or broaden caller search scope.
    #[cfg(feature = "daemon-client")]
    #[must_use]
    pub fn with_history_context_provider(mut self, provider: DaemonHistoryContextProvider) -> Self {
        self.history_providers.push(provider);
        self
    }

    /// Attach an application-owned typed memory provider.
    #[must_use]
    pub fn with_memory_provider<P>(mut self, provider: P) -> Self
    where
        P: MemoryProvider + 'static,
    {
        self.memory_providers.push(Arc::new(provider));
        self
    }

    /// Attach a shared typed memory provider.
    #[must_use]
    pub fn with_shared_memory_provider(mut self, provider: Arc<dyn MemoryProvider>) -> Self {
        self.memory_providers.push(provider);
        self
    }

    /// Configure retrieval bounds, privacy, and failure behavior.
    #[must_use]
    pub const fn with_memory_policy(mut self, policy: MemoryPolicy) -> Self {
        self.memory_policy = policy;
        self
    }

    /// Opt into request-only judgement transfer for optional retrieved memory.
    ///
    /// `max_transfer_privacy` is separate from conversational memory admission. Only whole,
    /// bounded text messages at or below this privacy class may reach the adapter. Ineligible
    /// memories keep their baseline slots; explicit context and transcript are never ranked.
    #[must_use]
    pub fn with_memory_context_ranker(
        mut self,
        ranker: Arc<dyn MemoryContextRanker>,
        max_transfer_privacy: MemoryPrivacy,
    ) -> Self {
        self.memory_ranker = Some(ranker);
        self.memory_judgement_privacy = max_transfer_privacy;
        self
    }

    /// Return the latest memory retrieval/filtering report.
    ///
    /// A request that fails during memory retrieval leaves the previous report in place.
    #[must_use]
    pub const fn memory_report(&self) -> &MemoryRetrievalReport {
        &self.memory_report
    }

    /// Explicitly append transcript-persisted memory.
    ///
    /// Unlike retrieval, this mutates the visible transcript and immediately saves through a
    /// configured persistence adapter. Request-only items are rejected to prevent accidental
    /// retention.
    ///
    /// # Errors
    ///
    /// Returns an error for request-only retention, invalid metadata/relevance, oversized messages,
    /// disallowed privacy, or persistence failure.
    pub fn remember(&mut self, memory: MemoryItem) -> Result<()> {
        validate_memory_item(&memory, &self.memory_policy, true)?;
        if let Some(persistence) = &self.persistence {
            let mut messages = self.session.messages.clone();
            messages.push(memory.message.clone());
            let mut memories = self.session.persisted_memories.clone();
            memories.push(memory.clone());
            persistence.save(&PersistedSession {
                schema_version: PERSISTED_SESSION_SCHEMA_VERSION,
                session_id: self.agent.session_id,
                messages,
                memories,
            })?;
        }
        self.session.push_persisted_memory(memory);
        Ok(())
    }

    /// Attach a persistence adapter and save after successful turns.
    ///
    /// State that the adapter already holds is not loaded, and the next save replaces it. Use
    /// [`Agent::session_with_persistence`] to resume it.
    #[must_use]
    pub fn with_persistence(mut self, persistence: Arc<dyn SessionPersistenceAdapter>) -> Self {
        self.persistence = Some(persistence);
        self
    }

    /// Attach an explicit local session store and save after successful turns.
    ///
    /// A session already in the store is not loaded, and the next save replaces it. Use
    /// [`Agent::session_with_store`] to resume it.
    #[must_use]
    pub fn with_store(self, store: LocalSessionStore) -> Self {
        self.with_persistence(Arc::new(store))
    }

    /// Return the wrapped agent.
    #[must_use]
    pub const fn agent(&self) -> &Agent {
        &self.agent
    }

    /// Return the in-memory session state.
    #[must_use]
    pub const fn session(&self) -> &InMemorySession {
        &self.session
    }

    /// Build a renderer-neutral serializable snapshot of visible session state.
    #[must_use]
    pub fn frontend_snapshot(&self) -> FrontendSessionSnapshot {
        FrontendSessionSnapshot::new(self.agent.session_id, self.session.messages())
    }

    /// Return the configured persistence adapter, when persistence was explicitly enabled.
    #[must_use]
    pub fn persistence(&self) -> Option<&dyn SessionPersistenceAdapter> {
        self.persistence.as_deref()
    }

    /// Return the session payload that can be saved by caller-managed persistence.
    #[must_use]
    pub fn persisted_session(&self) -> PersistedSession {
        PersistedSession {
            schema_version: PERSISTED_SESSION_SCHEMA_VERSION,
            session_id: self.agent.session_id,
            messages: self.session.messages.clone(),
            memories: self.session.persisted_memories.clone(),
        }
    }

    /// Save to the configured persistence adapter.
    ///
    /// # Errors
    ///
    /// Returns an error when this session has no configured adapter or when saving fails.
    pub fn save(&self) -> Result<()> {
        let persistence = self.persistence.as_ref().ok_or_else(|| {
            BcodeError::SessionPersistence(
                "session persistence is not configured for this session".to_string(),
            )
        })?;
        persistence.save(&self.persisted_session())
    }

    /// Export the in-memory session transcript for caller-managed persistence.
    #[must_use]
    pub fn into_messages(self) -> Vec<ModelMessage> {
        self.session.into_messages()
    }

    /// Append a caller-managed message to the session transcript.
    pub fn append_message(&mut self, message: ModelMessage) {
        self.session.push_message(message);
    }

    /// Create an in-memory branch of this session without copying the configured persistence store.
    ///
    /// Only the agent and session state are copied. Context, history, and memory providers, the
    /// memory policy and ranker, and the memory report are reset to their defaults.
    #[must_use]
    pub fn branch(&self) -> Self {
        Self::new(self.agent.clone(), self.session.clone())
    }

    /// Alias for [`Self::branch`].
    #[must_use]
    pub fn fork(&self) -> Self {
        self.branch()
    }

    fn commit_messages(&mut self, messages: Vec<ModelMessage>) -> Result<()> {
        if let Some(persistence) = &self.persistence {
            persistence.save(&PersistedSession {
                schema_version: PERSISTED_SESSION_SCHEMA_VERSION,
                session_id: self.agent.session_id,
                messages: messages.clone(),
                memories: self.session.persisted_memories.clone(),
            })?;
        }
        self.session.messages = messages;
        Ok(())
    }

    async fn request_messages(
        &mut self,
        transcript: &[ModelMessage],
        query: &str,
    ) -> Result<Vec<ModelMessage>> {
        let mut messages = Vec::new();
        for provider in &self.context_providers {
            messages.extend(provider.context_messages(&self.session)?);
        }
        #[cfg(feature = "daemon-client")]
        for provider in &self.history_providers {
            messages.extend(provider.context_messages(query).await);
        }
        let (memory, report) = retrieve_memory(
            &self.memory_providers,
            &self.memory_policy,
            self.memory_ranker.as_deref(),
            self.memory_judgement_privacy,
            &MemoryRetrievalRequest {
                query: query.to_string(),
                transcript: transcript.to_vec(),
            },
        )
        .await?;
        self.memory_report = report;
        messages.extend(memory.into_iter().map(|item| item.message));
        messages.extend_from_slice(transcript);
        Ok(messages)
    }

    /// Regenerate the response to the last user message.
    ///
    /// The previous assistant continuation after the last user message is removed, the last user
    /// message is kept, and the regenerated assistant message is appended.
    ///
    /// # Errors
    ///
    /// Returns an error when there is no prior user message, the last user message has no text
    /// block, provider invocation fails, the runtime is cancelled, or persistence fails.
    pub async fn regenerate_last_with_provider<P>(
        &mut self,
        provider: &mut P,
    ) -> Result<GenerateTextResponse>
    where
        P: ModelProviderInvoker,
    {
        let Some(user_index) = self
            .session
            .messages
            .iter()
            .rposition(|message| message.role == MessageRole::User)
        else {
            return Err(BcodeError::SessionState(
                "cannot regenerate a session without a prior user message".to_string(),
            ));
        };
        let user_message = self.session.messages[user_index].clone();
        let prompt = text_from_message(&user_message).ok_or_else(|| {
            BcodeError::SessionState(
                "cannot regenerate because the last user message has no text block".to_string(),
            )
        })?;
        let transcript = self.session.messages[..user_index].to_vec();
        let prior_messages = self.request_messages(&transcript, &prompt).await?;
        let session_span = tracing::info_span!(
            target: "bcode::sdk",
            "bcode.session_turn",
            session_id = %self.agent.session_id,
            provider_id = self.agent.provider_plugin_id.as_deref().unwrap_or(""),
            model_id = %self.agent.model_id,
            operation = "regenerate",
        );
        let response = Box::pin(
            self.agent
                .generate_text_with_provider_and_history(provider, prompt, prior_messages)
                .instrument(session_span),
        )
        .await?;
        let mut updated = self.session.messages[..user_index].to_vec();
        updated.push(user_message);
        updated.extend(transcript_messages_from_response(&response));
        self.commit_messages(updated)?;
        Ok(response)
    }

    /// Send a user message through the agent's configured provider and append the
    /// user/assistant exchange to this chat session.
    ///
    /// Like [`Agent::generate_text`], this uses the agent's provider factory, otherwise its
    /// embedded plugin provider. Attach an invocation event sink to the agent to observe the
    /// turn's events while it runs.
    ///
    /// # Errors
    ///
    /// Returns an error when no provider is configured, or when context retrieval, provider
    /// invocation, cancellation, or persistence fails.
    pub async fn generate_text(
        &mut self,
        prompt: impl Into<String>,
    ) -> Result<GenerateTextResponse> {
        let mut provider = self.agent.configured_provider()?;
        self.generate_text_with_provider(&mut provider, prompt)
            .await
    }

    /// Send a user message and append the user/assistant exchange to this chat session.
    ///
    /// This is the frontend-oriented alias for [`Self::generate_text_with_provider`].
    ///
    /// # Errors
    ///
    /// Returns an error when context retrieval, provider invocation, cancellation, or persistence
    /// fails.
    pub async fn send<P>(
        &mut self,
        provider: &mut P,
        message: impl Into<String>,
    ) -> Result<GenerateTextResponse>
    where
        P: ModelProviderInvoker,
    {
        self.generate_text_with_provider(provider, message).await
    }

    /// Generate text and append user/assistant messages to the in-memory transcript.
    ///
    /// # Errors
    ///
    /// Returns an error when context or memory retrieval fails, provider invocation fails, the
    /// runtime is cancelled, the provider reports an error, or persistence fails.
    pub async fn generate_text_with_provider<P>(
        &mut self,
        provider: &mut P,
        prompt: impl Into<String>,
    ) -> Result<GenerateTextResponse>
    where
        P: ModelProviderInvoker,
    {
        let prompt = prompt.into();
        let transcript = self.session.messages.clone();
        let messages = self.request_messages(&transcript, &prompt).await?;
        let session_span = tracing::info_span!(
            target: "bcode::sdk",
            "bcode.session_turn",
            session_id = %self.agent.session_id,
            provider_id = self.agent.provider_plugin_id.as_deref().unwrap_or(""),
            model_id = %self.agent.model_id,
            operation = "generate",
        );
        let response = Box::pin(
            self.agent
                .generate_text_with_provider_and_history(provider, prompt.clone(), messages)
                .instrument(session_span),
        )
        .await?;
        let mut updated = self.session.messages.clone();
        updated.push(user_message(prompt));
        updated.extend(transcript_messages_from_response(&response));
        self.commit_messages(updated)?;
        Ok(response)
    }
}

fn validate_memory_item(
    item: &MemoryItem,
    policy: &MemoryPolicy,
    require_persisted: bool,
) -> Result<usize> {
    let code = memory_item_validation_code(item, policy, require_persisted);
    if let Some(code) = code {
        return Err(BcodeError::MemoryValidation { code });
    }
    let bytes = serde_json::to_vec(&item.message)
        .map(|encoded| encoded.len())
        .map_err(|_| BcodeError::MemoryValidation {
            code: "message_serialization_failed",
        })?;
    if bytes > policy.max_item_bytes || bytes > policy.max_total_bytes {
        return Err(BcodeError::MemoryValidation {
            code: "item_too_large",
        });
    }
    Ok(bytes)
}

fn memory_item_validation_code(
    item: &MemoryItem,
    policy: &MemoryPolicy,
    require_persisted: bool,
) -> Option<&'static str> {
    if item.id.trim().is_empty() {
        return Some("empty_item_id");
    }
    if item.provenance.provider_id.trim().is_empty() {
        return Some("empty_provider_id");
    }
    if item.provenance.source_id.trim().is_empty() {
        return Some("empty_source_id");
    }
    if item.relevance_millis > 1_000 {
        return Some("relevance_out_of_range");
    }
    if item.message.content.is_empty() {
        return Some("empty_message");
    }
    if require_persisted && item.retention != MemoryRetention::SessionTranscript {
        return Some("request_only_cannot_be_persisted");
    }
    if !require_persisted && item.retention != MemoryRetention::RequestOnly {
        return Some("provider_cannot_persist_memory");
    }
    if item.privacy > policy.max_privacy {
        return Some("privacy_not_allowed");
    }
    None
}

type MemoryCandidate = (usize, usize, MemoryItem, usize);

fn eligible_memory_candidates(
    candidates: &[MemoryCandidate],
    transfer_privacy: MemoryPrivacy,
) -> Vec<(usize, bcode_session_models::JudgementContextCandidate)> {
    candidates
        .iter()
        .enumerate()
        .filter_map(|(slot, (_, _, item, _))| {
            if item.privacy > transfer_privacy {
                return None;
            }
            let [ModelContentBlock::Text { text }] = item.message.content.as_slice() else {
                return None;
            };
            let candidate = bcode_session_models::JudgementContextCandidate {
                id: format!("memory-{slot}"),
                source: bcode_session_models::JudgementContextSource::Memory,
                provenance: serde_json::to_string(&(&item.provenance, &item.id)).ok()?,
                snippet: text.clone(),
                protected: false,
            };
            candidate.is_valid().then_some((slot, candidate))
        })
        .take(33)
        .collect::<Vec<_>>()
}

async fn rank_memory_candidates(
    candidates: &mut [MemoryCandidate],
    policy: &MemoryPolicy,
    ranker: Option<&dyn MemoryContextRanker>,
    transfer_privacy: MemoryPrivacy,
    request: &MemoryRetrievalRequest,
) {
    // Only optional incorporation pressure warrants judgement. Never transfer transcript,
    // multimodal payloads, or memory beyond the separately granted transfer privacy.
    if let Some(ranker) = ranker
        && request.query.len() <= 8192
        && (candidates.len() > policy.max_items
            || candidates.iter().fold(0usize, |total, (_, _, _, bytes)| {
                total.saturating_add(*bytes)
            }) > policy.max_total_bytes)
    {
        let eligible = eligible_memory_candidates(candidates, transfer_privacy);
        if (2..=32).contains(&eligible.len()) {
            let inputs = eligible
                .iter()
                .map(|(_, candidate)| candidate.clone())
                .collect::<Vec<_>>();
            if let Ok(Some(order)) = ranker
                .rank(&request.query, &inputs, policy.max_total_bytes)
                .await
            {
                let unique = order.iter().collect::<std::collections::BTreeSet<_>>();
                if order.len() == inputs.len()
                    && unique.len() == inputs.len()
                    && inputs
                        .iter()
                        .all(|candidate| unique.contains(&candidate.id))
                {
                    // Reorder only eligible slots: non-transferred memory retains its exact slot.
                    let originals = eligible
                        .iter()
                        .map(|(slot, _)| candidates[*slot].clone())
                        .collect::<Vec<_>>();
                    for ((slot, _), id) in eligible.iter().zip(order) {
                        if let Some(index) = inputs.iter().position(|candidate| candidate.id == id)
                        {
                            candidates[*slot] = originals[index].clone();
                        }
                    }
                }
            }
        }
    }
}

async fn retrieve_memory(
    providers: &[Arc<dyn MemoryProvider>],
    policy: &MemoryPolicy,
    ranker: Option<&dyn MemoryContextRanker>,
    transfer_privacy: MemoryPrivacy,
    request: &MemoryRetrievalRequest,
) -> Result<(Vec<MemoryItem>, MemoryRetrievalReport)> {
    let mut report = MemoryRetrievalReport::default();
    let mut candidates = Vec::new();
    let mut identities = std::collections::BTreeSet::new();
    for (provider_index, provider) in providers.iter().enumerate() {
        let items = match provider.retrieve(request) {
            Ok(items) => items,
            Err(_) if policy.failure_policy == MemoryFailurePolicy::ContinueWithoutMemory => {
                report
                    .diagnostics
                    .push(format!("provider:{provider_index}:retrieval_failed"));
                continue;
            }
            Err(_) => {
                return Err(BcodeError::Memory {
                    provider_index,
                    code: "retrieval_failed",
                });
            }
        };
        for (item_index, item) in items.into_iter().enumerate() {
            let identity = (item.provenance.provider_id.clone(), item.id.clone());
            let validation_code = memory_item_validation_code(&item, policy, false)
                .or_else(|| (!identities.insert(identity)).then_some("duplicate_item_identity"));
            let bytes = serde_json::to_vec(&item.message)
                .map(|encoded| encoded.len())
                .ok();
            let validation_code = validation_code
                .or_else(|| bytes.is_none().then_some("message_serialization_failed"))
                .or_else(|| {
                    bytes
                        .is_some_and(|bytes| bytes > policy.max_item_bytes)
                        .then_some("item_too_large")
                });
            if let Some(code) = validation_code {
                if policy.failure_policy == MemoryFailurePolicy::FailTurn {
                    return Err(BcodeError::Memory {
                        provider_index,
                        code,
                    });
                }
                report.diagnostics.push(format!(
                    "provider:{provider_index}:item:{item_index}:{code}"
                ));
                continue;
            }
            candidates.push((provider_index, item_index, item, bytes.unwrap_or_default()));
        }
    }
    candidates.sort_by(
        |(left_provider, left_item, left, _), (right_provider, right_item, right, _)| {
            right
                .relevance_millis
                .cmp(&left.relevance_millis)
                .then_with(|| left_provider.cmp(right_provider))
                .then_with(|| left_item.cmp(right_item))
        },
    );
    rank_memory_candidates(&mut candidates, policy, ranker, transfer_privacy, request).await;
    let mut accepted = Vec::new();
    for (_, _, item, bytes) in candidates {
        if accepted.len() >= policy.max_items {
            report.diagnostics.push("limit:max_items".to_string());
            break;
        }
        if report.accepted_bytes.saturating_add(bytes) > policy.max_total_bytes {
            report
                .diagnostics
                .push(format!("item:{}:total_size_limit", item.id));
            continue;
        }
        report.accepted_bytes = report.accepted_bytes.saturating_add(bytes);
        report.accepted.push(RetrievedMemoryEvidence {
            id: item.id.clone(),
            provenance: item.provenance.clone(),
            relevance_millis: item.relevance_millis,
            byte_len: bytes,
        });
        accepted.push(item);
    }
    Ok((accepted, report))
}

/// Configured agent facade for text generation, tools, streaming, hooks, and sessions.
///
/// An agent and its clones run one generation or stream at a time: starting another cancels the
/// one in progress.
#[derive(Clone)]
pub struct Agent {
    runtime: AgentRuntime,
    name: Option<String>,
    profile_id: String,
    session_id: SessionId,
    cwd: Option<PathBuf>,
    tool_artifact_root: Option<PathBuf>,
    provider_plugin_id: Option<String>,
    model_id: String,
    selection_provenance: Box<ModelSelectionProvenance>,
    registration_source: Option<ProviderRegistrationSource>,
    model_metadata_source: Option<ModelMetadataSource>,
    model_pricing: Option<ModelPricingInfo>,
    structured_output_execution: bcode_model::CapabilityExecution,
    structured_output_support: Option<NegotiatedFeatureSupport>,
    provider_context: ProviderRequestContext,
    system_prompt: Option<String>,
    parameters: ModelParameters,
    metadata: BTreeMap<String, String>,
    timeout: Duration,
    max_tool_rounds: u32,
    max_repeated_tool_batches: u32,
    stop_condition: Option<AgentLoopStopPredicate>,
    execution_options: ToolExecutionOptions,
    tool_choice: ToolChoice,
    parallel_tool_capabilities: bcode_model::ParallelToolCallCapabilities,
    tool_failure_policy: ToolFailurePolicy,
    invocation_capabilities: InvocationCapabilities,
    invocation_event_sink: Arc<dyn TurnEventSink>,
    authorization_coordinator: Option<Arc<dyn ToolAuthorizationCoordinator>>,
    tool_invoker: Option<Arc<dyn ToolInvoker>>,
    provider_factory: Option<ProviderFactory>,
    provider_round_planner: Arc<dyn ProviderRoundPlanner>,
    cache_routing_identity: Option<String>,
    tool_catalog: UnifiedToolCatalog,
    inline_tool_handlers: BTreeMap<String, InlineToolHandler>,
    inline_tool_policy_preparations: BTreeMap<String, InlineToolPolicyPreparation>,
    hooks: AgentHooks,
    middleware: ModelMiddlewareStack,
    response_cache: Option<Arc<dyn ModelResponseCache>>,
    policy_config: AgentConfig,
    tool_restriction: Option<BTreeSet<String>>,
    read_only_tools: bool,
    permission_policy: Arc<dyn PermissionPolicy>,
    #[cfg(feature = "embedded-plugins")]
    provider: Option<PluginModelProviderInvoker>,
    #[cfg(feature = "embedded-plugins")]
    plugins: Option<bcode_plugin::PluginRuntimeHost>,
}

impl fmt::Debug for Agent {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut debug = formatter.debug_struct("Agent");
        debug
            .field("runtime", &self.runtime)
            .field("name", &self.name)
            .field("profile_id", &self.profile_id)
            .field("session_id", &self.session_id)
            .field("cwd", &self.cwd)
            .field("tool_artifact_root", &self.tool_artifact_root)
            .field("provider_plugin_id", &self.provider_plugin_id)
            .field("model_id", &self.model_id)
            .field("selection_provenance", &self.selection_provenance)
            .field("registration_source", &self.registration_source)
            .field("model_metadata_source", &self.model_metadata_source)
            .field("model_pricing", &self.model_pricing)
            .field(
                "structured_output_execution",
                &self.structured_output_execution,
            )
            .field("structured_output_support", &self.structured_output_support)
            .field("provider_context", &self.provider_context)
            .field("system_prompt", &self.system_prompt)
            .field("parameters", &self.parameters)
            .field("metadata", &self.metadata)
            .field("timeout", &self.timeout)
            .field("max_tool_rounds", &self.max_tool_rounds)
            .field("max_repeated_tool_batches", &self.max_repeated_tool_batches)
            .field("stop_condition", &self.stop_condition.is_some())
            .field("execution_options", &self.execution_options)
            .field("tool_choice", &self.tool_choice)
            .field(
                "parallel_tool_capabilities",
                &self.parallel_tool_capabilities,
            )
            .field("tool_failure_policy", &self.tool_failure_policy)
            .field("invocation_capabilities", &self.invocation_capabilities)
            .field("invocation_event_sink", &"<sink>")
            .field(
                "authorization_coordinator",
                &self.authorization_coordinator.is_some(),
            )
            .field("tool_invoker", &self.tool_invoker.is_some())
            .field("provider_factory", &self.provider_factory.is_some())
            .field("provider_round_planner", &"<planner>")
            .field("cache_routing_identity", &self.cache_routing_identity)
            .field("tool_catalog", &self.tool_catalog)
            .field(
                "inline_tool_handlers",
                &self.inline_tool_handlers.keys().collect::<Vec<_>>(),
            )
            .field(
                "inline_tool_policy_preparations",
                &self
                    .inline_tool_policy_preparations
                    .keys()
                    .collect::<Vec<_>>(),
            )
            .field("hooks", &self.hooks)
            .field("middleware", &self.middleware)
            .field("response_cache", &self.response_cache.is_some())
            .field("policy_config", &self.policy_config)
            .field("tool_restriction", &self.tool_restriction)
            .field("read_only_tools", &self.read_only_tools)
            .field("permission_policy", &"<policy>");
        #[cfg(feature = "embedded-plugins")]
        debug
            .field("provider", &self.provider)
            .field("plugins", &self.plugins.is_some());
        debug.finish()
    }
}

impl Agent {
    /// Replace the nonblocking runtime event sink for subsequent turns.
    ///
    /// This also removes persistence and observability adapters configured on the builder.
    #[must_use]
    pub fn with_invocation_event_sink(mut self, sink: Arc<dyn TurnEventSink>) -> Self {
        self.invocation_event_sink = sink;
        self
    }

    /// Start building an agent.
    #[must_use]
    pub fn builder() -> AgentBuilder {
        AgentBuilder::default()
    }

    /// Generate text using the agent's configured provider (its provider factory, otherwise the
    /// embedded plugin provider).
    ///
    /// # Errors
    ///
    /// Returns an error when no provider is configured, provider invocation fails, the runtime is
    /// cancelled, or the provider reports an error.
    pub async fn generate_text(&self, prompt: impl Into<String>) -> Result<GenerateTextResponse> {
        let mut provider = self.configured_provider()?;
        self.generate_text_with_provider(&mut provider, prompt)
            .await
    }

    /// Acquire the provider this agent uses when the caller supplies none: the provider factory
    /// when configured, otherwise the embedded plugin provider.
    #[cfg(feature = "embedded-plugins")]
    fn configured_provider(&self) -> Result<Box<dyn ModelProviderInvoker>> {
        self.provider_factory.as_ref().map_or_else(
            || {
                self.provider
                    .clone()
                    .map(|provider| Box::new(provider) as Box<dyn ModelProviderInvoker>)
                    .ok_or(BcodeError::MissingProvider)
            },
            |factory| Ok(factory()),
        )
    }

    /// Acquire the provider this agent uses when the caller supplies none: the provider factory.
    #[cfg(not(feature = "embedded-plugins"))]
    fn configured_provider(&self) -> Result<Box<dyn ModelProviderInvoker>> {
        self.provider_factory
            .as_ref()
            .map(|factory| factory())
            .ok_or(BcodeError::MissingProvider)
    }

    /// Run one complete provider/tool turn with a caller-supplied provider.
    ///
    /// Provider-native tool-call batches are automatically authorized, scheduled once, executed,
    /// and returned to the provider in provider order until the provider finishes normally.
    ///
    /// # Errors
    ///
    /// Returns an error when provider invocation, tool orchestration, cancellation, or timeout
    /// handling fails.
    pub async fn run<P>(
        &self,
        provider: &mut P,
        prompt: impl Into<String>,
    ) -> Result<GenerateTextResponse>
    where
        P: ModelProviderInvoker,
    {
        self.generate_text_with_provider(provider, prompt).await
    }

    /// Generate text using a caller-supplied provider invoker.
    ///
    /// # Cancellation safety
    ///
    /// Dropping this future while the provider is active requests cancellation of its turn, but does
    /// not wait for provider cleanup. To wait for it, use
    /// [`Self::generate_text_with_provider_and_cancellation`], cancel its token, and continue
    /// awaiting its terminal result instead of dropping the future.
    ///
    /// # Errors
    ///
    /// Returns an error when provider invocation fails, the runtime is cancelled, or the provider
    /// reports an error.
    pub async fn generate_text_with_provider<P>(
        &self,
        provider: &mut P,
        prompt: impl Into<String>,
    ) -> Result<GenerateTextResponse>
    where
        P: ModelProviderInvoker,
    {
        self.generate_text_with_provider_with_structured_output(provider, prompt, None)
            .await
    }

    /// Generate text using a caller-supplied provider invoker and prior conversation messages.
    ///
    /// This has the same future-drop limitation as [`Self::generate_text_with_provider`].
    ///
    /// # Errors
    ///
    /// Returns an error when provider invocation fails, the runtime is cancelled, or the provider
    /// reports an error.
    pub async fn generate_text_with_provider_and_messages<P>(
        &self,
        provider: &mut P,
        prompt: impl Into<String>,
        messages: Vec<ModelMessage>,
    ) -> Result<GenerateTextResponse>
    where
        P: ModelProviderInvoker,
    {
        self.generate_text_with_provider_and_history(provider, prompt, messages)
            .await
    }

    /// Generate text using a caller-supplied provider invoker and cancellation token.
    ///
    /// # Cancellation safety
    ///
    /// Cancel the supplied token and continue awaiting the terminal result to give the provider a
    /// bounded time for cleanup. Dropping this future while the provider is active requests
    /// cancellation without waiting. Cache reservation cleanup is separate and does not establish
    /// provider cleanup. Independently spawned provider work remains the provider's responsibility.
    ///
    /// # Errors
    ///
    /// Returns an error when provider invocation fails, cancellation is requested, the turn times
    /// out, or the provider reports an error.
    pub async fn generate_text_with_provider_and_cancellation<P>(
        &self,
        provider: &mut P,
        prompt: impl Into<String>,
        cancellation: CancellationToken,
    ) -> Result<GenerateTextResponse>
    where
        P: ModelProviderInvoker,
    {
        self.generate_text_with_provider_with_options(
            provider,
            prompt,
            None,
            Vec::new(),
            cancellation,
        )
        .await
    }

    async fn generate_text_with_provider_and_history<P>(
        &self,
        provider: &mut P,
        prompt: impl Into<String>,
        messages: Vec<ModelMessage>,
    ) -> Result<GenerateTextResponse>
    where
        P: ModelProviderInvoker,
    {
        self.generate_text_with_provider_with_options(
            provider,
            prompt,
            None,
            messages,
            CancellationToken::new(),
        )
        .await
    }

    /// Generate and deserialize a structured object using the agent's configured provider (its
    /// provider factory, otherwise the embedded plugin provider).
    ///
    /// # Errors
    ///
    /// Returns an error when no provider is configured, provider invocation fails,
    /// structured JSON cannot be extracted, schema validation fails, or deserialization fails.
    #[cfg(feature = "embedded-plugins")]
    pub async fn generate_object<T>(&self, prompt: impl Into<String>) -> Result<T>
    where
        T: DeserializeOwned + schemars::JsonSchema,
    {
        let mut provider: Box<dyn ModelProviderInvoker> =
            self.provider_factory.as_ref().map_or_else(
                || {
                    self.provider
                        .clone()
                        .map(|provider| Box::new(provider) as Box<dyn ModelProviderInvoker>)
                        .ok_or(BcodeError::MissingProvider)
                },
                |factory| Ok(factory()),
            )?;
        self.generate_object_with_provider(&mut provider, prompt)
            .await
    }

    /// Run multimodal structured generation using the configured provider (the provider factory,
    /// otherwise the embedded plugin provider).
    ///
    /// This preserves the configured provider's authentication and model selection. No tools
    /// are discovered by this method; the caller supplies bounded normalized messages.
    ///
    /// # Errors
    /// Returns an error on missing provider, cancellation, provider failure, invalid JSON or
    /// schema mismatch. Timeout is inherited from this agent's configuration.
    #[cfg(feature = "embedded-plugins")]
    pub async fn generate_object_from_messages<T>(
        &self,
        messages: Vec<ModelMessage>,
        options: StructuredOutputOptions,
        cancellation: CancellationToken,
    ) -> Result<T>
    where
        T: DeserializeOwned,
    {
        let mut provider: Box<dyn ModelProviderInvoker> =
            self.provider_factory.as_ref().map_or_else(
                || {
                    self.provider
                        .clone()
                        .map(|provider| Box::new(provider) as Box<dyn ModelProviderInvoker>)
                        .ok_or(BcodeError::MissingProvider)
                },
                |factory| Ok(factory()),
            )?;
        Box::pin(self.generate_object_with_provider_and_request_options(
            &mut provider,
            String::new(),
            options,
            messages,
            cancellation,
        ))
        .await
    }

    /// Generate and deserialize a structured object using explicit options and cancellation.
    ///
    /// This is the application-facing embedded-provider path when callers need bounded repair and
    /// end-to-end cancellation without taking ownership of provider construction. A configured
    /// provider factory takes precedence. `timeout` and `metadata` replace the agent's own for
    /// this call, and `timeout` applies to each attempt separately.
    ///
    /// # Errors
    ///
    /// Returns an error when no provider is configured, provider invocation fails,
    /// cancellation is requested, structured JSON cannot be extracted, schema validation fails,
    /// repair attempts are exhausted, or deserialization fails.
    #[cfg(feature = "embedded-plugins")]
    pub async fn generate_object_with_options<T>(
        &self,
        prompt: impl Into<String>,
        options: StructuredOutputOptions,
        cancellation: CancellationToken,
        timeout: Duration,
        metadata: BTreeMap<String, String>,
    ) -> Result<T>
    where
        T: DeserializeOwned,
    {
        let mut provider: Box<dyn ModelProviderInvoker> =
            self.provider_factory.as_ref().map_or_else(
                || {
                    self.provider
                        .clone()
                        .map(|provider| Box::new(provider) as Box<dyn ModelProviderInvoker>)
                        .ok_or(BcodeError::MissingProvider)
                },
                |factory| Ok(factory()),
            )?;
        let agent = Self {
            metadata,
            timeout,
            ..self.clone()
        };
        agent
            .generate_object_with_provider_and_request_options(
                &mut provider,
                prompt,
                options,
                Vec::new(),
                cancellation,
            )
            .await
    }

    /// Generate and deserialize a structured object using the configured provider factory.
    ///
    /// # Errors
    ///
    /// Returns an error when no provider factory is configured, provider invocation fails, or the
    /// structured response is invalid.
    #[cfg(not(feature = "embedded-plugins"))]
    pub async fn generate_object<T>(&self, prompt: impl Into<String>) -> Result<T>
    where
        T: DeserializeOwned + schemars::JsonSchema,
    {
        let mut provider = self
            .provider_factory
            .as_ref()
            .map(|factory| factory())
            .ok_or(BcodeError::MissingProvider)?;
        self.generate_object_with_provider(&mut provider, prompt)
            .await
    }

    /// Generate and deserialize a structured object using a caller-supplied provider invoker.
    ///
    /// # Errors
    ///
    /// Returns an error when provider invocation fails, structured JSON cannot be extracted,
    /// schema validation fails, or deserialization fails.
    pub async fn generate_object_with_provider<T, P>(
        &self,
        provider: &mut P,
        prompt: impl Into<String>,
    ) -> Result<T>
    where
        T: DeserializeOwned + schemars::JsonSchema,
        P: ModelProviderInvoker,
    {
        self.generate_object_with_provider_and_options(
            provider,
            prompt,
            StructuredOutputOptions::for_type::<T>(),
        )
        .await
    }

    /// Generate and deserialize a structured object using explicit structured-output options.
    ///
    /// # Errors
    ///
    /// Returns an error when provider invocation fails, structured JSON cannot be extracted,
    /// schema validation fails, or deserialization fails.
    pub async fn generate_object_with_provider_and_options<T, P>(
        &self,
        provider: &mut P,
        prompt: impl Into<String>,
        options: StructuredOutputOptions,
    ) -> Result<T>
    where
        T: DeserializeOwned,
        P: ModelProviderInvoker,
    {
        self.generate_object_with_provider_and_request_options(
            provider,
            prompt,
            options,
            Vec::new(),
            CancellationToken::new(),
        )
        .await
    }

    pub(crate) async fn generate_object_with_provider_and_request_options<T, P>(
        &self,
        provider: &mut P,
        prompt: impl Into<String>,
        options: StructuredOutputOptions,
        messages: Vec<ModelMessage>,
        cancellation: CancellationToken,
    ) -> Result<T>
    where
        T: DeserializeOwned,
        P: ModelProviderInvoker,
    {
        let prompt = prompt.into();
        let options = StructuredOutputOptions {
            name: bcode_session_models::structured_output_name(&options.name),
            ..options
        };
        let schema = options.schema.clone();
        let structured_output = bcode_model::StructuredOutputRequest {
            name: options.name.clone(),
            schema: schema.clone(),
            strict: options.strict,
        };
        let mut current_prompt = structured_prompt(&prompt, &options);
        let mut last_error = None;
        for attempt in 0..=options.max_repairs {
            let response = Box::pin(self.generate_text_with_provider_with_options(
                provider,
                current_prompt.clone(),
                Some(structured_output.clone()),
                messages.clone(),
                cancellation.clone(),
            ))
            .await?;
            match decode_structured_output(&schema, &response.text) {
                Ok(value) => return Ok(value),
                Err(error) if attempt < options.max_repairs => {
                    current_prompt = repair_prompt(&prompt, &options, &response.text, &error);
                    last_error = Some(error);
                }
                Err(error) if options.max_repairs > 0 => {
                    return Err(BcodeError::StructuredRepairExhausted(format!(
                        "structured output remained invalid after {} repair attempts: {error}",
                        options.max_repairs
                    )));
                }
                Err(error) => return Err(error),
            }
        }
        Err(BcodeError::StructuredRepairExhausted(
            last_error.map_or_else(
                || "structured output repair loop did not run".to_string(),
                |error| {
                    format!(
                        "structured output remained invalid after {} repair attempts: {error}",
                        options.max_repairs
                    )
                },
            ),
        ))
    }

    async fn generate_text_with_provider_with_structured_output<P>(
        &self,
        provider: &mut P,
        prompt: impl Into<String>,
        structured_output: Option<bcode_model::StructuredOutputRequest>,
    ) -> Result<GenerateTextResponse>
    where
        P: ModelProviderInvoker,
    {
        self.generate_text_with_provider_with_options(
            provider,
            prompt,
            structured_output,
            Vec::new(),
            CancellationToken::new(),
        )
        .await
    }

    async fn generate_text_with_provider_with_options<P>(
        &self,
        provider: &mut P,
        prompt: impl Into<String>,
        structured_output: Option<bcode_model::StructuredOutputRequest>,
        messages: Vec<ModelMessage>,
        cancellation: CancellationToken,
    ) -> Result<GenerateTextResponse>
    where
        P: ModelProviderInvoker,
    {
        let prompt = prompt.into();
        let context = self.model_call_context(prompt.clone());
        let request_span = tracing::info_span!(
            target: "bcode::sdk",
            "bcode.model_request",
            session_id = %self.session_id,
            provider_id = self.provider_plugin_id.as_deref().unwrap_or(""),
            model_id = %self.model_id,
            streaming = false,
        );
        async move {
            self.hooks.run_before_model(&context)?;
            let (request, tool_catalog) = self.prepare_request(
                self.turn_request_with_structured_output_messages_and_cancellation(
                    prompt,
                    structured_output,
                    messages,
                    cancellation,
                )?,
            )?;
            if request.cancellation.is_cancelled() {
                return Err(BcodeError::Runtime(RuntimeError::Cancelled));
            }
            let cache = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                self.response_cache.as_ref().and_then(|cache| {
                    if cache.privacy(&request) == ModelResponseCachePrivacy::NoStore {
                        return None;
                    }
                    let tools_allow = request.tools.is_empty()
                        || (request.structured_output.is_none() && cache.allow_tool_responses());
                    let routing_identified = request.cache_routing_identity.is_some();
                    let stopping_identified = request.stop_condition.is_none();
                    (tools_allow && routing_identified && stopping_identified)
                        .then(|| Arc::clone(cache))
                })
            }))
            .map_err(|_| BcodeError::Cache("cache policy callback failed".into()))?;
            let key = cache
                .as_ref()
                .map(|_| ModelResponseCacheKey::from_request(&request))
                .transpose()?;
            let (cached, miss) = if let Some(cache) = &cache {
                let (response, miss) =
                    response_cache_get(Arc::clone(cache), request.clone()).await?;
                record_cache_lookup(&request, response.is_some());
                (response, miss)
            } else {
                record_cache_bypass(&request);
                (None, None)
            };
            let response = if let Some(mut response) = cached {
                response.cache_status = ModelResponseCacheStatus::Hit {
                    key: key.expect("cache key exists for cache hit"),
                };
                response
            } else {
                let work = Box::pin(self.run_provider_tool_loop(
                    provider,
                    request.clone(),
                    tool_catalog,
                    Arc::clone(&self.invocation_event_sink),
                ));
                let runtime_response = match &miss {
                    Some(miss) => miss.hold_during(work).await,
                    None => work.await,
                };
                let mut response = GenerateTextResponse::from(runtime_response?);
                if let Some(miss) = miss {
                    let key = key.expect("cache key exists for cache storage");
                    response.cache_status = ModelResponseCacheStatus::Stored { key };
                    response = store_answer(miss, &request, response).await?;
                }
                response
            };
            record_cost_estimate(
                &request,
                self.model_pricing.as_ref(),
                response.runtime.usage.as_ref(),
            );
            let response = self.middleware.after_response(&request, response)?;
            self.hooks.run_after_model(
                &context,
                &ModelCallOutcome {
                    response: response.clone(),
                },
            )?;
            Ok(response)
        }
        .instrument(request_span)
        .await
    }

    /// Stream text using the agent's configured provider (its provider factory, otherwise the
    /// embedded plugin provider).
    ///
    /// The returned stream yields high-level [`TextStreamItem`] values and does not require the
    /// TUI or daemon when an embedded plugin provider is configured.
    ///
    /// # Errors
    ///
    /// Returns an error when no provider is configured.
    ///
    /// # Panics
    ///
    /// Panics when called outside a Tokio runtime.
    #[cfg(feature = "embedded-plugins")]
    pub fn stream_text(&self, prompt: impl Into<String>) -> Result<TextStream> {
        let provider: Box<dyn ModelProviderInvoker> = self.provider_factory.as_ref().map_or_else(
            || {
                self.provider
                    .clone()
                    .map(|provider| Box::new(provider) as Box<dyn ModelProviderInvoker>)
                    .ok_or(BcodeError::MissingProvider)
            },
            |factory| Ok(factory()),
        )?;
        Ok(TextStream::start(
            self,
            provider,
            self.turn_request_with_messages_and_cancellation(
                prompt.into(),
                Vec::new(),
                CancellationToken::new(),
            ),
        ))
    }

    /// Stream text using the configured provider factory.
    ///
    /// # Errors
    ///
    /// Returns an error when no provider factory is configured.
    ///
    /// # Panics
    ///
    /// Panics when called outside a Tokio runtime.
    #[cfg(not(feature = "embedded-plugins"))]
    pub fn stream_text(&self, prompt: impl Into<String>) -> Result<TextStream> {
        let provider = self
            .provider_factory
            .as_ref()
            .map(|factory| factory())
            .ok_or(BcodeError::MissingProvider)?;
        Ok(TextStream::start(
            self,
            provider,
            self.turn_request_with_messages_and_cancellation(
                prompt.into(),
                Vec::new(),
                CancellationToken::new(),
            ),
        ))
    }

    /// Stream text using the agent's configured provider (its provider factory, otherwise the
    /// embedded plugin provider) and a cancellation token.
    ///
    /// Cancelling the token requests provider cancellation and terminates the stream with a
    /// [`TextStreamItem::Error`] containing [`BcodeError::Runtime`] and
    /// [`RuntimeError::Cancelled`].
    ///
    /// # Errors
    ///
    /// Returns an error when no provider is configured.
    ///
    /// # Panics
    ///
    /// Panics when called outside a Tokio runtime.
    #[cfg(feature = "embedded-plugins")]
    pub fn stream_text_with_cancellation(
        &self,
        prompt: impl Into<String>,
        cancellation: CancellationToken,
    ) -> Result<TextStream> {
        let provider: Box<dyn ModelProviderInvoker> = self.provider_factory.as_ref().map_or_else(
            || {
                self.provider
                    .clone()
                    .map(|provider| Box::new(provider) as Box<dyn ModelProviderInvoker>)
                    .ok_or(BcodeError::MissingProvider)
            },
            |factory| Ok(factory()),
        )?;
        Ok(TextStream::start(
            self,
            provider,
            self.turn_request_with_cancellation(prompt.into(), cancellation),
        ))
    }

    /// Stream text with cancellation using the configured provider factory.
    ///
    /// # Errors
    ///
    /// Returns an error when no provider factory is configured.
    ///
    /// # Panics
    ///
    /// Panics when called outside a Tokio runtime.
    #[cfg(not(feature = "embedded-plugins"))]
    pub fn stream_text_with_cancellation(
        &self,
        prompt: impl Into<String>,
        cancellation: CancellationToken,
    ) -> Result<TextStream> {
        let provider = self
            .provider_factory
            .as_ref()
            .map(|factory| factory())
            .ok_or(BcodeError::MissingProvider)?;
        Ok(TextStream::start(
            self,
            provider,
            self.turn_request_with_cancellation(prompt.into(), cancellation),
        ))
    }

    /// Stream text using a caller-supplied provider invoker.
    ///
    /// The returned stream yields text deltas, reasoning deltas, tool-call events, warnings, usage,
    /// a final response, or an error.
    ///
    /// # Panics
    ///
    /// Panics when called outside a Tokio runtime.
    #[must_use]
    pub fn stream_text_with_provider<P>(&self, provider: P, prompt: impl Into<String>) -> TextStream
    where
        P: ModelProviderInvoker + 'static,
    {
        self.stream_text_with_provider_and_cancellation(provider, prompt, CancellationToken::new())
    }

    /// Stream text using a caller-supplied provider invoker and cancellation token.
    ///
    /// Cancelling the token requests provider cancellation and terminates the stream with a
    /// [`TextStreamItem::Error`] containing [`BcodeError::Runtime`] and
    /// [`RuntimeError::Cancelled`].
    ///
    /// # Panics
    ///
    /// Panics when called outside a Tokio runtime.
    #[must_use]
    pub fn stream_text_with_provider_and_cancellation<P>(
        &self,
        provider: P,
        prompt: impl Into<String>,
        cancellation: CancellationToken,
    ) -> TextStream
    where
        P: ModelProviderInvoker + 'static,
    {
        TextStream::start(
            self,
            provider,
            self.turn_request_with_cancellation(prompt.into(), cancellation),
        )
    }

    /// Stream a complete provider/tool turn through the generic scoped event surface.
    ///
    /// # Panics
    ///
    /// Panics when called outside a Tokio runtime.
    #[must_use]
    pub fn stream<P>(&self, provider: P, prompt: impl Into<String>) -> ScopedAgentStream
    where
        P: ModelProviderInvoker + 'static,
    {
        self.stream_with_cancellation(provider, prompt, CancellationToken::new())
    }

    /// Stream a complete provider/tool turn with explicit cancellation.
    ///
    /// # Panics
    ///
    /// Panics when called outside a Tokio runtime.
    #[must_use]
    pub fn stream_with_cancellation<P>(
        &self,
        provider: P,
        prompt: impl Into<String>,
        cancellation: CancellationToken,
    ) -> ScopedAgentStream
    where
        P: ModelProviderInvoker + 'static,
    {
        self.stream_request(
            provider,
            self.turn_request_with_cancellation(prompt.into(), cancellation),
        )
    }

    fn stream_request<P>(&self, provider: P, request: AgentTurnRequest) -> ScopedAgentStream
    where
        P: ModelProviderInvoker + 'static,
    {
        let context = self.model_call_context(request.prompt.clone());
        let request_span = tracing::info_span!(
            target: "bcode::sdk",
            "bcode.model_request",
            session_id = %self.session_id,
            provider_id = request.provider_plugin_id.as_deref().unwrap_or(""),
            model_id = %request.model_id,
            streaming = true,
        );
        let _request_enter = request_span.enter();
        let prepared = self
            .hooks
            .run_before_model(&context)
            .and_then(|()| self.prepare_request(request));
        let observer = Arc::new(SdkToolRoundObserver::new(self));
        let (request, tool_catalog) = match prepared {
            Ok(prepared) => prepared,
            Err(error) => {
                return ScopedAgentStream {
                    stream: None,
                    observer,
                    finalizer: None,
                    pending: Some(ScopedAgentStreamItem::Error(error)),
                };
            }
        };
        let invoker: Arc<dyn ToolInvoker> = self.tool_invoker.clone().unwrap_or_else(|| {
            Arc::new(SdkToolInvoker {
                handlers: self.inline_tool_handlers.clone(),
                policy_preparations: self.inline_tool_policy_preparations.clone(),
                failure_policy: self.tool_failure_policy,
                #[cfg(feature = "embedded-plugins")]
                session_id: self.session_id,
                #[cfg(feature = "embedded-plugins")]
                plugins: self.plugins.clone(),
                #[cfg(feature = "embedded-plugins")]
                read_policy: self.read_policy(),
            })
        });
        let authorization: Arc<dyn ToolAuthorizationCoordinator> =
            self.authorization_coordinator.clone().unwrap_or_else(|| {
                Arc::new(
                    bcode_agent_runtime::SharedPermissionPolicyAuthorization::new(Arc::clone(
                        &self.permission_policy,
                    )),
                )
            });
        let host_context = match self.tool_host_context() {
            Ok(host_context) => host_context,
            Err(error) => {
                return ScopedAgentStream {
                    stream: None,
                    observer,
                    finalizer: None,
                    pending: Some(ScopedAgentStreamItem::Error(error)),
                };
            }
        };
        let round_tools = Arc::new(RoundTools::new(
            Arc::clone(&self.provider_round_planner),
            tool_catalog,
        ));
        let stream = self.runtime.run_streaming_provider_tool_loop(
            provider,
            request.clone(),
            round_tools.clone(),
            authorization,
            invoker,
            self.permission_context(),
            host_context,
            self.execution_options,
            Arc::clone(&self.invocation_event_sink),
            self.invocation_capabilities.clone(),
            observer.clone(),
            round_tools,
        );
        ScopedAgentStream {
            stream: Some(stream),
            observer,
            finalizer: Some(TextStreamFinalizer {
                request,
                context,
                middleware: self.middleware.clone(),
                hooks: self.hooks.clone(),
                model_pricing: self.model_pricing.clone(),
            }),
            pending: None,
        }
    }

    /// The policy that answers which found paths a plugin tool may read. With a custom
    /// authorization coordinator that policy judges no calls, so the host's service router
    /// has to answer instead.
    #[cfg(feature = "embedded-plugins")]
    fn read_policy(&self) -> Option<ReadPolicy> {
        self.authorization_coordinator
            .is_none()
            .then(|| ReadPolicy {
                policy: Arc::clone(&self.permission_policy),
                context: self.permission_context(),
            })
    }

    /// Create mutable tool-round state using this agent's configured maximum.
    #[must_use]
    pub const fn tool_round_state(&self) -> ToolRoundState {
        ToolRoundState::new(self.max_tool_rounds)
    }

    /// Execute an ordered tool-call batch as one canonical tool round.
    ///
    /// This is the explicit advanced batch API. It performs one complete-batch authorization pass,
    /// delegates scheduling exactly once to the canonical runtime, and returns per-call results in
    /// provider order.
    ///
    /// SDK tool hooks are not run. A call to a tool that this agent does not enable, such as one
    /// excluded by [`AgentBuilder::restrict_tools`] or [`AgentBuilder::read_only_tools`], yields
    /// [`RuntimeError::ToolNotFound`] as its per-call result.
    ///
    /// # Errors
    ///
    /// Returns an error when the round budget is exhausted, complete-batch authorization fails, or
    /// the tool host context cannot be built (for example, from a relative artifact root).
    pub async fn execute_tool_batch_with_round_state(
        &self,
        calls: &[ToolCall],
        rounds: &mut ToolRoundState,
    ) -> Result<ToolBatchExecutionOutput> {
        let scope = TurnScope::with_capabilities(
            format!("sdk-tool-batch:{}", self.session_id),
            TurnGeneration::new(0),
            Arc::clone(&self.invocation_event_sink),
            self.invocation_capabilities.clone(),
        );
        self.execute_tool_batch_in_scope(calls, rounds, &scope)
            .await
    }

    async fn execute_tool_batch_in_scope(
        &self,
        calls: &[ToolCall],
        rounds: &mut ToolRoundState,
        scope: &TurnScope,
    ) -> Result<ToolBatchExecutionOutput> {
        let default_invoker = SdkToolInvoker {
            handlers: self.inline_tool_handlers.clone(),
            policy_preparations: self.inline_tool_policy_preparations.clone(),
            failure_policy: self.tool_failure_policy,
            #[cfg(feature = "embedded-plugins")]
            session_id: self.session_id,
            #[cfg(feature = "embedded-plugins")]
            plugins: self.plugins.clone(),
            #[cfg(feature = "embedded-plugins")]
            read_policy: self.read_policy(),
        };
        let invoker = self.tool_invoker.as_deref().unwrap_or(&default_invoker);
        let policy_authorization =
            PermissionPolicyAuthorization::new(self.permission_policy.as_ref());
        let authorization = self
            .authorization_coordinator
            .as_deref()
            .unwrap_or(&policy_authorization);
        let tool_catalog = self.effective_tool_catalog();
        let host_context = self.tool_host_context()?;
        let result = self
            .runtime
            .execute_prepared_tool_batch_with_host_context(
                &tool_catalog,
                authorization,
                invoker,
                calls,
                rounds,
                &self.permission_context(),
                &host_context,
                self.execution_options,
                scope,
            )
            .await;
        drop(default_invoker);
        result.map_err(Into::into)
    }

    /// Execute an ordered tool-call batch using this agent's configured round budget.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`Self::execute_tool_batch_with_round_state`].
    pub async fn execute_tool_batch(&self, calls: &[ToolCall]) -> Result<ToolBatchExecutionOutput> {
        let mut rounds = self.tool_round_state();
        self.execute_tool_batch_with_round_state(calls, &mut rounds)
            .await
    }

    /// Execute a tool call through the tools that this agent enables.
    ///
    /// # Errors
    ///
    /// Returns an error when the tool is unknown, not enabled for this agent, denied, or its
    /// handler fails.
    pub async fn execute_tool_call(&self, call: &ToolCall) -> Result<ToolExecutionOutput> {
        let mut rounds = self.tool_round_state();
        self.execute_tool_call_with_round_state(call, &mut rounds)
            .await
    }

    /// Execute a registered tool call through this agent's canonical batch path and round budget.
    ///
    /// # Errors
    ///
    /// Returns an error when the maximum number of tool rounds is exhausted, the tool is unknown,
    /// not enabled for this agent, denied, or its handler fails.
    pub async fn execute_tool_call_with_round_state(
        &self,
        call: &ToolCall,
        rounds: &mut ToolRoundState,
    ) -> Result<ToolExecutionOutput> {
        let context = ToolCallContext {
            agent_name: self.name.clone(),
            call: call.clone(),
        };
        self.hooks.run_before_tool(&context)?;
        let mut batch = self
            .execute_tool_batch_with_round_state(std::slice::from_ref(call), rounds)
            .await?;
        let output = batch.results.pop().ok_or_else(|| {
            BcodeError::ToolExecution(
                "canonical single-call batch returned no per-call result".to_string(),
            )
        })??;
        self.hooks.run_after_tool(
            &context,
            &ToolCallOutcome {
                output: output.clone(),
            },
        )?;
        Ok(output)
    }

    async fn run_provider_tool_loop<P>(
        &self,
        provider: &mut P,
        request: AgentTurnRequest,
        tool_catalog: UnifiedToolCatalog,
        events: Arc<dyn TurnEventSink>,
    ) -> Result<AgentTurnResponse>
    where
        P: ModelProviderInvoker + ?Sized,
    {
        let mut request = request;
        request.tool_call_policy = self.parallel_tool_capabilities.negotiate(
            request.tool_call_policy.parallel.unwrap_or(true),
            request.tool_call_policy.choice.clone(),
        );
        #[cfg(feature = "embedded-plugins")]
        if let Some(policy) = self.embedded_parallel_tool_policy(&request).await {
            request.tool_call_policy = policy;
        }
        let default_invoker = SdkToolInvoker {
            handlers: self.inline_tool_handlers.clone(),
            policy_preparations: self.inline_tool_policy_preparations.clone(),
            failure_policy: self.tool_failure_policy,
            #[cfg(feature = "embedded-plugins")]
            session_id: self.session_id,
            #[cfg(feature = "embedded-plugins")]
            plugins: self.plugins.clone(),
            #[cfg(feature = "embedded-plugins")]
            read_policy: self.read_policy(),
        };
        let invoker = self.tool_invoker.as_deref().unwrap_or(&default_invoker);
        let policy_authorization =
            PermissionPolicyAuthorization::new(self.permission_policy.as_ref());
        let authorization = self
            .authorization_coordinator
            .as_deref()
            .unwrap_or(&policy_authorization);
        let observer = SdkToolRoundObserver::new(self);
        let host_context = self.tool_host_context()?;
        let round_tools = RoundTools::new(Arc::clone(&self.provider_round_planner), tool_catalog);
        let result = self
            .runtime
            .run_provider_tool_loop(
                provider,
                request,
                &round_tools,
                authorization,
                invoker,
                &self.permission_context(),
                &host_context,
                self.execution_options,
                events,
                self.invocation_capabilities.clone(),
                &observer,
                &round_tools,
            )
            .await;
        drop(default_invoker);
        if let Some(error) = observer.take_error() {
            return Err(error);
        }
        result.map_err(Into::into)
    }

    #[cfg(feature = "embedded-plugins")]
    async fn embedded_parallel_tool_policy(
        &self,
        request: &AgentTurnRequest,
    ) -> Option<bcode_model::ToolCallRequestPolicy> {
        let provider_plugin_id = self.provider_plugin_id.as_deref()?;
        let provider = self
            .plugins
            .as_ref()?
            .invoke_endpoint_scoped::<bcode_model::contract::client::CapabilitiesEndpoint>(
                provider_plugin_id,
                &bcode_model::contract::client::CapabilitiesRequest {
                    request: ProviderCapabilitiesRequest {
                        provider_context: request.provider_context.clone(),
                        selected_model_id: Some(request.model_id.clone()),
                    },
                },
                bcode_plugin::PluginInvocationScope::Global,
            )
            .await
            .ok()?;
        let model = self
            .plugins
            .as_ref()?
            .invoke_endpoint_scoped::<bcode_model::contract::client::ModelsEndpoint>(
                provider_plugin_id,
                &bcode_model::contract::client::ModelsRequest {
                    request: bcode_model::ModelListRequest {
                        provider_context: request.provider_context.clone(),
                        selected_model_id: Some(request.model_id.clone()),
                    },
                },
                bcode_plugin::PluginInvocationScope::Global,
            )
            .await
            .ok()?
            .models
            .into_iter()
            .find(|model| model.model_id == request.model_id)?;
        let parallel = provider
            .feature_support
            .negotiate(
                &model.feature_support,
                RequestedModelFeature::ToolChoice(ToolChoiceMode::Parallel),
            )
            .is_guaranteed();
        Some(
            bcode_model::ParallelToolCallCapabilities {
                provider: Some(parallel),
                model: Some(parallel),
                runtime: true,
            }
            .negotiate(
                self.execution_options.parallel,
                request.tool_call_policy.choice.clone(),
            ),
        )
    }

    fn permission_context(&self) -> RuntimePermissionContext {
        RuntimePermissionContext {
            session_id: self.session_id,
            agent_id: self.profile_id.clone(),
        }
    }

    fn tool_host_context(&self) -> Result<Vec<bcode_tool::ToolHostContextEntry>> {
        let configured = self.cwd.clone().unwrap_or_else(|| PathBuf::from("."));
        let working_directory = if configured.is_absolute() {
            configured
        } else {
            std::env::current_dir()
                .map_err(|error| BcodeError::ToolExecution(error.to_string()))?
                .join(configured)
        };
        let mut context = vec![bcode_tool::ToolHostContextEntry {
            schema: bcode_tool::TOOL_WORKSPACE_CONTEXT_SCHEMA.to_owned(),
            schema_version: bcode_tool::TOOL_WORKSPACE_CONTEXT_SCHEMA_VERSION,
            payload: serde_json::json!({
                "working_directory": working_directory,
            }),
        }];
        if let Some(root) = &self.tool_artifact_root {
            if !root.is_absolute() {
                return Err(BcodeError::ToolExecution(
                    "tool artifact root must be absolute".to_owned(),
                ));
            }
            context.push(bcode_tool::ToolHostContextEntry {
                schema: bcode_tool::TOOL_ARTIFACT_CONTEXT_SCHEMA.to_owned(),
                schema_version: bcode_tool::TOOL_ARTIFACT_CONTEXT_SCHEMA_VERSION,
                payload: serde_json::json!({ "root": root }),
            });
        }
        Ok(context)
    }

    /// Run request middleware, then settle which tools the request may use.
    ///
    /// Every generation path offers and runs tools through this result: the request offers only
    /// tools that this agent enables, and the catalog resolves only tools that the request offers.
    /// Middleware can therefore narrow the enabled tools but not extend them.
    fn prepare_request(
        &self,
        request: AgentTurnRequest,
    ) -> Result<(AgentTurnRequest, UnifiedToolCatalog)> {
        let mut request = self.middleware.before_request(request)?;
        let catalog = narrow_offered_tools(&mut request, &self.effective_tool_catalog());
        Ok((request, catalog))
    }

    /// Registered tools enabled by the active agent profile and this agent's own restrictions.
    ///
    /// A profile that enables tools by name enables only those. A profile that only switches tools
    /// off leaves all others enabled.
    fn effective_tool_catalog(&self) -> UnifiedToolCatalog {
        let active_tools = active_tools_for(&self.policy_config);
        let mut catalog = UnifiedToolCatalog::new();
        for tool in self.tool_catalog.tools() {
            let name = &tool.definition.name;
            if self.policy_config.tools.get(name) != Some(&false)
                && (active_tools.is_empty() || active_tools.contains(name))
                && self
                    .tool_restriction
                    .as_ref()
                    .is_none_or(|tools| tools.contains(name))
                && (!self.read_only_tools || self.declares_read_only(name))
            {
                catalog.insert(tool);
            }
        }
        catalog
    }

    /// Whether an inline tool's policy preparation declares a web, read, or read-only operation.
    fn declares_read_only(&self, tool_name: &str) -> bool {
        self.inline_tool_policy_preparations
            .get(tool_name)
            .is_some_and(|prepare| {
                let request = ToolPreparationRequest {
                    invocation: ToolInvocationDescriptor {
                        invocation_id: String::new(),
                        tool_name: tool_name.to_owned(),
                        arguments: serde_json::Value::Null,
                    },
                    host_context: Vec::new(),
                };
                matches!(
                    prepare(&request).operation,
                    ToolPolicyOperation::Web { .. }
                        | ToolPolicyOperation::Read { .. }
                        | ToolPolicyOperation::ReadOnly
                )
            })
    }

    fn model_call_context(&self, prompt: String) -> ModelCallContext {
        ModelCallContext {
            agent_name: self.name.clone(),
            provider_plugin_id: self.provider_plugin_id.clone(),
            model_id: self.model_id.clone(),
            prompt,
        }
    }

    fn turn_request_with_messages_and_cancellation(
        &self,
        prompt: String,
        messages: Vec<ModelMessage>,
        cancellation: CancellationToken,
    ) -> AgentTurnRequest {
        let mut request = self.turn_request_with_cancellation(prompt, cancellation);
        request.messages = messages;
        request
    }

    fn turn_request_with_structured_output_messages_and_cancellation(
        &self,
        prompt: String,
        structured_output: Option<bcode_model::StructuredOutputRequest>,
        messages: Vec<ModelMessage>,
        cancellation: CancellationToken,
    ) -> Result<AgentTurnRequest> {
        if structured_output.is_some()
            && let Some(support) = &self.structured_output_support
            && !support.is_guaranteed()
        {
            return Err(BcodeError::StructuredOutput(format!(
                "selected provider/model cannot guarantee requested structured output: {support:?}"
            )));
        }
        let mut request = self.turn_request_with_cancellation(prompt, cancellation);
        request.structured_output = structured_output;
        request.structured_output_execution = self.structured_output_execution;
        request.messages = messages;
        Ok(request)
    }

    fn turn_request_with_cancellation(
        &self,
        prompt: String,
        cancellation: CancellationToken,
    ) -> AgentTurnRequest {
        AgentTurnRequest {
            provider_plugin_id: self.provider_plugin_id.clone(),
            model_id: self.model_id.clone(),
            provider_context: self.provider_context.clone(),
            system_prompt: self.system_prompt.clone(),
            messages: Vec::new(),
            prompt,
            append_prompt: true,
            tools: self.effective_tool_catalog().definitions(),
            tool_call_policy: self
                .parallel_tool_capabilities
                .negotiate(self.execution_options.parallel, self.tool_choice.clone()),
            structured_output: None,
            structured_output_execution: bcode_model::CapabilityExecution::Direct,
            parameters: self.parameters.clone(),
            metadata: self.metadata.clone(),
            timeout: self.timeout,
            max_tool_rounds: self.max_tool_rounds,
            max_repeated_tool_batches: self.max_repeated_tool_batches,
            stop_condition: self.stop_condition.clone(),
            cache_routing_identity: self.cache_routing_identity.clone(),
            cancellation,
        }
    }

    /// Create a frontend-oriented stateful chat session.
    #[must_use]
    pub fn chat(self) -> AgentSession {
        self.session()
    }

    /// Create a stateful in-memory session wrapper for this agent.
    #[must_use]
    pub fn session(self) -> AgentSession {
        AgentSession::new(self, InMemorySession::new())
    }

    /// Create a stateful in-memory session wrapper from caller-managed messages.
    #[must_use]
    pub const fn session_from_messages(self, messages: Vec<ModelMessage>) -> AgentSession {
        AgentSession::new(self, InMemorySession::from_messages(messages))
    }

    /// Create a stateful session backed by an extensible persistence adapter.
    ///
    /// A restored session's ID replaces the agent's session ID.
    ///
    /// # Errors
    ///
    /// Returns an error when persisted state exists but cannot be read or requires repair.
    pub fn session_with_persistence(
        mut self,
        persistence: Arc<dyn SessionPersistenceAdapter>,
    ) -> Result<AgentSession> {
        let persisted = persistence.load()?;
        let session = if let Some(persisted) = persisted {
            validate_persisted_session(&persisted)?;
            self.session_id = persisted.session_id;
            InMemorySession::from_persisted(persisted.messages, persisted.memories)
        } else {
            InMemorySession::new()
        };
        Ok(AgentSession::new(self, session).with_persistence(persistence))
    }

    /// Create a stateful session backed by an explicit local store.
    ///
    /// # Errors
    ///
    /// Returns an error when the store exists but cannot be read or requires repair.
    pub fn session_with_store(self, store: LocalSessionStore) -> Result<AgentSession> {
        self.session_with_persistence(Arc::new(store))
    }

    /// Return the active agent/profile ID used by shared policy evaluation.
    #[must_use]
    pub fn profile_id(&self) -> &str {
        &self.profile_id
    }

    /// Return the configured agent name.
    #[must_use]
    pub fn name(&self) -> Option<&str> {
        self.name.as_deref()
    }

    /// Return the configured model ID.
    #[must_use]
    pub fn model_id(&self) -> &str {
        &self.model_id
    }

    /// Return provenance for the configured provider/model selection.
    #[must_use]
    pub const fn selection_provenance(&self) -> &ModelSelectionProvenance {
        &self.selection_provenance
    }

    /// Report the final effective selection and all available provenance.
    #[must_use]
    pub fn selection_report(&self) -> ModelSelectionReport {
        ModelSelectionReport {
            selector: self.provider_plugin_id.as_deref().map_or_else(
                || ModelSelector::new(&self.model_id),
                |provider| ModelSelector::with_provider(provider, &self.model_id),
            ),
            provenance: (*self.selection_provenance).clone(),
            registration_source: self.registration_source,
            model_metadata_source: self.model_metadata_source,
            model_pricing: self.model_pricing.clone(),
        }
    }

    /// Decode one configured typed provider request extension.
    ///
    /// # Errors
    ///
    /// Returns an error when the stored extension payload does not match its Rust type.
    pub fn provider_extension<E>(&self) -> Result<Option<E>>
    where
        E: ProviderRequestExtension,
    {
        self.provider_context
            .extension::<E>()
            .map_err(|error| BcodeError::ProviderExtension(error.to_string()))
    }

    /// Return the configured provider request context.
    #[must_use]
    pub const fn provider_context(&self) -> &ProviderRequestContext {
        &self.provider_context
    }
}

/// Builder for [`Agent`].
#[derive(Clone)]
pub struct AgentBuilder {
    runtime: AgentRuntime,
    name: Option<String>,
    profile_id: String,
    session_id: SessionId,
    cwd: Option<PathBuf>,
    tool_artifact_root: Option<PathBuf>,
    provider_plugin_id: Option<String>,
    model_id: Option<String>,
    selection_provenance: Box<ModelSelectionProvenance>,
    registration_source: Option<ProviderRegistrationSource>,
    model_metadata_source: Option<ModelMetadataSource>,
    model_pricing: Option<ModelPricingInfo>,
    structured_output_execution: bcode_model::CapabilityExecution,
    structured_output_support: Option<NegotiatedFeatureSupport>,
    provider_context: ProviderRequestContext,
    system_prompt: Option<String>,
    parameters: ModelParameters,
    metadata: BTreeMap<String, String>,
    timeout: Duration,
    max_tool_rounds: u32,
    max_repeated_tool_batches: u32,
    stop_condition: Option<AgentLoopStopPredicate>,
    execution_options: ToolExecutionOptions,
    tool_choice: ToolChoice,
    parallel_tool_capabilities: bcode_model::ParallelToolCallCapabilities,
    tool_failure_policy: ToolFailurePolicy,
    invocation_capabilities: InvocationCapabilities,
    invocation_event_sink: Arc<dyn TurnEventSink>,
    event_persistence: Option<Arc<dyn TurnEventPersistence>>,
    event_observability: Option<Arc<dyn TurnEventObservability>>,
    authorization_coordinator: Option<Arc<dyn ToolAuthorizationCoordinator>>,
    tool_invoker: Option<Arc<dyn ToolInvoker>>,
    provider_factory: Option<ProviderFactory>,
    provider_round_planner: Arc<dyn ProviderRoundPlanner>,
    cache_routing_identity: Option<String>,
    tool_catalog: UnifiedToolCatalog,
    inline_tool_handlers: BTreeMap<String, InlineToolHandler>,
    inline_tool_policy_preparations: BTreeMap<String, InlineToolPolicyPreparation>,
    hooks: AgentHooks,
    middleware: ModelMiddlewareStack,
    response_cache: Option<Arc<dyn ModelResponseCache>>,
    policy_config: AgentConfig,
    tool_restriction: Option<BTreeSet<String>>,
    read_only_tools: bool,
    permission_ask_callback: Option<PermissionAskCallback>,
    custom_permission_policy: Option<Arc<dyn PermissionPolicy>>,
    #[cfg(feature = "embedded-plugins")]
    provider: Option<PluginModelProviderInvoker>,
    #[cfg(feature = "embedded-plugins")]
    plugins: Option<bcode_plugin::PluginRuntimeHost>,
}

impl fmt::Debug for AgentBuilder {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut debug = formatter.debug_struct("AgentBuilder");
        debug
            .field("runtime", &self.runtime)
            .field("name", &self.name)
            .field("profile_id", &self.profile_id)
            .field("session_id", &self.session_id)
            .field("cwd", &self.cwd)
            .field("tool_artifact_root", &self.tool_artifact_root)
            .field("provider_plugin_id", &self.provider_plugin_id)
            .field("model_id", &self.model_id)
            .field("selection_provenance", &self.selection_provenance)
            .field("registration_source", &self.registration_source)
            .field("model_metadata_source", &self.model_metadata_source)
            .field("model_pricing", &self.model_pricing)
            .field(
                "structured_output_execution",
                &self.structured_output_execution,
            )
            .field("structured_output_support", &self.structured_output_support)
            .field("provider_context", &self.provider_context)
            .field("system_prompt", &self.system_prompt)
            .field("parameters", &self.parameters)
            .field("metadata", &self.metadata)
            .field("timeout", &self.timeout)
            .field("max_tool_rounds", &self.max_tool_rounds)
            .field("max_repeated_tool_batches", &self.max_repeated_tool_batches)
            .field("stop_condition", &self.stop_condition.is_some())
            .field("execution_options", &self.execution_options)
            .field("tool_choice", &self.tool_choice)
            .field(
                "parallel_tool_capabilities",
                &self.parallel_tool_capabilities,
            )
            .field("tool_failure_policy", &self.tool_failure_policy)
            .field("invocation_capabilities", &self.invocation_capabilities)
            .field("invocation_event_sink", &"<sink>")
            .field("event_persistence", &self.event_persistence.is_some())
            .field("event_observability", &self.event_observability.is_some())
            .field(
                "authorization_coordinator",
                &self.authorization_coordinator.is_some(),
            )
            .field("tool_invoker", &self.tool_invoker.is_some())
            .field("provider_factory", &self.provider_factory.is_some())
            .field("provider_round_planner", &"<planner>")
            .field("cache_routing_identity", &self.cache_routing_identity)
            .field("tool_catalog", &self.tool_catalog)
            .field(
                "inline_tool_handlers",
                &self.inline_tool_handlers.keys().collect::<Vec<_>>(),
            )
            .field(
                "inline_tool_policy_preparations",
                &self
                    .inline_tool_policy_preparations
                    .keys()
                    .collect::<Vec<_>>(),
            )
            .field("hooks", &self.hooks)
            .field("middleware", &self.middleware)
            .field("response_cache", &self.response_cache.is_some())
            .field("policy_config", &self.policy_config)
            .field("tool_restriction", &self.tool_restriction)
            .field("read_only_tools", &self.read_only_tools)
            .field(
                "permission_ask_callback",
                &self.permission_ask_callback.is_some(),
            )
            .field(
                "custom_permission_policy",
                &self.custom_permission_policy.is_some(),
            );
        #[cfg(feature = "embedded-plugins")]
        debug
            .field("provider", &self.provider)
            .field("plugins", &self.plugins.is_some());
        debug.finish()
    }
}

impl Default for AgentBuilder {
    fn default() -> Self {
        Self::with_initial_context(SessionId::default(), std::env::current_dir().ok())
    }
}

impl AgentBuilder {
    /// Create a builder with explicit session identity and working directory.
    ///
    /// Unlike [`Agent::builder`], this constructor does not generate a session ID or read
    /// the process working directory. Supply an absolute directory to avoid resolving a
    /// relative directory against the process working directory during tool execution.
    /// This controls these initialization inputs only; it does not make execution deterministic.
    #[must_use]
    pub fn from_context(session_id: SessionId, cwd: PathBuf) -> Self {
        Self::with_initial_context(session_id, Some(cwd))
    }

    fn with_initial_context(session_id: SessionId, cwd: Option<PathBuf>) -> Self {
        Self {
            runtime: AgentRuntime::new(),
            name: None,
            profile_id: bcode_agent_policy::BUILD_AGENT.to_string(),
            session_id,
            cwd,
            tool_artifact_root: None,
            provider_plugin_id: None,
            model_id: None,
            selection_provenance: Box::default(),
            registration_source: None,
            model_metadata_source: None,
            model_pricing: None,
            structured_output_execution: bcode_model::CapabilityExecution::Direct,
            structured_output_support: None,
            provider_context: ProviderRequestContext::default(),
            system_prompt: None,
            parameters: ModelParameters::default(),
            metadata: BTreeMap::new(),
            timeout: Duration::from_mins(2),
            max_tool_rounds: 8,
            max_repeated_tool_batches: 2,
            stop_condition: None,
            execution_options: ToolExecutionOptions::default(),
            tool_choice: ToolChoice::Auto,
            parallel_tool_capabilities: bcode_model::ParallelToolCallCapabilities {
                runtime: true,
                ..bcode_model::ParallelToolCallCapabilities::default()
            },
            tool_failure_policy: ToolFailurePolicy::FailTurn,
            invocation_capabilities: InvocationCapabilities::default(),
            invocation_event_sink: Arc::new(DiscardingSdkTurnEventSink),
            event_persistence: None,
            event_observability: None,
            authorization_coordinator: None,
            tool_invoker: None,
            provider_factory: None,
            provider_round_planner: Arc::new(bcode_agent_runtime::NoopProviderRoundPlanner),
            cache_routing_identity: Some("direct".to_string()),
            tool_catalog: UnifiedToolCatalog::new(),
            inline_tool_handlers: BTreeMap::new(),
            inline_tool_policy_preparations: BTreeMap::new(),
            hooks: AgentHooks::new(),
            middleware: ModelMiddlewareStack::new(),
            response_cache: None,
            policy_config: bcode_agent_policy::agent_config(
                &bcode_agent_policy::default_config(),
                bcode_agent_policy::BUILD_AGENT,
            ),
            tool_restriction: None,
            read_only_tools: false,
            permission_ask_callback: None,
            custom_permission_policy: None,
            #[cfg(feature = "embedded-plugins")]
            provider: None,
            #[cfg(feature = "embedded-plugins")]
            plugins: None,
        }
    }
}

impl AgentBuilder {
    /// Configure the reusable runtime used by this agent.
    #[must_use]
    pub fn runtime(mut self, runtime: AgentRuntime) -> Self {
        self.runtime = runtime;
        self
    }

    /// Configure the embedded provider invoker for this agent.
    #[cfg(feature = "embedded-plugins")]
    #[must_use]
    pub fn provider_invoker(mut self, provider: PluginModelProviderInvoker) -> Self {
        self.provider = Some(provider);
        self
    }

    /// Configure the embedded plugin runtime for provider and plugin-backed tool calls.
    #[cfg(feature = "embedded-plugins")]
    #[must_use]
    pub fn plugin_runtime(mut self, plugins: bcode_plugin::PluginRuntimeHost) -> Self {
        self.provider = Some(PluginModelProviderInvoker::new(plugins.clone()));
        self.plugins = Some(plugins);
        self
    }

    /// Configure provider/model capability support used for parallel tool-call negotiation.
    #[must_use]
    pub const fn parallel_tool_capabilities(
        mut self,
        capabilities: bcode_model::ParallelToolCallCapabilities,
    ) -> Self {
        self.parallel_tool_capabilities = capabilities;
        self
    }

    /// Configure a human-readable agent name.
    #[must_use]
    pub fn name(mut self, name: impl Into<String>) -> Self {
        self.name = Some(name.into());
        self
    }

    /// Configure the selected model ID.
    #[must_use]
    pub fn model(mut self, model_id: impl Into<String>) -> Self {
        self.model_id = Some(model_id.into());
        self.selection_provenance.model = Some(ModelSelectionSource::PerRequest);
        self.model_metadata_source = None;
        self.model_pricing = None;
        self.structured_output_execution = bcode_model::CapabilityExecution::Direct;
        self.structured_output_support = None;
        self.parallel_tool_capabilities.model = Some(false);
        self
    }

    /// Configure pricing metadata for the selected model.
    ///
    /// Cost observations derived from this metadata are always labeled as estimates and retain
    /// currency and pricing-source provenance. Later calls to [`Self::model`],
    /// [`Self::model_selector`], or [`Self::provider_plugin`] discard it.
    #[must_use]
    pub fn model_pricing(mut self, pricing: ModelPricingInfo) -> Self {
        self.model_pricing = Some(pricing);
        self
    }

    /// Configure provider/model selection from a [`ModelSelector`].
    ///
    /// An unqualified selector clears any configured provider plugin ID; use [`Self::model`] to
    /// keep it.
    #[must_use]
    pub fn model_selector(mut self, selector: impl Into<ModelSelector>) -> Self {
        let selector = selector.into();
        self.provider_plugin_id = selector.provider_plugin_id;
        self.model_id = Some(selector.model_id);
        self.selection_provenance.model = Some(ModelSelectionSource::PerRequest);
        self.model_metadata_source = None;
        self.model_pricing = None;
        self.structured_output_execution = bcode_model::CapabilityExecution::Direct;
        self.structured_output_support = None;
        if self.provider_plugin_id.is_some() {
            self.selection_provenance.provider = Some(ModelSelectionSource::PerRequest);
        }
        self.registration_source = None;
        self.parallel_tool_capabilities.provider = None;
        self.parallel_tool_capabilities.model = Some(false);
        self
    }

    /// Configure a specific provider plugin ID.
    #[must_use]
    pub fn provider_plugin(mut self, provider_plugin_id: impl Into<String>) -> Self {
        self.provider_plugin_id = Some(provider_plugin_id.into());
        self.selection_provenance.provider = Some(ModelSelectionSource::PerRequest);
        self.registration_source = None;
        self.model_metadata_source = None;
        self.model_pricing = None;
        self.structured_output_execution = bcode_model::CapabilityExecution::Direct;
        self.structured_output_support = None;
        self.parallel_tool_capabilities.provider = None;
        self.parallel_tool_capabilities.model = None;
        self
    }

    /// Configure provenance for a provider/model selection supplied by an SDK registry.
    #[must_use]
    pub fn selection_provenance(mut self, provenance: ModelSelectionProvenance) -> Self {
        self.selection_provenance = Box::new(provenance);
        self
    }

    /// Configure a complete registry-derived selection report.
    #[must_use]
    pub fn selection_report(mut self, report: ModelSelectionReport) -> Self {
        self.provider_plugin_id = report.selector.provider_plugin_id;
        self.model_id = Some(report.selector.model_id);
        self.selection_provenance = Box::new(report.provenance);
        self.registration_source = report.registration_source;
        self.model_metadata_source = report.model_metadata_source;
        self.model_pricing = report.model_pricing;
        self.structured_output_support = None;
        self
    }

    /// Configure the selected provider/model's negotiated structured-output support.
    #[must_use]
    pub fn structured_output_support(mut self, support: NegotiatedFeatureSupport) -> Self {
        self.structured_output_support = Some(support);
        self
    }

    /// Configure the selected provider/model's structured-output execution shape.
    #[must_use]
    pub const fn structured_output_execution(
        mut self,
        execution: bcode_model::CapabilityExecution,
    ) -> Self {
        self.structured_output_execution = execution;
        self
    }

    /// Configure provider request context.
    #[must_use]
    pub fn provider_context(mut self, provider_context: ProviderRequestContext) -> Self {
        self.provider_context = provider_context;
        self
    }

    /// Configure one typed provider-specific request extension.
    ///
    /// The extension is scoped to its owning provider and serialized through the canonical model
    /// request. Providers reject extensions sent to the wrong provider or API surface.
    ///
    /// # Errors
    ///
    /// Returns an error when the extension cannot be serialized.
    pub fn provider_extension<E>(mut self, extension: &E) -> Result<Self>
    where
        E: ProviderRequestExtension,
    {
        self.provider_context
            .set_extension(extension)
            .map_err(|error| BcodeError::ProviderExtension(error.to_string()))?;
        Ok(self)
    }

    /// Configure the system prompt.
    #[must_use]
    pub fn system(mut self, system_prompt: impl Into<String>) -> Self {
        self.system_prompt = Some(system_prompt.into());
        self
    }

    /// Configure model parameters.
    #[must_use]
    pub fn parameters(mut self, parameters: ModelParameters) -> Self {
        self.parameters = parameters;
        self
    }

    /// Add one metadata key/value pair sent to providers.
    #[must_use]
    pub fn metadata(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.metadata.insert(key.into(), value.into());
        self
    }

    /// Configure turn timeout. The default is two minutes.
    #[must_use]
    pub const fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Configure maximum tool rounds. The default is 8.
    #[must_use]
    pub const fn max_tool_rounds(mut self, max_tool_rounds: u32) -> Self {
        self.max_tool_rounds = max_tool_rounds;
        self
    }

    /// Configure maximum consecutive semantically identical tool-call batches. The default is 2.
    #[must_use]
    pub const fn max_repeated_tool_batches(mut self, max_repeated_tool_batches: u32) -> Self {
        self.max_repeated_tool_batches = max_repeated_tool_batches;
        self
    }

    /// Stop a successful loop after a completed provider round when `condition` returns true.
    ///
    /// A stop on a tool-call round happens before tools execute. It is reported as
    /// [`AgentLoopTerminationReason::StopCondition`].
    #[must_use]
    pub fn stop_when(mut self, condition: impl AgentLoopStopCondition + 'static) -> Self {
        self.stop_condition = Some(AgentLoopStopPredicate::new(condition));
        self
    }

    /// Configure how inline tool handler failures affect provider/tool loops.
    #[must_use]
    pub const fn tool_failure_policy(mut self, policy: ToolFailurePolicy) -> Self {
        self.tool_failure_policy = policy;
        self
    }

    /// Configure provider-neutral model tool-choice behavior.
    #[must_use]
    pub fn tool_choice(mut self, choice: ToolChoice) -> Self {
        self.tool_choice = choice;
        self
    }

    /// Configure canonical tool batch scheduling and execution options.
    #[must_use]
    pub const fn execution_options(mut self, options: ToolExecutionOptions) -> Self {
        self.execution_options = options;
        self
    }

    /// Configure the invocation exchange broker.
    #[must_use]
    pub fn exchange_broker(mut self, broker: Arc<dyn InvocationExchangeBroker>) -> Self {
        self.invocation_capabilities = self.invocation_capabilities.with_exchange_broker(broker);
        self
    }

    /// Configure explicit renderer-free exchange behavior.
    #[must_use]
    pub fn headless_exchange_policy(mut self, policy: HeadlessExchangePolicy) -> Self {
        self.invocation_capabilities = self
            .invocation_capabilities
            .with_exchange_broker(Arc::new(policy));
        self
    }

    /// Configure the invocation input router.
    #[must_use]
    pub fn input_router(mut self, router: Arc<dyn InvocationInputRouter>) -> Self {
        self.invocation_capabilities = self.invocation_capabilities.with_input_router(router);
        self
    }

    /// Configure the nested invocation service router.
    #[must_use]
    pub fn service_router(mut self, router: Arc<dyn InvocationServiceRouter>) -> Self {
        self.invocation_capabilities = self.invocation_capabilities.with_service_router(router);
        self
    }

    /// Configure the invocation artifact sink.
    #[must_use]
    pub fn artifact_sink(mut self, sink: Arc<dyn InvocationArtifactSink>) -> Self {
        self.invocation_capabilities = self.invocation_capabilities.with_artifact_sink(sink);
        self
    }

    /// Configure the nonblocking scoped invocation event sink.
    #[must_use]
    pub fn invocation_event_sink(mut self, sink: Arc<dyn TurnEventSink>) -> Self {
        self.invocation_event_sink = sink;
        self
    }

    /// Configure neutral runtime-event persistence admission.
    #[must_use]
    pub fn event_persistence(mut self, persistence: Arc<dyn TurnEventPersistence>) -> Self {
        self.event_persistence = Some(persistence);
        self
    }

    /// Configure neutral runtime-event observability.
    #[must_use]
    pub fn event_observability(mut self, observability: Arc<dyn TurnEventObservability>) -> Self {
        self.event_observability = Some(observability);
        self
    }

    /// Configure the complete-batch authorization coordinator.
    ///
    /// It replaces the configured permission policy, which is then not consulted.
    #[must_use]
    pub fn authorization_coordinator(
        mut self,
        coordinator: Arc<dyn ToolAuthorizationCoordinator>,
    ) -> Self {
        self.authorization_coordinator = Some(coordinator);
        self
    }

    /// Configure a canonical tool invoker registry/adapter.
    #[must_use]
    pub fn tool_invoker(mut self, invoker: Arc<dyn ToolInvoker>) -> Self {
        self.tool_invoker = Some(invoker);
        self
    }

    /// Configure a provider factory used by the agent's default generation and streaming methods.
    #[must_use]
    pub fn provider_factory<F>(mut self, factory: F) -> Self
    where
        F: Fn() -> Box<dyn ModelProviderInvoker> + Send + Sync + 'static,
    {
        self.provider_factory = Some(Arc::new(factory));
        self
    }

    /// Configure provider retry, recovery, compaction, and request rebuilding policy.
    ///
    /// Custom planners disable response caching until [`Self::cache_routing_identity`] supplies a
    /// stable versioned identity for their effective routing behavior.
    #[must_use]
    pub fn provider_round_planner(mut self, planner: Arc<dyn ProviderRoundPlanner>) -> Self {
        self.provider_round_planner = planner;
        self.cache_routing_identity = None;
        self
    }

    /// Identify custom retry/fallback/routing behavior for safe response-cache keys.
    #[must_use]
    pub fn cache_routing_identity(mut self, identity: impl Into<String>) -> Self {
        self.cache_routing_identity = Some(identity.into());
        self
    }

    /// Configure bounded retry behavior for provider-originated failures.
    ///
    /// Replaces any planner set by [`Self::fallback_policy`] or
    /// [`Self::provider_round_planner`].
    #[must_use]
    pub fn retry_policy(mut self, policy: RetryPolicy) -> Self {
        self.provider_round_planner = Arc::new(policy);
        self.cache_routing_identity = Some(format!("retry:{policy:?}"));
        self
    }

    /// Configure ordered provider/model fallbacks for provider-originated failures.
    ///
    /// Replaces any planner set by [`Self::retry_policy`] or [`Self::provider_round_planner`].
    #[must_use]
    pub fn fallback_policy(mut self, policy: FallbackPolicy) -> Self {
        self.cache_routing_identity = Some(format!("fallback:{policy:?}"));
        self.provider_round_planner = Arc::new(policy);
        self
    }

    /// Register a typed inline SDK tool.
    ///
    /// The input schema is derived from `I`. Invocation arguments are decoded before the handler
    /// runs, and the `O` result is serialized for both model-visible text and structured consumers.
    /// Arguments that do not match go back to the model as an error tool result.
    #[must_use]
    pub fn typed_tool<I, O, F>(self, tool: TypedTool<I, O>, handler: F) -> Self
    where
        I: DeserializeOwned + schemars::JsonSchema + Send + 'static,
        O: Serialize + Send + 'static,
        F: Fn(I) -> std::result::Result<O, String> + Send + Sync + 'static,
    {
        let schema = tool.definition.input_schema.clone();
        self.inline_tool_with_policy(tool.definition, tool.policy_preparation, move |request| {
            let input = match decode_typed_tool_input(&schema, request.arguments)? {
                Ok(input) => input,
                Err(response) => return Ok(response),
            };
            let output = handler(input)?;
            typed_tool_success_response(output)
        })
    }

    /// Register an asynchronous typed tool with cancellation, progress, and per-call context.
    ///
    /// Application errors remain structured for consumers while only their explicit
    /// `model_message` is returned to the model.
    #[must_use]
    pub fn typed_tool_async<I, O, D, F, Fut>(self, tool: TypedTool<I, O>, handler: F) -> Self
    where
        I: DeserializeOwned + schemars::JsonSchema + Send + 'static,
        O: Serialize + Send + 'static,
        D: Serialize + Send + 'static,
        F: Fn(I, TypedToolContext<()>) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = std::result::Result<O, ToolApplicationError<D>>>
            + Send
            + 'static,
    {
        self.typed_tool_with_state(tool, Arc::new(()), handler)
    }

    /// Register an asynchronous typed tool with explicitly supplied application state.
    ///
    /// Input is validated against the generated schema before deserialization; arguments that do
    /// not match go back to the model as an error tool result. The handler gets
    /// canonical cancellation, ordered progress reporting, invocation identity, and read-only
    /// shared access to `state`.
    #[must_use]
    pub fn typed_tool_with_state<I, O, D, S, F, Fut>(
        self,
        tool: TypedTool<I, O>,
        state: Arc<S>,
        handler: F,
    ) -> Self
    where
        I: DeserializeOwned + schemars::JsonSchema + Send + 'static,
        O: Serialize + Send + 'static,
        D: Serialize + Send + 'static,
        S: Send + Sync + 'static,
        F: Fn(I, TypedToolContext<S>) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = std::result::Result<O, ToolApplicationError<D>>>
            + Send
            + 'static,
    {
        let schema = tool.definition.input_schema.clone();
        let handler = Arc::new(handler);
        self.scoped_inline_tool_with_policy(
            tool.definition,
            tool.policy_preparation,
            move |request, scope| {
                let state = Arc::clone(&state);
                let handler = Arc::clone(&handler);
                let schema = schema.clone();
                async move {
                    let input = match decode_typed_tool_input(&schema, request.arguments)? {
                        Ok(input) => input,
                        Err(response) => return Ok(response),
                    };
                    let context = TypedToolContext::new(scope, state);
                    match handler(input, context).await {
                        Ok(output) => typed_tool_success_response(output),
                        Err(error) => typed_tool_error_response(error),
                    }
                }
            },
        )
    }

    /// Register an explicitly read-only inline SDK tool.
    #[must_use]
    pub fn inline_tool<F>(self, definition: ToolDefinition, handler: F) -> Self
    where
        F: Fn(ToolInvocationDescriptor) -> std::result::Result<ToolInvocationResponse, String>
            + Send
            + Sync
            + 'static,
    {
        self.inline_tool_with_policy(definition, ToolPolicyPreparation::read_only(), handler)
    }

    /// Register an inline SDK tool with owner-produced policy preparation.
    ///
    /// The supplied definition is exposed to providers as a normal [`ToolDefinition`], while the
    /// handler executes in-process when the runtime routes a matching tool call.
    #[must_use]
    pub fn inline_tool_with_policy<F>(
        mut self,
        definition: ToolDefinition,
        preparation: ToolPolicyPreparation,
        handler: F,
    ) -> Self
    where
        F: Fn(ToolInvocationDescriptor) -> std::result::Result<ToolInvocationResponse, String>
            + Send
            + Sync
            + 'static,
    {
        let name = definition.name.clone();
        self.tool_catalog.insert(RegisteredTool::inline(definition));
        self.inline_tool_policy_preparations
            .insert(name.clone(), Arc::new(move |_request| preparation.clone()));
        self.inline_tool_handlers.insert(
            name,
            Arc::new(move |request, _scope| {
                let result = handler(request);
                Box::pin(async move { result })
            }),
        );
        self
    }

    /// Register an explicitly read-only asynchronous inline SDK tool.
    #[must_use]
    pub fn scoped_inline_tool<F, Fut>(self, definition: ToolDefinition, handler: F) -> Self
    where
        F: Fn(ToolInvocationDescriptor, InvocationScope) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = std::result::Result<ToolInvocationResponse, String>>
            + Send
            + 'static,
    {
        self.scoped_inline_tool_with_policy(definition, ToolPolicyPreparation::read_only(), handler)
    }

    /// Register an asynchronous inline SDK tool with owner-produced policy preparation.
    #[must_use]
    pub fn scoped_inline_tool_with_policy<F, Fut>(
        mut self,
        definition: ToolDefinition,
        preparation: ToolPolicyPreparation,
        handler: F,
    ) -> Self
    where
        F: Fn(ToolInvocationDescriptor, InvocationScope) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = std::result::Result<ToolInvocationResponse, String>>
            + Send
            + 'static,
    {
        let name = definition.name.clone();
        self.tool_catalog.insert(RegisteredTool::inline(definition));
        self.inline_tool_policy_preparations
            .insert(name.clone(), Arc::new(move |_request| preparation.clone()));
        self.inline_tool_handlers.insert(
            name,
            Arc::new(move |request, scope| Box::pin(handler(request, scope))),
        );
        self
    }

    /// Register a plugin-backed tool definition with routing metadata.
    #[must_use]
    pub fn plugin_tool(mut self, definition: ToolDefinition, plugin_id: impl Into<String>) -> Self {
        self.tool_catalog
            .insert(RegisteredTool::plugin(definition, plugin_id));
        self
    }

    /// Configure an application-owned response cache for non-streaming model requests.
    #[must_use]
    pub fn response_cache(mut self, cache: Arc<dyn ModelResponseCache>) -> Self {
        self.response_cache = Some(cache);
        self
    }

    /// Configure model request/response middleware.
    #[must_use]
    pub fn middleware(mut self, middleware: ModelMiddlewareStack) -> Self {
        self.middleware = middleware;
        self
    }

    /// Append one model request/response middleware layer.
    #[must_use]
    pub fn middleware_layer<M>(mut self, middleware: M) -> Self
    where
        M: ModelMiddleware + 'static,
    {
        self.middleware = self.middleware.layer(middleware);
        self
    }

    /// Configure hooks for model and tool calls.
    #[must_use]
    pub fn hooks(mut self, hooks: AgentHooks) -> Self {
        self.hooks = hooks;
        self
    }

    /// Add a hook that runs once before each generation, not before every provider round.
    #[must_use]
    pub fn on_before_model<F>(mut self, hook: F) -> Self
    where
        F: Fn(&ModelCallContext) -> Result<()> + Send + Sync + 'static,
    {
        self.hooks = self.hooks.on_before_model(hook);
        self
    }

    /// Add a hook that runs once after each successful generation, not after every provider round.
    #[must_use]
    pub fn on_after_model<F>(mut self, hook: F) -> Self
    where
        F: Fn(&ModelCallContext, &ModelCallOutcome) -> Result<()> + Send + Sync + 'static,
    {
        self.hooks = self.hooks.on_after_model(hook);
        self
    }

    /// Add a hook that runs before tool calls.
    #[must_use]
    pub fn on_before_tool<F>(mut self, hook: F) -> Self
    where
        F: Fn(&ToolCallContext) -> Result<()> + Send + Sync + 'static,
    {
        self.hooks = self.hooks.on_before_tool(hook);
        self
    }

    /// Add a hook that runs after tool calls that return a response, including error results.
    #[must_use]
    pub fn on_after_tool<F>(mut self, hook: F) -> Self
    where
        F: Fn(&ToolCallContext, &ToolCallOutcome) -> Result<()> + Send + Sync + 'static,
    {
        self.hooks = self.hooks.on_after_tool(hook);
        self
    }

    /// Restrict this agent to an exact set of tool names.
    ///
    /// This only narrows the tools enabled by the active agent profile; it cannot expose a tool
    /// disabled by that profile. It limits both the tools offered to the model and the tools that
    /// generation, streaming, and the direct tool execution methods run.
    #[must_use]
    pub fn restrict_tools(mut self, tools: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.tool_restriction = Some(tools.into_iter().map(Into::into).collect());
        self
    }

    /// Restrict this agent to inline tools whose policy preparation declares a web, read, or
    /// read-only operation.
    ///
    /// Plugin-backed tools are excluded, whatever their owners declare. This limits the same paths
    /// as [`Self::restrict_tools`].
    #[must_use]
    pub const fn read_only_tools(mut self) -> Self {
        self.read_only_tools = true;
        self
    }

    /// Configure the active agent/profile ID used by shared policy evaluation.
    ///
    /// This replaces any configured agent policy with the built-in default for this ID and
    /// discards a custom permission policy, so call it before other policy setters.
    #[must_use]
    pub fn agent_id(mut self, agent_id: impl Into<String>) -> Self {
        self.profile_id = agent_id.into();
        self.policy_config = bcode_agent_policy::agent_config(
            &bcode_agent_policy::default_config(),
            &self.profile_id,
        );
        self.custom_permission_policy = None;
        self
    }

    /// Configure the session ID used by shared policy evaluation.
    #[must_use]
    pub const fn session_id(mut self, session_id: SessionId) -> Self {
        self.session_id = session_id;
        self
    }

    /// Configure the working directory used by shared path-boundary policy evaluation and passed
    /// to tools.
    ///
    /// Use an absolute path: with `.`, no path counts as external, so an `external_directory`
    /// rule never asks or denies.
    #[must_use]
    pub fn cwd(mut self, cwd: impl Into<PathBuf>) -> Self {
        self.cwd = Some(cwd.into());
        self
    }

    /// Supply a caller-owned absolute root for tool artifacts.
    ///
    /// No directory is created by this setter. Tool execution rejects relative roots;
    /// tool owners remain responsible for confining artifact writes to this root.
    /// The caller owns retention and cleanup. By default no artifact root is supplied.
    #[must_use]
    pub fn tool_artifact_root(mut self, root: impl Into<PathBuf>) -> Self {
        self.tool_artifact_root = Some(root.into());
        self
    }

    /// Configure a resolved agent policy from the shared Bcode permission model.
    #[must_use]
    pub fn agent_config(mut self, config: AgentConfig) -> Self {
        self.policy_config = config;
        self.custom_permission_policy = None;
        self
    }

    /// Configure a resolved agent policy and ask callback from the shared Bcode permission model.
    #[must_use]
    pub fn agent_config_with_ask<F>(mut self, config: AgentConfig, callback: F) -> Self
    where
        F: Fn(&RuntimePermissionRequest, &EvaluateToolCallResponse) -> PermissionDecision
            + Send
            + Sync
            + 'static,
    {
        self.policy_config = config;
        self.permission_ask_callback = Some(ask_callback(callback));
        self.custom_permission_policy = None;
        self
    }

    /// Configure a multi-agent policy config from the shared Bcode permission model.
    #[must_use]
    pub fn agent_permission_config(mut self, config: &AgentPermissionConfig) -> Self {
        self.policy_config = bcode_agent_policy::agent_config(config, &self.profile_id);
        self.custom_permission_policy = None;
        self
    }

    /// Configure a multi-agent policy config and ask callback from the shared Bcode permission model.
    #[must_use]
    pub fn agent_permission_config_with_ask<F>(
        mut self,
        config: &AgentPermissionConfig,
        callback: F,
    ) -> Self
    where
        F: Fn(&RuntimePermissionRequest, &EvaluateToolCallResponse) -> PermissionDecision
            + Send
            + Sync
            + 'static,
    {
        self.policy_config = bcode_agent_policy::agent_config(config, &self.profile_id);
        self.permission_ask_callback = Some(ask_callback(callback));
        self.custom_permission_policy = None;
        self
    }

    /// Configure a callback used only when shared policy returns `ask`.
    #[must_use]
    pub fn on_permission_request<F>(mut self, callback: F) -> Self
    where
        F: Fn(&RuntimePermissionRequest, &EvaluateToolCallResponse) -> PermissionDecision
            + Send
            + Sync
            + 'static,
    {
        self.permission_ask_callback = Some(ask_callback(callback));
        self
    }

    /// Configure a custom permission policy implementation.
    ///
    /// It takes the place of the agent policy and ask callback. A later [`Self::agent_id`],
    /// [`Self::agent_config`], or other agent-policy setter discards it.
    #[must_use]
    pub fn custom_permission_policy<P>(mut self, policy: P) -> Self
    where
        P: PermissionPolicy + 'static,
    {
        self.custom_permission_policy = Some(Arc::new(policy));
        self
    }

    /// Discover plugin-backed tools from the configured embedded plugin runtime and register them.
    ///
    /// # Errors
    ///
    /// Returns an error when no plugin runtime is configured or a plugin tool service fails.
    #[cfg(feature = "embedded-plugins")]
    pub async fn discover_plugin_tools(mut self) -> Result<Self> {
        let plugins = self
            .plugins
            .clone()
            .ok_or(BcodeError::MissingPluginRuntime)?;
        let registry = plugins.registry().service_registry();
        let Some(providers) = registry.providers_for(bcode_tool::contract::INTERFACE_ID_STR) else {
            return Ok(self);
        };
        for plugin_id in providers {
            let list = plugins
                .invoke_endpoint_scoped::<bcode_tool::contract::client::ListToolsEndpoint>(
                    plugin_id,
                    &(),
                    bcode_plugin::PluginInvocationScope::Global,
                )
                .await
                .map_err(|error| BcodeError::ToolExecution(error.to_string()))?;
            for definition in list.tools {
                self.tool_catalog
                    .insert(RegisteredTool::plugin(definition, plugin_id.clone()));
            }
        }
        Ok(self)
    }

    fn permission_policy(&self) -> Arc<dyn PermissionPolicy> {
        self.custom_permission_policy.clone().unwrap_or_else(|| {
            Arc::new(
                AgentPermissionPolicy::new(self.policy_config.clone())
                    .with_working_directory(self.cwd.clone().unwrap_or_else(|| PathBuf::from(".")))
                    .with_ask_callback(self.permission_ask_callback.clone()),
            )
        })
    }

    /// Build the agent.
    #[must_use]
    pub fn build(self) -> Agent {
        let permission_policy = self.permission_policy();
        let invocation_event_sink: Arc<dyn TurnEventSink> =
            if self.event_persistence.is_some() || self.event_observability.is_some() {
                let mut sink = HostTurnEventSink::new(Arc::clone(&self.invocation_event_sink));
                if let Some(persistence) = self.event_persistence.clone() {
                    sink = sink.with_persistence(persistence);
                }
                if let Some(observability) = self.event_observability.clone() {
                    sink = sink.with_observability(observability);
                }
                Arc::new(sink)
            } else {
                Arc::clone(&self.invocation_event_sink)
            };
        Agent {
            runtime: self.runtime,
            name: self.name,
            profile_id: self.profile_id,
            session_id: self.session_id,
            cwd: self.cwd,
            tool_artifact_root: self.tool_artifact_root,
            provider_plugin_id: self.provider_plugin_id,
            model_id: self.model_id.unwrap_or_default(),
            selection_provenance: self.selection_provenance,
            registration_source: self.registration_source,
            model_metadata_source: self.model_metadata_source,
            model_pricing: self.model_pricing,
            structured_output_execution: self.structured_output_execution,
            structured_output_support: self.structured_output_support,
            provider_context: self.provider_context,
            system_prompt: self.system_prompt,
            parameters: self.parameters,
            metadata: self.metadata,
            timeout: self.timeout,
            max_tool_rounds: self.max_tool_rounds,
            max_repeated_tool_batches: self.max_repeated_tool_batches,
            stop_condition: self.stop_condition,
            execution_options: self.execution_options,
            tool_choice: self.tool_choice,
            parallel_tool_capabilities: self.parallel_tool_capabilities,
            tool_failure_policy: self.tool_failure_policy,
            invocation_capabilities: self.invocation_capabilities,
            invocation_event_sink,
            authorization_coordinator: self.authorization_coordinator,
            tool_invoker: self.tool_invoker,
            provider_factory: self.provider_factory,
            provider_round_planner: self.provider_round_planner,
            cache_routing_identity: self.cache_routing_identity,
            tool_catalog: self.tool_catalog,
            inline_tool_handlers: self.inline_tool_handlers,
            inline_tool_policy_preparations: self.inline_tool_policy_preparations,
            hooks: self.hooks,
            middleware: self.middleware,
            response_cache: self.response_cache,
            policy_config: self.policy_config,
            tool_restriction: self.tool_restriction,
            read_only_tools: self.read_only_tools,
            permission_policy,
            #[cfg(feature = "embedded-plugins")]
            provider: self.provider,
            #[cfg(feature = "embedded-plugins")]
            plugins: self.plugins,
        }
    }
}

/// Request for text generation.
///
/// No method of this crate accepts it; use [`GenerateTextBuilder`].
#[derive(Debug, Clone)]
pub struct GenerateTextRequest {
    /// User prompt.
    pub prompt: String,
}

/// One normalized step in a completed multi-step generation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum GenerationStep {
    /// One provider model round, including accumulated text/reasoning and its latest usage.
    Model {
        /// Zero-based provider round.
        round: u32,
        /// Assistant text emitted during this model round.
        text: String,
        /// Lossy compatibility projection of reasoning emitted during this model round.
        /// Distinct structured parts are separated by blank lines.
        reasoning: String,
        /// Provider-neutral reasoning operations emitted during this model round.
        #[serde(default)]
        reasoning_events: Vec<ReasoningActivityEvent>,
        /// Latest token usage emitted during this model round.
        usage: Option<TokenUsage>,
        /// Ordered non-content runtime metadata emitted during this model round.
        metadata: Vec<AgentEvent>,
    },
    /// A complete model-requested tool call.
    ToolCall {
        /// Zero-based provider round that requested the call.
        round: u32,
        /// Provider-supplied tool call.
        call: ToolCall,
    },
    /// A model-visible tool result produced by the runtime.
    ToolResult {
        /// Zero-based provider round that requested the tool.
        round: u32,
        /// Tool result sent back to the provider.
        result: ToolResult,
    },
    /// Final completed response summary.
    FinalResponse {
        /// Assistant text of the last provider round.
        text: String,
        /// Provider-reported stop reason.
        stop_reason: Option<StopReason>,
        /// Why the successful loop stopped.
        termination_reason: AgentLoopTerminationReason,
        /// Total generation latency in milliseconds.
        latency_ms: u64,
    },
}

/// Response from text generation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GenerateTextResponse {
    /// Assistant text of the last provider round.
    ///
    /// Text of earlier rounds is in `steps`.
    pub text: String,
    /// Ordered normalized model/tool/final steps.
    pub steps: Vec<GenerationStep>,
    /// Response-cache provenance. Cached usage remains historical provider usage.
    #[serde(default)]
    pub cache_status: ModelResponseCacheStatus,
    /// Runtime response containing metadata and events.
    pub runtime: AgentTurnResponse,
}

impl GenerateTextResponse {
    /// Return aggregate provider-reported usage across all completed provider rounds.
    ///
    /// This is `None` when the provider supplied no usage. Rounds that report no usage at all are
    /// left out of the sums; a bucket is `None` when any round that did report usage omitted it.
    /// Estimated values are never mixed into this provider-reported aggregate.
    #[must_use]
    pub const fn usage(&self) -> Option<&TokenUsage> {
        self.runtime.usage.as_ref()
    }

    /// Estimate total turn cost by pricing every provider round independently.
    ///
    /// This helper applies the caller-supplied tariff to every round; it is not the canonical
    /// mixed-model session ledger. Callers with different round tariffs must retain per-request
    /// pricing. The returned value retains currency and pricing-source provenance. `None` means complete
    /// reported usage and pricing coverage were unavailable; it never means zero cost.
    #[must_use]
    pub fn estimated_cost(&self, pricing: &ModelPricingInfo) -> Option<ModelCostEstimate> {
        let round_estimates = self
            .steps
            .iter()
            .filter_map(|step| match step {
                GenerationStep::Model { usage, .. } => Some(
                    usage
                        .as_ref()
                        .and_then(|usage| pricing.estimate_cost(usage)),
                ),
                _ => None,
            })
            .collect::<Option<Vec<_>>>()?;
        if round_estimates.is_empty() {
            return pricing.estimate_cost(self.usage()?);
        }
        let currency = round_estimates.first()?.currency.clone();
        if round_estimates
            .iter()
            .any(|estimate| estimate.currency != currency || estimate.source != pricing.source)
        {
            return None;
        }
        Some(ModelCostEstimate {
            currency,
            total_micros: round_estimates.iter().try_fold(0_u64, |total, estimate| {
                total.checked_add(estimate.total_micros)
            })?,
            components: round_estimates
                .into_iter()
                .flat_map(|estimate| estimate.components)
                .collect(),
            source: pricing.source,
            revision: pricing.revision.clone(),
        })
    }
}

impl From<AgentTurnResponse> for GenerateTextResponse {
    fn from(runtime: AgentTurnResponse) -> Self {
        Self {
            text: runtime.text.clone(),
            steps: generation_steps(&runtime),
            cache_status: ModelResponseCacheStatus::Bypassed,
            runtime,
        }
    }
}

struct GenerationModelRound {
    round: u32,
    started: bool,
    text: String,
    reasoning: String,
    reasoning_events: Vec<ReasoningActivityEvent>,
    usage: Option<TokenUsage>,
    metadata: Vec<AgentEvent>,
}

fn flush_generation_model(steps: &mut Vec<GenerationStep>, model: &mut GenerationModelRound) {
    if model.started {
        steps.push(GenerationStep::Model {
            round: model.round,
            text: std::mem::take(&mut model.text),
            reasoning: if model.reasoning_events.is_empty() {
                std::mem::take(&mut model.reasoning)
            } else {
                project_reasoning_text(&model.reasoning_events)
            },
            reasoning_events: std::mem::take(&mut model.reasoning_events),
            usage: model.usage.take(),
            metadata: std::mem::take(&mut model.metadata),
        });
        model.started = false;
    }
}

fn flush_generation_calls(
    steps: &mut Vec<GenerationStep>,
    model: &mut GenerationModelRound,
    calls: &mut Vec<ToolCall>,
) {
    flush_generation_model(steps, model);
    steps.extend(
        std::mem::take(calls)
            .into_iter()
            .map(|call| GenerationStep::ToolCall {
                round: model.round,
                call,
            }),
    );
}

fn generation_steps(runtime: &AgentTurnResponse) -> Vec<GenerationStep> {
    let mut steps = Vec::new();
    let mut pending_tool_calls = Vec::new();
    let mut model = GenerationModelRound {
        round: 0,
        started: false,
        text: String::new(),
        reasoning: String::new(),
        reasoning_events: Vec::new(),
        usage: None,
        metadata: Vec::new(),
    };
    for event in &runtime.events {
        match event {
            AgentEvent::TurnStarted => {
                if !model.started {
                    model.round = steps
                        .iter()
                        .filter_map(|step| match step {
                            GenerationStep::Model { round, .. } => Some(round.saturating_add(1)),
                            _ => None,
                        })
                        .max()
                        .unwrap_or_default();
                    model.started = true;
                }
            }
            AgentEvent::Output { event, .. } => {
                use bcode_model::ProviderOutputEvent;
                model.started = true;
                match event {
                    ProviderOutputEvent::TextDelta { text } => model.text.push_str(text),
                    ProviderOutputEvent::ReasoningActivity { event } => {
                        model.reasoning_events.push(event.clone());
                    }
                    ProviderOutputEvent::ToolCallFinished { call } => {
                        pending_tool_calls.push(call.clone());
                    }
                    ProviderOutputEvent::ToolCallStarted { .. }
                    | ProviderOutputEvent::ToolCallDelta { .. } => {}
                }
            }
            AgentEvent::StructuredOutputFinalizationStarted => {
                flush_generation_model(&mut steps, &mut model);
            }
            AgentEvent::TextDelta(delta) => {
                model.started = true;
                model.text.push_str(delta);
            }
            AgentEvent::ReasoningDelta(delta) => {
                model.started = true;
                model.reasoning.push_str(delta);
            }
            AgentEvent::ReasoningActivity(event) => {
                model.started = true;
                model.reasoning_events.push(event.clone());
            }
            AgentEvent::Usage(usage) => {
                model.started = true;
                model.usage = Some(usage.clone());
            }
            AgentEvent::ToolCallFinished(call) => {
                model.started = true;
                pending_tool_calls.push(call.clone());
            }
            AgentEvent::ToolResult(result) => {
                // Provider usage commonly arrives after tool-call assembly. Flush only
                // when execution begins, not when arguments finish streaming.
                flush_generation_calls(&mut steps, &mut model, &mut pending_tool_calls);
                steps.push(GenerationStep::ToolResult {
                    round: model.round,
                    result: result.clone(),
                });
            }
            event @ (AgentEvent::ExactRequestInputTokens(_)
            | AgentEvent::RequestProjection(_)
            | AgentEvent::ContextCompacted
            | AgentEvent::ProviderMetadata { .. }
            | AgentEvent::RetryScheduled { .. }
            | AgentEvent::Warning(_)
            | AgentEvent::ProviderError { .. }) => {
                model.started = true;
                model.metadata.push(event.clone());
            }
            AgentEvent::ToolCallStarted { .. }
            | AgentEvent::ToolCallDelta { .. }
            | AgentEvent::Finished { .. }
            | AgentEvent::Cancelled => {}
        }
    }
    flush_generation_calls(&mut steps, &mut model, &mut pending_tool_calls);
    steps.push(GenerationStep::FinalResponse {
        text: runtime.text.clone(),
        stop_reason: runtime.stop_reason,
        termination_reason: runtime.termination_reason,
        latency_ms: runtime.latency_ms,
    });
    steps
}

#[cfg(all(test, feature = "config"))]
mod configured_model_options_tests {
    use super::*;

    #[test]
    fn configuration_fingerprint_detects_effective_changes_without_exposing_contents() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("config.toml");
        let original = "[model]\nprovider_plugin_id = 'bcode.openai-compatible'\nmodel_id = 'test-model'\n[auth.profiles.account]\nbackend = 'env'\nprovider_id = 'openai'\nowner_plugin_id = 'bcode.openai-compatible'\nscheme = 'api_key'\n";
        std::fs::write(&path, original).unwrap();
        let mut options = ConfiguredModelOptions {
            config_path: Some(path.clone()),
            ..Default::default()
        };
        let fingerprint = options.configuration_fingerprint().unwrap();
        assert_eq!(fingerprint.len(), 64);
        assert_eq!(fingerprint, options.configuration_fingerprint().unwrap());
        options.model = Some("another-model".into());
        assert_ne!(fingerprint, options.configuration_fingerprint().unwrap());
        options.model = None;
        options.auth_profile = Some("account".into());
        options
            .settings
            .insert("openai.base_url".into(), "https://example.com".into());
        assert_ne!(fingerprint, options.configuration_fingerprint().unwrap());
        options.settings.clear();
        std::fs::write(&path, original.replace("test-model", "changed-model")).unwrap();
        assert_ne!(fingerprint, options.configuration_fingerprint().unwrap());
    }

    #[test]
    fn explicit_file_uses_central_profiles_aliases_and_normalized_metadata() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("arbitrary-connection-name.toml");
        std::fs::write(
            &path,
            r#"
[model]
profile = "primary"
[model.profiles.primary]
provider_plugin_id = "bcode.openai-compatible"
model_id = "unknown-configured-model"
auth_profile = "account"
[model.aliases.short]
provider_plugin_id = "bcode.openai-compatible"
model_id = "alias-target"
[auth.profiles.account]
backend = "env"
provider_id = "openai"
owner_plugin_id = "bcode.openai-compatible"
scheme = "api_key"
"#,
        )
        .unwrap();
        let mut options = ConfiguredModelOptions {
            config_path: Some(path),
            ..Default::default()
        };
        let discovery = options.discover().unwrap();
        assert_eq!(discovery.model.as_deref(), Some("unknown-configured-model"));
        assert_eq!(discovery.profile.as_deref(), Some("primary"));
        let expected = bcode_model_catalog::ModelCatalog::load_bundled()
            .unwrap()
            .provider_models_as_model_info("openai");
        assert_ne!(expected, [] as [bcode_model::ModelInfo; 0]);
        for model in expected {
            assert!(
                discovery
                    .models
                    .iter()
                    .any(|item| item.model_id == model.model_id
                        && item.capabilities == model.capabilities)
            );
        }
        options.model = Some("short".into());
        assert_eq!(
            options.discover().unwrap().model.as_deref(),
            Some("alias-target")
        );
        options.profile = Some("missing".into());
        assert!(options.discover().is_err());
    }

    #[test]
    fn explicit_auth_reference_replaces_pool_and_rejects_oauth_endpoint_redirection() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("connection.toml");
        std::fs::write(
            &path,
            r#"
[model]
profile = "primary"
[model.profiles.primary]
provider_plugin_id = "bcode.openai-compatible"
model_id = "configured-model"
auth_pool = "accounts"
[auth.pools.accounts]
profiles = ["subscription"]
[auth.profiles.subscription]
backend = "env"
provider_id = "openai"
owner_plugin_id = "bcode.openai-compatible"
scheme = "chatgpt"
[auth.profiles.key]
backend = "env"
provider_id = "openai"
owner_plugin_id = "bcode.openai-compatible"
scheme = "api_key"
"#,
        )
        .unwrap();
        let mut options = ConfiguredModelOptions {
            config_path: Some(path),
            auth_profile: Some("key".into()),
            ..Default::default()
        };
        let config = options.load().unwrap();
        let selection = options.selection(&config);
        assert_eq!(selection.auth_profile.as_deref(), Some("key"));
        assert!(selection.auth_pool.is_none());
        options
            .settings
            .insert("openai.base_url".into(), "https://custom.example/v1".into());
        assert!(options.discover().is_ok());
        options.auth_profile = Some("subscription".into());
        assert!(options.discover().is_err());
        options.auth_profile = None;
        assert!(options.discover().is_err());
        options.auth_profile = Some("none".into());
        assert!(options.discover().is_err());
        options.auth_profile = Some("missing".into());
        assert!(options.discover().is_err());
    }

    #[test]
    fn explicit_runtime_account_uses_canonical_metadata_and_rejects_foreign_or_missing_accounts() {
        const CHILD: &str = "BCODE_SDK_RUNTIME_ACCOUNT_TEST";
        if let Some(path) = std::env::var_os(CHILD) {
            let mut options = ConfiguredModelOptions {
                config_path: Some(path.into()),
                auth_profile: Some("runtime-account".into()),
                ..Default::default()
            };
            assert!(options.discover().is_ok());
            options.auth_profile = Some("foreign-account".into());
            assert!(options.discover().is_err());
            options.auth_profile = Some("missing-account".into());
            assert!(options.discover().is_err());
            options.auth_profile = Some("runtime-account".into());
            options.settings.insert(
                "openai.base_url".into(),
                "https://untrusted.example/v1".into(),
            );
            assert!(options.discover().is_err());
            return;
        }
        let directory = tempfile::tempdir().unwrap();
        let config = directory.path().join("config.toml");
        std::fs::write(
            &config,
            "[model]\nprovider_plugin_id = 'bcode.openai-compatible'\nmodel_id = 'fixture-model'\n",
        )
        .unwrap();
        let profile = bcode_config::RuntimeAuthProfile {
            provider_id: "openai".into(),
            owner_plugin_id: "bcode.openai-compatible".into(),
            backend: "sshenv".into(),
            scheme: "oauth".into(),
            storage_profile: "unused-test-account".into(),
            vault: directory.path().join("nonexistent-vault"),
            map: BTreeMap::new(),
            device_seal: None,
        };
        let mut foreign = profile.clone();
        foreign.owner_plugin_id = "foreign.plugin".into();
        let registry = bcode_config::RuntimeAuthSubscriptions {
            profiles: BTreeMap::from([
                ("runtime-account".into(), profile),
                ("foreign-account".into(), foreign),
            ]),
            ..Default::default()
        };
        let registry_path = directory.path().join("subscriptions.json");
        std::fs::write(&registry_path, serde_json::to_vec(&registry).unwrap()).unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "configured_model_options_tests::explicit_runtime_account_uses_canonical_metadata_and_rejects_foreign_or_missing_accounts", "--nocapture"])
            .env(CHILD, config)
            .env("BCODE_AUTH_SUBSCRIPTIONS", registry_path)
            .status().unwrap();
        assert!(status.success());
    }

    #[test]
    fn unsupported_external_configuration_fails_secret_safe_without_inference() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("invalid.toml");
        std::fs::write(&path, "invalid = [SECRET_DO_NOT_EXPOSE").unwrap();
        let error = ConfiguredModelOptions {
            config_path: Some(path),
            ..Default::default()
        }
        .discover()
        .unwrap_err();
        assert!(!error.to_string().contains("SECRET_DO_NOT_EXPOSE"));
        let options = ConfiguredModelOptions {
            config_path: Some("https://example.invalid/config.toml".into()),
            ..Default::default()
        };
        assert!(options.discover().is_err());
        let options = ConfiguredModelOptions {
            config_path: Some(directory.path().join("missing.toml")),
            ..Default::default()
        };
        assert!(options.discover().is_err());
    }
}

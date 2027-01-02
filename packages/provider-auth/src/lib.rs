#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Generic provider authentication materialization.
//!
//! This crate resolves declarative `auth.profiles.*` config into semantic auth
//! material for provider plugins, plus compatibility env values for providers
//! that still consume environment-shaped credentials.

pub mod account_routing;
pub mod auth_pool_routing;
pub mod auth_pool_state;
pub mod custody_storage;
pub mod discovery;
pub mod enrollment;
pub mod external_auth;
pub mod interactive;
pub mod lifecycle;
pub mod machine_sign_ins;
pub mod managed;
pub mod managed_pool;
#[cfg(target_os = "macos")]
pub mod native_device;
pub mod operations;
pub mod pool_reconciliation;
/// Verified restart credential materialization.
pub mod recovery;
pub mod security;
pub mod session_routing;
pub mod startup;
pub mod store;

/// Load portable auth-pool status without exposing configuration diagnostics.
///
/// # Errors
/// Returns a normalized configuration failure when effective configuration cannot load.
pub fn list_auth_pools() -> Result<
    Vec<bcode_provider_auth_models::AuthPoolSummary>,
    bcode_provider_auth_models::AuthPoolOperationError,
> {
    let config = bcode_config::load_config()
        .map_err(|_| bcode_provider_auth_models::AuthPoolOperationError::Configuration)?;
    Ok(auth_pool_summaries(&config))
}

/// Apply an interactive preference without exposing storage paths or private diagnostics.
///
/// # Errors
/// Returns a normalized preference failure for invalid pool/profile or user-state write failure.
pub fn apply_auth_pool_preference(
    request: &bcode_provider_auth_models::SetAuthPoolPreferenceRequest,
) -> Result<(), bcode_provider_auth_models::AuthPoolOperationError> {
    set_auth_pool_preference(&request.pool, request.profile.as_deref())
        .map(|_| ())
        .map_err(|_| bcode_provider_auth_models::AuthPoolOperationError::Preference)
}

/// Return portable, secret-free summaries for all configured or runtime auth pools.
///
/// Runtime pools are left out when a context is active.
#[must_use]
pub fn auth_pool_summaries(
    config: &bcode_config::BcodeConfig,
) -> Vec<bcode_provider_auth_models::AuthPoolSummary> {
    let registry = if config.active_context.is_some() {
        bcode_config::RuntimeAuthSubscriptions::default()
    } else {
        bcode_config::load_runtime_auth_subscriptions()
    };
    auth_pool_summaries_with_subscriptions(config, &registry)
}

/// Return secret-free pool details from an already-authorized configuration and registry snapshot.
///
/// Cooldowns are still read from the shared auth-pool state file.
#[must_use]
pub fn auth_pool_summaries_with_subscriptions(
    config: &bcode_config::BcodeConfig,
    registry: &bcode_config::RuntimeAuthSubscriptions,
) -> Vec<bcode_provider_auth_models::AuthPoolSummary> {
    let state = auth_pool_state::load_state();
    let selected = config.resolved_model_selection();
    let names = config
        .auth
        .pools
        .keys()
        .chain(registry.pools.keys())
        .cloned()
        .collect::<BTreeSet<_>>();
    names
        .into_iter()
        .map(|pool| {
            let order = bcode_config::effective_auth_pool_order(
                config,
                registry,
                &pool,
                (selected.auth_pool.as_deref() == Some(pool.as_str()))
                    .then_some(selected.auth_profile.as_deref())
                    .flatten(),
            );
            let declared = config.auth.pools.get(&pool);
            let runtime = registry.pools.get(&pool);
            let source = match order.preference_source.as_deref() {
                Some("interactive_state") => {
                    Some(bcode_provider_auth_models::AuthPoolPreferenceSource::InteractiveState)
                }
                Some("declarative") => {
                    Some(bcode_provider_auth_models::AuthPoolPreferenceSource::Declarative)
                }
                Some("selected_profile") => {
                    Some(bcode_provider_auth_models::AuthPoolPreferenceSource::SelectedProfile)
                }
                Some("pool_order") => {
                    Some(bcode_provider_auth_models::AuthPoolPreferenceSource::PoolOrder)
                }
                _ => None,
            };
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |duration| duration.as_secs());
            let profiles = order
                .profiles
                .iter()
                .map(|profile| {
                    let cooldown_until_unix = state
                        .entries
                        .get(&format!("{pool}/{profile}"))
                        .map(|entry| entry.cooldown_until_unix)
                        .filter(|until| *until > now);
                    bcode_provider_auth_models::AuthPoolProfileSummary {
                        profile: profile.clone(),
                        preferred: order.preferred_profile.as_deref() == Some(profile.as_str()),
                        cooldown: cooldown_until_unix.is_some(),
                        cooldown_until_unix,
                    }
                })
                .collect();
            bcode_provider_auth_models::AuthPoolSummary {
                automatic_group: declared
                    .and_then(|pool| pool.automatic_group.clone())
                    .or_else(|| runtime.and_then(|pool| pool.automatic_group.clone())),
                schema_version: bcode_provider_auth_models::AUTH_POOL_SCHEMA_VERSION,
                pool: pool.clone(),
                provider_plugin_id: declared
                    .and_then(|entry| entry.provider_plugin_id.clone())
                    .or_else(|| runtime.and_then(|entry| entry.provider_plugin_id.clone())),
                strategy: declared.map_or_else(
                    || "failover".to_owned(),
                    |entry| match entry.strategy {
                        bcode_config::AuthPoolStrategy::Failover => "failover".to_owned(),
                        bcode_config::AuthPoolStrategy::RoundRobin => "round_robin".to_owned(),
                    },
                ),
                preferred_profile: order.preferred_profile,
                preference_source: source,
                profiles,
                degraded_reason: order.degraded_reason,
            }
        })
        .collect()
}

/// Persist or clear an interactive auth-pool preference.
///
/// # Errors
///
/// Returns an error when the pool/profile is unknown, configuration or user state cannot be
/// read, or user state cannot be written.
pub fn set_auth_pool_preference(
    pool: &str,
    profile: Option<&str>,
) -> Result<PathBuf, bcode_config::ConfigError> {
    let path = bcode_config::set_runtime_auth_pool_preference(pool, profile)?;
    auth_pool_state::clear_pool_routing_cursor(Some(pool));
    Ok(path)
}

/// Update an auth-pool preference and routing cursor in caller-owned state.
///
/// No ambient configuration or filesystem access occurs. The caller owns persistence
/// of both values; this operation does not claim an atomic durable commit.
///
/// # Errors
///
/// Returns an error when the pool/profile is invalid, leaving both values unchanged.
pub fn update_auth_pool_preference(
    config: &bcode_config::BcodeConfig,
    subscriptions: &mut bcode_config::RuntimeAuthSubscriptions,
    routing: &mut auth_pool_state::AuthPoolState,
    pool: &str,
    profile: Option<&str>,
) -> Result<(), bcode_config::ConfigError> {
    bcode_config::update_runtime_auth_pool_preference(config, subscriptions, pool, profile)?;
    if let Some(entry) = routing.pools.get_mut(pool) {
        entry.last_selected_profile = None;
    }
    Ok(())
}

use std::time::{SystemTime, UNIX_EPOCH};

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

/// Request for resolving a provider request context from model and auth config.
#[derive(Debug, Clone)]
pub struct ProviderRequestContextResolution<'a> {
    pub config: &'a bcode_config::BcodeConfig,
    pub selection: bcode_config::ResolvedModelSelection,
}

/// Resolve model selection plus auth profile/pool config into provider request context.
///
/// This is the canonical host-side materialization path for provider auth. Callers should pass the
/// returned context to provider plugins instead of asking plugins to rediscover config profiles.
#[must_use]
pub fn resolve_provider_request_context(
    request: ProviderRequestContextResolution<'_>,
) -> bcode_model::ProviderRequestContext {
    if request.selection.external_auth_binding.is_some() {
        // Carry the routing recipe only; the serving daemon acquires the approved document
        // at dispatch. Never fall back to profile, pool, or ambient authentication.
        return external_auth::recipe(&request.selection);
    }
    match startup::resolve_remembered_environment(request.config, &request.selection) {
        Ok(Some(context)) => return context,
        Err(_) => return bcode_model::ProviderRequestContext {
            settings: request.selection.settings,
            auth_profile: Some("environment".to_owned()),
            auth: Some(bcode_model::ProviderAuthContext {
                profile: Some("environment".to_owned()),
                backend: Some("environment".to_owned()),
                diagnostics: vec![bcode_model::ProviderAuthDiagnostic {
                    severity: "error".to_owned(),
                    code: "startup_environment_unavailable".to_owned(),
                    remediation: Some("Reconnect the selected launch environment credential".to_owned()),
                    message: "Selected launch environment credential is unavailable; no alternate source was selected".to_owned(),
                }],
                ..Default::default()
            }),
            ..Default::default()
        },
        Ok(None) => {}
    }
    resolve_provider_request_context_with_registry_loader(
        request,
        bcode_config::load_runtime_auth_subscriptions,
    )
}

/// A secret-safe explanation of why [`try_resolve_provider_request_context`] refused a selection.
///
/// Resolution reports refusals with fixed guidance naming only configured identifiers: the
/// pool or profile that is missing, empty, unresolved, or owned by a different provider, or the
/// automatic pools that conflict. Those reasons are returned as-is. Unreadable runtime metadata
/// is described by its path and I/O error kind only, so no file contents are repeated.
#[must_use]
pub fn selection_failure_reason(error: &bcode_config::ConfigError) -> String {
    match error {
        bcode_config::ConfigError::Composition { message } => message.clone(),
        bcode_config::ConfigError::Io { path, source } => format!(
            "Runtime authentication metadata at {} could not be read ({}).",
            path.display(),
            source.kind()
        ),
        other => format!("Configuration is invalid: {other}."),
    }
}

/// Resolve request authentication without treating damaged runtime metadata as empty state.
///
/// Registry access is required only for a pool or a profile absent from declarative config.
///
/// # Errors
/// Returns a configuration error before credential materialization if required runtime
/// metadata is unreadable, oversized, malformed, or unsupported, or if the selected account
/// or pool is missing, inconsistent, or owned by another provider. A remembered launch
/// environment selection that cannot be resolved is also an error. External selections return
/// their credential-free recipe; [`external_auth::ExternalAuthStore::resolve_dispatch`]
/// acquires them at dispatch.
pub fn try_resolve_provider_request_context(
    request: ProviderRequestContextResolution<'_>,
) -> Result<bcode_model::ProviderRequestContext, bcode_config::ConfigError> {
    if request.selection.external_auth_binding.is_some() {
        return Ok(external_auth::recipe(&request.selection));
    }
    if let Some(context) =
        startup::resolve_remembered_environment(request.config, &request.selection)?
    {
        return Ok(context);
    }
    try_resolve_with_registry_loader(request, bcode_config::try_load_runtime_auth_subscriptions)
}

/// Resolve exactly one profile for a provider-owned, non-generation operation.
///
/// This uses canonical credential materialization without inheriting the active
/// model selection, auth pool, or fallback candidates. It does not refresh tokens
/// or establish verified remote account identity. Missing or unreadable credentials are not
/// an error: `auth.credentials` is then incomplete or empty.
///
/// # Errors
/// Returns a normalized error for blank selection, unverifiable ownership, a missing
/// profile, or invalid configuration/runtime metadata.
pub fn resolve_explicit_profile_context(
    config: &bcode_config::BcodeConfig,
    provider_plugin_id: &str,
    profile: &str,
) -> Result<bcode_model::ProviderRequestContext, &'static str> {
    if provider_plugin_id.trim().is_empty() || profile.trim().is_empty() {
        return Err("an explicit provider and auth profile are required");
    }
    // Non-generation operations must not inherit the legacy allowance for
    // unowned declarative credentials. Reject before any materialization.
    if let Some(declared) = config.auth.profiles.get(profile)
        && (declared.owner_plugin_id.as_deref() != Some(provider_plugin_id)
            || declared
                .provider_id
                .as_deref()
                .is_none_or(|id| id.trim().is_empty()))
    {
        return Err("selected auth profile ownership cannot be verified");
    }
    let context = try_resolve_provider_request_context(ProviderRequestContextResolution {
        config,
        selection: bcode_config::ResolvedModelSelection {
            provider_plugin_id: Some(provider_plugin_id.to_owned()),
            auth_profile: Some(profile.to_owned()),
            ..Default::default()
        },
    })
    .map_err(|_| "selected auth profile configuration is unavailable")?;
    if context.auth_pool.is_some()
        || !context.auth_candidates.is_empty()
        || context.auth_profile.as_deref() != Some(profile)
        || context
            .auth
            .as_ref()
            .and_then(|auth| auth.profile.as_deref())
            != Some(profile)
    {
        return Err("selected auth profile could not be resolved");
    }
    Ok(context)
}

/// Resolve one explicit profile's provider identity without materializing credentials.
///
/// Declarative profiles take precedence over runtime registrations. Context-scoped selections
/// never consult global runtime metadata, and conflicting legacy pool members fail closed.
///
/// # Errors
/// Returns a secret-safe error for missing, ambiguous, foreign, or unverifiable metadata.
pub fn resolve_owned_profile_metadata(
    config: &bcode_config::BcodeConfig,
    owner_plugin_id: &str,
    profile: &str,
) -> Result<ResolvedAuthProfile, &'static str> {
    if owner_plugin_id.trim().is_empty() || profile.trim().is_empty() {
        return Err("an explicit provider and auth profile are required");
    }
    let name = context_profile_name(config, "", Some(profile))
        .map_err(|_| "selected auth profile ownership cannot be verified")?;
    let name = name.as_deref().unwrap_or(profile);
    let runtime = if config.auth.profiles.contains_key(name) || config.active_context.is_some() {
        bcode_config::RuntimeAuthSubscriptions::default()
    } else {
        bcode_config::try_load_runtime_auth_subscriptions()
            .map_err(|_| "selected auth profile configuration is unavailable")?
    };
    resolve_owned_profile_metadata_with(config, &runtime, owner_plugin_id, name)
}

fn resolve_owned_profile_metadata_with(
    config: &bcode_config::BcodeConfig,
    runtime: &bcode_config::RuntimeAuthSubscriptions,
    owner_plugin_id: &str,
    profile: &str,
) -> Result<ResolvedAuthProfile, &'static str> {
    if owner_plugin_id.trim().is_empty() || profile.trim().is_empty() {
        return Err("an explicit provider and auth profile are required");
    }
    let provider_id = config
        .auth
        .profiles
        .get(profile)
        .map_or_else(
            || {
                if config.active_context.is_some() {
                    None
                } else {
                    runtime.profiles.get(profile).map_or_else(
                        || {
                            runtime
                                .pools
                                .values()
                                .flat_map(|pool| &pool.profiles)
                                .find(|member| member.auth_profile == profile)
                                .map(|member| member.provider.as_str())
                        },
                        |registered| Some(registered.provider_id.as_str()),
                    )
                }
            },
            |declared| declared.provider_id.as_deref(),
        )
        .ok_or("selected auth profile ownership cannot be verified")?;
    let resolved =
        resolve_auth_provider_profile(config, provider_id, owner_plugin_id, Some(profile), runtime)
            .map_err(|_| "selected auth profile ownership cannot be verified")?;
    if resolved.profile_name != profile {
        return Err("selected auth profile could not be resolved");
    }
    Ok(resolved)
}

/// Resolve exactly one named, registered-provider-owned profile for a non-generation operation.
///
/// Provider identity and plugin ownership are checked before any credential materialization;
/// no model selection, auth pool, or alternate profile is inherited.
///
/// # Errors
/// Returns a secret-safe error for missing, conflicting, or unverifiable ownership or
/// unavailable credentials.
pub fn resolve_owned_profile_context(
    config: &bcode_config::BcodeConfig,
    provider_id: &str,
    owner_plugin_id: &str,
    profile: &str,
) -> Result<bcode_model::ProviderRequestContext, &'static str> {
    if provider_id.trim().is_empty()
        || owner_plugin_id.trim().is_empty()
        || profile.trim().is_empty()
    {
        return Err("an explicit provider and auth profile are required");
    }
    let runtime = if config.auth.profiles.contains_key(profile) || config.active_context.is_some() {
        bcode_config::RuntimeAuthSubscriptions::default()
    } else {
        bcode_config::try_load_runtime_auth_subscriptions()
            .map_err(|_| "selected auth profile configuration is unavailable")?
    };
    resolve_owned_profile_context_with(config, &runtime, provider_id, owner_plugin_id, profile)
}

fn resolve_owned_profile_context_with(
    config: &bcode_config::BcodeConfig,
    runtime: &bcode_config::RuntimeAuthSubscriptions,
    provider_id: &str,
    owner_plugin_id: &str,
    profile: &str,
) -> Result<bcode_model::ProviderRequestContext, &'static str> {
    let resolved =
        resolve_auth_provider_profile(config, provider_id, owner_plugin_id, Some(profile), runtime)
            .map_err(|_| "selected auth profile ownership cannot be verified")?;
    if resolved.profile_name != profile {
        return Err("selected auth profile could not be resolved");
    }
    let auth = resolve_auth_profile(&resolved.profile_name, &resolved.profile);
    if auth.auth.credentials.is_empty() {
        return Err("selected auth profile credentials are unavailable");
    }
    Ok(bcode_model::ProviderRequestContext {
        auth_profile: Some(resolved.profile_name),
        auth: Some(auth.auth),
        env: auth.env,
        ..Default::default()
    })
}

/// Inspect explicit account and pool references without reading credentials or mutating state.
///
/// This checks metadata only; success does not imply remote authentication or model availability.
///
/// # Errors
/// Returns an error for unreadable runtime metadata or inconsistent selected references.
pub fn inspect_auth_selection(
    request: &ProviderRequestContextResolution<'_>,
) -> Result<(), bcode_config::ConfigError> {
    let registry = if request_needs_runtime_registry(request) {
        bcode_config::try_load_runtime_auth_subscriptions()?
    } else {
        bcode_config::RuntimeAuthSubscriptions::default()
    };
    validate_auth_selection_metadata(request, &registry)
}

fn validate_auth_selection_metadata(
    request: &ProviderRequestContextResolution<'_>,
    registry: &bcode_config::RuntimeAuthSubscriptions,
) -> Result<(), bcode_config::ConfigError> {
    bcode_config::contexts::validate_effective(request.config)?;
    let empty = bcode_config::RuntimeAuthSubscriptions::default();
    let registry = if request.config.active_context.is_some() {
        &empty
    } else {
        registry
    };
    if let Some(pool) = request.selection.auth_pool.as_deref() {
        let order = bcode_config::effective_auth_pool_order(
            request.config,
            registry,
            pool,
            request.selection.auth_profile.as_deref(),
        );
        if let Some(message) = order.degraded_reason {
            return Err(bcode_config::ConfigError::Composition { message });
        }
    }
    validate_runtime_account_selection(request, registry)?;
    validate_runtime_pool_selection(request, registry)
}

fn request_needs_runtime_registry(request: &ProviderRequestContextResolution<'_>) -> bool {
    if request.config.active_context.is_some() {
        return false;
    }
    request.selection.auth_pool.is_some()
        || request
            .selection
            .auth_profile
            .as_ref()
            .is_some_and(|name| !request.config.auth.profiles.contains_key(name))
}

fn try_resolve_with_registry_loader(
    request: ProviderRequestContextResolution<'_>,
    load: impl FnOnce() -> Result<bcode_config::RuntimeAuthSubscriptions, bcode_config::ConfigError>,
) -> Result<bcode_model::ProviderRequestContext, bcode_config::ConfigError> {
    let registry = if request_needs_runtime_registry(&request) {
        load()?
    } else {
        bcode_config::RuntimeAuthSubscriptions::default()
    };
    validate_auth_selection_metadata(&request, &registry)?;
    Ok(resolve_provider_request_context_with_subscriptions(
        request, &registry,
    ))
}

fn validate_runtime_pool_selection(
    request: &ProviderRequestContextResolution<'_>,
    registry: &bcode_config::RuntimeAuthSubscriptions,
) -> Result<(), bcode_config::ConfigError> {
    let Some(pool) = request.selection.auth_pool.as_deref() else {
        return Ok(());
    };
    let invalid = || {
        bcode_config::ConfigError::Composition {
        message: "Selected authentication pool is missing, empty, or contains an unresolved account; inspect pool membership before continuing.".to_owned(),
    }
    };
    if !request.config.auth.pools.contains_key(pool) && !registry.pools.contains_key(pool) {
        return Err(invalid());
    }
    let selected_owner = request.selection.provider_plugin_id.as_deref();
    let declared = request.config.auth.pools.get(pool);
    let runtime = registry.pools.get(pool);
    for owner in [
        declared.and_then(|pool| pool.provider_plugin_id.as_deref()),
        runtime.and_then(|pool| pool.provider_plugin_id.as_deref()),
        runtime.and_then(|pool| pool.owner_plugin_id.as_deref()),
    ]
    .into_iter()
    .flatten()
    {
        if owner.trim().is_empty() || Some(owner) != selected_owner {
            return Err(bcode_config::ConfigError::Composition {
                message: "Selected authentication pool has conflicting provider ownership; review the selected provider and pool metadata.".to_owned(),
            });
        }
    }
    let order = bcode_config::effective_auth_pool_order(
        request.config,
        registry,
        pool,
        request.selection.auth_profile.as_deref(),
    );
    if order.profiles.is_empty() {
        return Err(invalid());
    }
    for name in &order.profiles {
        if let Some(profile) = request.config.auth.profiles.get(name) {
            validate_declared_request_owner(
                profile,
                request.selection.provider_plugin_id.as_deref(),
            )?;
            continue;
        }
        if runtime_pool_candidate_profile(
            request.config,
            registry,
            pool,
            name,
            request.selection.provider_plugin_id.as_deref(),
        )
        .is_none()
        {
            return Err(invalid());
        }
    }
    Ok(())
}

fn validate_declared_request_owner(
    profile: &bcode_config::AuthProfileConfig,
    selected_owner: Option<&str>,
) -> Result<(), bcode_config::ConfigError> {
    // Legacy declarative profiles may omit ownership. A supplied owner, however,
    // must never be ignored when routing credentials to a provider plugin.
    if let Some(owner) = profile.owner_plugin_id.as_deref()
        && (owner.trim().is_empty() || Some(owner) != selected_owner)
    {
        return Err(bcode_config::ConfigError::Composition {
            message: "Selected authentication profile belongs to a different or unselected provider plugin; review the model's account selection.".to_owned(),
        });
    }
    Ok(())
}

fn validate_runtime_account_selection(
    request: &ProviderRequestContextResolution<'_>,
    registry: &bcode_config::RuntimeAuthSubscriptions,
) -> Result<(), bcode_config::ConfigError> {
    let Some(name) = request.selection.auth_profile.as_deref() else {
        return Ok(());
    };
    if let Some(profile) = request.config.auth.profiles.get(name) {
        return validate_declared_request_owner(
            profile,
            request.selection.provider_plugin_id.as_deref(),
        );
    }
    if selected_runtime_auth_profile(
        request.config,
        registry,
        name,
        request.selection.provider_plugin_id.as_deref(),
    )
    .is_some()
        || request.selection.auth_pool.as_deref().is_some_and(|pool| {
            runtime_pool_candidate_profile(
                request.config,
                registry,
                pool,
                name,
                request.selection.provider_plugin_id.as_deref(),
            )
            .is_some()
        })
    {
        return Ok(());
    }
    Err(bcode_config::ConfigError::Composition {
        message: "Selected runtime authentication account is missing or its ownership cannot be verified; select an available account or inspect authentication metadata.".to_owned(),
    })
}

fn resolve_provider_request_context_with_registry_loader(
    request: ProviderRequestContextResolution<'_>,
    load: impl FnOnce() -> bcode_config::RuntimeAuthSubscriptions,
) -> bcode_model::ProviderRequestContext {
    let registry = if request_needs_runtime_registry(&request) {
        load()
    } else {
        bcode_config::RuntimeAuthSubscriptions::default()
    };
    resolve_provider_request_context_with_subscriptions(request, &registry)
}

/// Resolve provider context using caller-supplied runtime auth subscriptions.
///
/// This avoids loading the runtime subscription registry from disk. It uses the same
/// profile and pool materialization rules as [`resolve_provider_request_context`], but does
/// not handle external auth bindings or remembered launch environment selections. The
/// supplied registry is ignored when a context is active.
/// It does not isolate profile effects: `sshenv` materialization may reconcile vault
/// security, read vault credentials, and consult process environment. Supplying a
/// registry alone does not make authentication resolution deterministic or read-only.
#[must_use]
pub fn resolve_provider_request_context_with_subscriptions(
    request: ProviderRequestContextResolution<'_>,
    registry: &bcode_config::RuntimeAuthSubscriptions,
) -> bcode_model::ProviderRequestContext {
    resolve_provider_request_context_with_resolver(request, registry, resolve_auth_profile)
}

/// Resolve provider context with caller-owned profile materialization.
///
/// Pool ordering and candidate selection remain canonical. The resolver receives both
/// configured profiles and profiles derived from runtime subscriptions. No native profile
/// resolver or subscription discovery is invoked by this function; effects and credential
/// custody of the supplied resolver remain the caller's responsibility. External auth bindings
/// and remembered launch environment selections are not handled.
#[must_use]
pub fn resolve_provider_request_context_with_resolver(
    request: ProviderRequestContextResolution<'_>,
    registry: &bcode_config::RuntimeAuthSubscriptions,
    mut resolve: impl FnMut(&str, &bcode_config::AuthProfileConfig) -> ResolvedProviderAuth,
) -> bcode_model::ProviderRequestContext {
    let isolated = bcode_config::RuntimeAuthSubscriptions::default();
    let registry = if request.config.active_context.is_some() {
        &isolated
    } else {
        registry
    };
    resolve_request_context_from_registry(request, registry, &mut resolve)
}

fn resolve_request_context_from_registry(
    request: ProviderRequestContextResolution<'_>,
    registry: &bcode_config::RuntimeAuthSubscriptions,
    mut resolve: impl FnMut(&str, &bcode_config::AuthProfileConfig) -> ResolvedProviderAuth,
) -> bcode_model::ProviderRequestContext {
    let selected_profile = request.selection.auth_profile.clone();
    let mut context = bcode_model::ProviderRequestContext {
        account_reference: None,
        model_profile: request.selection.model_profile,
        auth_profile: request.selection.auth_profile.clone(),
        auth_pool: request.selection.auth_pool.clone(),
        auth_pool_routing: selected_auth_pool_routing(
            request.config,
            request.selection.auth_pool.as_deref(),
        ),
        auth_pool_selection_reason: None,
        account_routing_frozen: false,
        settings: request.selection.settings,
        auth: None,
        auth_candidates: Vec::new(),
        request: request.selection.request,
        env: BTreeMap::new(),
        external_auth_binding: None,
        api_surface: None,
    };

    if let Some(auth_profile_name) = request.selection.auth_profile.as_deref() {
        if let Some(auth_profile) = request.config.auth.profiles.get(auth_profile_name) {
            let resolved = resolve(auth_profile_name, auth_profile);
            context.env = resolved.env;
            context.auth = Some(resolved.auth);
        } else if let Some(resolved_profile) = selected_runtime_auth_profile(
            request.config,
            registry,
            auth_profile_name,
            request.selection.provider_plugin_id.as_deref(),
        ) {
            let resolved = resolve(auth_profile_name, &resolved_profile.profile);
            context.env = resolved.env;
            context.auth = Some(resolved.auth);
        }
    }

    if let Some(auth_pool_name) = request.selection.auth_pool.as_deref() {
        let mut candidates = Vec::new();
        let mut seen = BTreeSet::new();
        let order = bcode_config::effective_auth_pool_order(
            request.config,
            registry,
            auth_pool_name,
            selected_profile.as_deref(),
        );
        for profile_name in &order.profiles {
            if request.config.auth.profiles.contains_key(profile_name) {
                push_config_auth_candidate(
                    request.config,
                    profile_name,
                    &mut candidates,
                    &mut seen,
                    &mut resolve,
                );
                continue;
            }
            if let Some(auth_profile) = runtime_pool_candidate_profile(
                request.config,
                registry,
                auth_pool_name,
                profile_name,
                request.selection.provider_plugin_id.as_deref(),
            ) {
                if !seen.insert(profile_name.clone()) {
                    continue;
                }
                let resolved = resolve(profile_name, &auth_profile);
                candidates.push(bcode_model::ProviderAuthCandidate {
                    profile: Some(profile_name.clone()),
                    auth: resolved.auth,
                    env: resolved.env,
                });
            }
        }
        context.auth_candidates = candidates;
        if let Some(preferred) = order.preferred_profile
            && let Some(candidate) = context
                .auth_candidates
                .iter()
                .find(|candidate| candidate.profile.as_deref() == Some(preferred.as_str()))
        {
            context.auth_profile = Some(preferred);
            context.auth = Some(candidate.auth.clone());
            context.env = candidate.env.clone();
        }
    }

    if context.auth.is_none()
        && context.auth_candidates.is_empty()
        && request.selection.auth_profile.is_none()
        && request.selection.auth_pool.is_none()
        && let Some(legacy_auth) = request.config.auth.openai.as_ref()
        && legacy_auth.backend == "sshenv"
    {
        let profile = legacy_openai_profile(legacy_auth);
        let resolved = resolve(&legacy_auth.profile, &profile);
        context.auth_profile = Some(legacy_auth.profile.clone());
        context.env = resolved.env;
        context.auth = Some(resolved.auth);
    }

    context
}

fn runtime_pool_candidate_profile(
    config: &bcode_config::BcodeConfig,
    registry: &bcode_config::RuntimeAuthSubscriptions,
    pool: &str,
    name: &str,
    owner: Option<&str>,
) -> Option<bcode_config::AuthProfileConfig> {
    if registry.profiles.contains_key(name) {
        // An invalid current registration must not fall back to a historical pool
        // member that happens to have the same name or a different destination.
        return selected_runtime_auth_profile(config, registry, name, owner)
            .map(|resolved| resolved.profile);
    }
    let pool = registry.pools.get(pool)?;
    let member = pool
        .profiles
        .iter()
        .find(|profile| profile.auth_profile == name)?;
    resolve_auth_provider_profile(config, &member.provider, owner?, Some(name), registry)
        .ok()
        .map(|resolved| resolved.profile)
}

fn selected_runtime_auth_profile(
    config: &bcode_config::BcodeConfig,
    registry: &bcode_config::RuntimeAuthSubscriptions,
    name: &str,
    owner: Option<&str>,
) -> Option<ResolvedAuthProfile> {
    let profile = registry.profiles.get(name)?;
    resolve_auth_provider_profile(config, &profile.provider_id, owner?, Some(name), registry).ok()
}

fn legacy_openai_profile(
    auth: &bcode_config::AuthProviderConfig,
) -> bcode_config::AuthProfileConfig {
    let (scheme, map) = match auth.mode {
        bcode_config::AuthMode::ApiKey => (
            "api_key",
            BTreeMap::from([(
                "api_key".to_owned(),
                bcode_config::AuthCredentialMapping {
                    env: Some("BCODE_OPENAI_API_KEY".to_owned()),
                    key: None,
                },
            )]),
        ),
        bcode_config::AuthMode::ChatGpt => (
            "chatgpt",
            BTreeMap::from([
                legacy_openai_credential("access_token", "BCODE_OPENAI_CODEX_ACCESS_TOKEN"),
                legacy_openai_credential("refresh_token", "BCODE_OPENAI_CODEX_REFRESH_TOKEN"),
                legacy_openai_credential("id_token", "BCODE_OPENAI_CODEX_ID_TOKEN"),
                legacy_openai_credential("expires_at", "BCODE_OPENAI_CODEX_EXPIRES_AT"),
                legacy_openai_credential("account_id", "BCODE_OPENAI_CODEX_ACCOUNT_ID"),
            ]),
        ),
    };
    let mut settings = BTreeMap::from([
        ("provider".to_owned(), "openai".to_owned()),
        ("profile".to_owned(), auth.profile.clone()),
        ("mode".to_owned(), scheme.to_owned()),
    ]);
    if let Some(vault) = &auth.vault {
        settings.insert("vault".to_owned(), vault.display().to_string());
    }
    bcode_config::AuthProfileConfig {
        backend: auth.backend.clone(),
        provider_id: Some("openai".to_owned()),
        owner_plugin_id: Some("bcode.openai-compatible".to_owned()),
        scheme: Some(scheme.to_owned()),
        map,
        settings,
    }
}

fn legacy_openai_credential(
    credential_id: &str,
    storage_key: &str,
) -> (String, bcode_config::AuthCredentialMapping) {
    (
        credential_id.to_owned(),
        bcode_config::AuthCredentialMapping {
            env: Some(storage_key.to_owned()),
            key: None,
        },
    )
}

fn push_config_auth_candidate(
    config: &bcode_config::BcodeConfig,
    auth_profile_name: &str,
    candidates: &mut Vec<bcode_model::ProviderAuthCandidate>,
    seen: &mut BTreeSet<String>,
    resolve: &mut impl FnMut(&str, &bcode_config::AuthProfileConfig) -> ResolvedProviderAuth,
) {
    if !seen.insert(auth_profile_name.to_string()) {
        return;
    }
    if let Some(auth_profile) = config.auth.profiles.get(auth_profile_name) {
        let resolved = resolve(auth_profile_name, auth_profile);
        candidates.push(bcode_model::ProviderAuthCandidate {
            profile: Some(auth_profile_name.to_string()),
            auth: resolved.auth,
            env: resolved.env,
        });
    }
}

fn runtime_subscription_auth_profile_config(
    profile: &bcode_config::RuntimeAuthSubscriptionProfile,
) -> bcode_config::AuthProfileConfig {
    bcode_config::AuthProfileConfig {
        backend: "sshenv".to_string(),
        provider_id: Some(profile.provider.clone()),
        owner_plugin_id: profile.owner_plugin_id.clone(),
        scheme: Some(profile.scheme.clone()),
        map: profile.map.clone(),
        settings: {
            let mut settings = BTreeMap::from([
                ("provider".to_string(), profile.provider.clone()),
                ("profile".to_string(), profile.storage_profile.clone()),
                ("vault".to_string(), profile.vault.display().to_string()),
                ("mode".to_string(), profile.scheme.clone()),
            ]);
            if let Some(device_seal) = &profile.device_seal {
                settings.insert("device_seal".to_owned(), device_seal.clone());
            }
            settings
        },
    }
}

/// Resolved provider-owned authentication profile metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedAuthProfile {
    pub profile_name: String,
    pub provider_id: String,
    pub owner_plugin_id: String,
    pub profile: bcode_config::AuthProfileConfig,
    pub source: AuthProfileSource,
}

/// Source selected by generic provider-to-profile resolution.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthProfileSource {
    Declarative,
    Runtime,
}

/// Result of looking up an authentication profile for a registered provider.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthProviderProfileLookup {
    /// A declarative or runtime profile is configured and ownership-checked.
    Configured(ResolvedAuthProfile),
    /// No profile or binding exists yet; enrollment may create this provider-owned profile.
    Unconfigured { profile_name: String },
}

/// Generic provider-to-profile resolution failure.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AuthProfileResolutionError {
    /// A provider or plugin ID is empty, or the profile name cannot be qualified for the
    /// active context.
    #[error("auth provider and plugin IDs must not be empty")]
    InvalidOwner,
    /// A legacy name refers to different account destinations or ownership metadata.
    #[error(
        "auth profile '{profile}' has conflicting pool registrations; inspect authentication metadata before continuing"
    )]
    AmbiguousProfile { profile: String },
    #[error("auth profile '{profile}' is not configured for provider '{provider_id}'")]
    MissingProfile {
        provider_id: String,
        profile: String,
    },
    #[error(
        "auth profile '{profile}' cannot prove registered provider ownership: missing {missing}"
    )]
    OwnershipUnverifiable { profile: String, missing: String },
    #[error("auth profile '{profile}' belongs to provider '{actual}', not '{expected}'")]
    ProviderMismatch {
        profile: String,
        expected: String,
        actual: String,
    },
    #[error("auth profile '{profile}' belongs to plugin '{actual}', not '{expected}'")]
    OwnerMismatch {
        profile: String,
        expected: String,
        actual: String,
    },
}

/// Look up an auth profile while distinguishing fresh, unenrolled state from invalid state.
///
/// A missing explicit profile or a binding that references a missing profile remains an error.
/// `Unconfigured` is returned only when no declarative/runtime profile or binding selected the
/// provider's default profile name.
///
/// # Errors
///
/// Returns an error for invalid IDs, dangling selections, unverifiable ownership, ownership
/// mismatch, or conflicting pool registrations.
pub fn lookup_auth_provider_profile(
    config: &bcode_config::BcodeConfig,
    provider_id: &str,
    owner_plugin_id: &str,
    explicit_profile: Option<&str>,
    runtime: &bcode_config::RuntimeAuthSubscriptions,
) -> Result<AuthProviderProfileLookup, AuthProfileResolutionError> {
    match resolve_auth_provider_profile(
        config,
        provider_id,
        owner_plugin_id,
        explicit_profile,
        runtime,
    ) {
        Ok(resolved) => Ok(AuthProviderProfileLookup::Configured(resolved)),
        Err(AuthProfileResolutionError::MissingProfile { profile, .. })
            if explicit_profile.is_none()
                && !config.auth.bindings.contains_key(provider_id)
                && !runtime.bindings.contains_key(provider_id)
                && !config.auth.profiles.contains_key(&profile)
                && !runtime.profiles.contains_key(&profile) =>
        {
            Ok(AuthProviderProfileLookup::Unconfigured {
                profile_name: profile,
            })
        }
        Err(error) => Err(error),
    }
}

/// Discover profile resolution outcomes without materializing credentials.
///
/// Errors remain associated with candidate names instead of silently disappearing.
/// Callers can isolate invalid sources while continuing with valid profiles.
/// Declarative precedence and context isolation use the canonical profile resolver.
#[must_use]
pub fn discover_provider_profiles(
    config: &bcode_config::BcodeConfig,
    provider_id: &str,
    owner_plugin_id: &str,
    runtime: &bcode_config::RuntimeAuthSubscriptions,
) -> BTreeMap<String, Result<ResolvedAuthProfile, AuthProfileResolutionError>> {
    let mut names = config
        .auth
        .profiles
        .keys()
        .cloned()
        .collect::<std::collections::BTreeSet<_>>();
    if config.active_context.is_none() {
        names.extend(runtime.profiles.keys().cloned());
        names.extend(runtime.pools.values().flat_map(|pool| {
            pool.profiles
                .iter()
                .map(|member| member.auth_profile.clone())
        }));
    }
    names
        .into_iter()
        .map(|name| {
            let result = resolve_auth_provider_profile(
                config,
                provider_id,
                owner_plugin_id,
                Some(&name),
                runtime,
            );
            (name, result)
        })
        .collect()
}

/// Discover at most `limit` account candidates using the canonical scoped resolver.
///
/// No credentials are read and invalid candidates remain isolated in the result.
/// Candidates are preselected by matching provider and plugin ownership. Only the first
/// `limit` entries of each source are examined, so later matches can be omitted.
#[must_use]
pub fn discover_provider_profiles_bounded(
    config: &bcode_config::BcodeConfig,
    provider_id: &str,
    owner_plugin_id: &str,
    runtime: &bcode_config::RuntimeAuthSubscriptions,
    limit: usize,
) -> BTreeMap<String, Result<ResolvedAuthProfile, AuthProfileResolutionError>> {
    let mut names = config
        .auth
        .profiles
        .iter()
        .take(limit)
        .filter(|(_, profile)| {
            profile.provider_id.as_deref() == Some(provider_id)
                && profile.owner_plugin_id.as_deref() == Some(owner_plugin_id)
        })
        .map(|(name, _)| name.clone())
        .take(limit)
        .collect::<std::collections::BTreeSet<_>>();
    if config.active_context.is_none() {
        for name in runtime
            .profiles
            .iter()
            .take(limit)
            .filter(|(_, profile)| {
                profile.provider_id == provider_id && profile.owner_plugin_id == owner_plugin_id
            })
            .map(|(name, _)| name)
            .chain(
                runtime
                    .pools
                    .values()
                    .take(limit)
                    .filter(|pool| {
                        pool.provider_id.as_deref() == Some(provider_id)
                            && pool.owner_plugin_id.as_deref() == Some(owner_plugin_id)
                    })
                    .flat_map(|pool| {
                        pool.profiles
                            .iter()
                            .take(limit)
                            .map(|member| &member.auth_profile)
                    })
                    .take(limit),
            )
        {
            if names.len() >= limit {
                break;
            }
            names.insert(name.clone());
        }
    }
    names
        .into_iter()
        .map(|name| {
            let result = resolve_auth_provider_profile(
                config,
                provider_id,
                owner_plugin_id,
                Some(&name),
                runtime,
            );
            (name, result)
        })
        .collect()
}

/// Resolve an auth profile for one registered provider with declarative precedence.
///
/// An explicit profile wins over bindings. Otherwise a declarative binding is used, then a
/// same-named declarative profile, then a runtime binding/profile. Runtime metadata never
/// overrides a declarative profile of the same name.
///
/// # Errors
///
/// Returns an error for invalid IDs, missing profiles, unverifiable ownership, provider/plugin
/// mismatch, or conflicting pool registrations.
pub fn resolve_auth_provider_profile(
    config: &bcode_config::BcodeConfig,
    provider_id: &str,
    owner_plugin_id: &str,
    explicit_profile: Option<&str>,
    runtime: &bcode_config::RuntimeAuthSubscriptions,
) -> Result<ResolvedAuthProfile, AuthProfileResolutionError> {
    if provider_id.trim().is_empty() || owner_plugin_id.trim().is_empty() {
        return Err(AuthProfileResolutionError::InvalidOwner);
    }
    let scoped_name = context_profile_name(config, provider_id, explicit_profile)?;
    let explicit_profile = scoped_name.as_deref().or(explicit_profile);
    let declarative_binding = config
        .auth
        .bindings
        .get(provider_id)
        .and_then(|binding| binding.profile.as_deref());
    let runtime_binding = config
        .active_context
        .is_none()
        .then(|| runtime.bindings.get(provider_id))
        .flatten();
    let profile_name = explicit_profile
        .or(declarative_binding)
        .or_else(|| {
            config
                .auth
                .profiles
                .contains_key(provider_id)
                .then_some(provider_id)
        })
        .or_else(|| runtime_binding.map(|binding| binding.profile.as_str()))
        .unwrap_or(provider_id);

    if let Some(profile) = config.auth.profiles.get(profile_name) {
        validate_auth_profile_ownership(profile_name, profile, provider_id, owner_plugin_id)?;
        return Ok(ResolvedAuthProfile {
            profile_name: profile_name.to_string(),
            provider_id: provider_id.to_string(),
            owner_plugin_id: owner_plugin_id.to_string(),
            profile: profile.clone(),
            source: AuthProfileSource::Declarative,
        });
    }

    reject_unconfigured_context_account(config, provider_id, profile_name)?;
    let Some(runtime_profile) = runtime.profiles.get(profile_name) else {
        return resolve_runtime_pool_member_profile(
            runtime,
            profile_name,
            provider_id,
            owner_plugin_id,
            runtime_binding,
        );
    };
    if let Some(binding) = runtime_binding
        && binding.profile == profile_name
        && binding.owner_plugin_id != owner_plugin_id
    {
        return Err(AuthProfileResolutionError::OwnerMismatch {
            profile: profile_name.to_string(),
            expected: owner_plugin_id.to_string(),
            actual: binding.owner_plugin_id.clone(),
        });
    }
    if runtime_profile.provider_id != provider_id {
        return Err(AuthProfileResolutionError::ProviderMismatch {
            profile: profile_name.to_string(),
            expected: provider_id.to_string(),
            actual: runtime_profile.provider_id.clone(),
        });
    }
    if runtime_profile.owner_plugin_id != owner_plugin_id {
        return Err(AuthProfileResolutionError::OwnerMismatch {
            profile: profile_name.to_string(),
            expected: owner_plugin_id.to_string(),
            actual: runtime_profile.owner_plugin_id.clone(),
        });
    }
    Ok(ResolvedAuthProfile {
        profile_name: profile_name.to_string(),
        provider_id: provider_id.to_string(),
        owner_plugin_id: owner_plugin_id.to_string(),
        profile: bcode_config::AuthProfileConfig {
            backend: runtime_profile.backend.clone(),
            provider_id: Some(provider_id.to_string()),
            owner_plugin_id: Some(owner_plugin_id.to_string()),
            scheme: Some(runtime_profile.scheme.clone()),
            map: runtime_profile.map.clone(),
            settings: {
                let mut settings = BTreeMap::from([
                    (
                        "profile".to_string(),
                        runtime_profile.storage_profile.clone(),
                    ),
                    (
                        "vault".to_string(),
                        runtime_profile.vault.display().to_string(),
                    ),
                ]);
                if let Some(device_seal) = &runtime_profile.device_seal {
                    settings.insert("device_seal".to_owned(), device_seal.clone());
                }
                settings
            },
        },
        source: AuthProfileSource::Runtime,
    })
}

fn reject_unconfigured_context_account(
    config: &bcode_config::BcodeConfig,
    provider: &str,
    profile: &str,
) -> Result<(), AuthProfileResolutionError> {
    if config.active_context.is_some() {
        return Err(AuthProfileResolutionError::MissingProfile {
            provider_id: provider.to_owned(),
            profile: profile.to_owned(),
        });
    }
    Ok(())
}

fn context_profile_name(
    config: &bcode_config::BcodeConfig,
    provider_id: &str,
    explicit: Option<&str>,
) -> Result<Option<String>, AuthProfileResolutionError> {
    let Some(context) = config.active_context.as_deref() else {
        return Ok(None);
    };
    let requested = explicit
        .or_else(|| {
            config
                .auth
                .bindings
                .get(provider_id)
                .and_then(|binding| binding.profile.as_deref())
        })
        .unwrap_or(provider_id);
    let namespace = format!("ctx-{}-{context}-", context.len());
    if requested.starts_with(&namespace) {
        return Ok(Some(requested.to_owned()));
    }
    bcode_config::contexts::qualify(context, requested)
        .map(Some)
        .map_err(|_| AuthProfileResolutionError::InvalidOwner)
}

/// Resolve a profile that exists only as a runtime auth-pool member.
///
/// Subscription logins register pool members in `pools.*.profiles`; older registrations did
/// not also write a top-level runtime profile. Pool routing already reads these members, so
/// lifecycle operations (`status`, `logout`, credential refresh) must resolve them too, or the
/// member becomes an orphan that routes traffic but cannot be inspected or removed.
///
/// Ownership is taken from the member, falling back to its pool's registration identity. A
/// member without any verifiable owner fails closed.
fn resolve_runtime_pool_member_profile(
    runtime: &bcode_config::RuntimeAuthSubscriptions,
    profile_name: &str,
    provider_id: &str,
    owner_plugin_id: &str,
    runtime_binding: Option<&bcode_config::RuntimeAuthBinding>,
) -> Result<ResolvedAuthProfile, AuthProfileResolutionError> {
    let mut matches = runtime.pools.values().flat_map(|pool| {
        pool.profiles
            .iter()
            .filter(move |member| member.auth_profile == profile_name)
            .map(move |member| (pool, member))
    });
    let Some((pool, member)) = matches.next() else {
        return Err(AuthProfileResolutionError::MissingProfile {
            provider_id: provider_id.to_string(),
            profile: profile_name.to_string(),
        });
    };
    if let Some(binding) = runtime_binding
        && binding.profile == profile_name
        && binding.owner_plugin_id != owner_plugin_id
    {
        return Err(AuthProfileResolutionError::OwnerMismatch {
            profile: profile_name.to_string(),
            expected: owner_plugin_id.to_string(),
            actual: binding.owner_plugin_id.clone(),
        });
    }
    let profile = owned_pool_member_config(pool, member);
    for (other_pool, other_member) in matches {
        if owned_pool_member_config(other_pool, other_member) != profile {
            return Err(AuthProfileResolutionError::AmbiguousProfile {
                profile: profile_name.to_owned(),
            });
        }
    }
    validate_auth_profile_ownership(profile_name, &profile, provider_id, owner_plugin_id)?;
    Ok(ResolvedAuthProfile {
        profile_name: profile_name.to_string(),
        provider_id: provider_id.to_string(),
        owner_plugin_id: owner_plugin_id.to_string(),
        profile,
        source: AuthProfileSource::Runtime,
    })
}

fn owned_pool_member_config(
    pool: &bcode_config::RuntimeAuthSubscriptionPool,
    member: &bcode_config::RuntimeAuthSubscriptionProfile,
) -> bcode_config::AuthProfileConfig {
    let mut profile = runtime_subscription_auth_profile_config(member);
    if profile.owner_plugin_id.is_none() {
        profile.owner_plugin_id = pool
            .owner_plugin_id
            .clone()
            .or_else(|| pool.provider_plugin_id.clone());
    }
    profile
}

fn validate_auth_profile_ownership(
    profile_name: &str,
    profile: &bcode_config::AuthProfileConfig,
    provider_id: &str,
    owner_plugin_id: &str,
) -> Result<(), AuthProfileResolutionError> {
    let Some(actual_provider_id) = &profile.provider_id else {
        return Err(AuthProfileResolutionError::OwnershipUnverifiable {
            profile: profile_name.to_string(),
            missing: "provider_id".to_owned(),
        });
    };
    if actual_provider_id != provider_id {
        return Err(AuthProfileResolutionError::ProviderMismatch {
            profile: profile_name.to_string(),
            expected: provider_id.to_string(),
            actual: actual_provider_id.clone(),
        });
    }
    let Some(actual_owner_plugin_id) = &profile.owner_plugin_id else {
        return Err(AuthProfileResolutionError::OwnershipUnverifiable {
            profile: profile_name.to_string(),
            missing: "owner_plugin_id".to_owned(),
        });
    };
    if actual_owner_plugin_id != owner_plugin_id {
        return Err(AuthProfileResolutionError::OwnerMismatch {
            profile: profile_name.to_string(),
            expected: owner_plugin_id.to_string(),
            actual: actual_owner_plugin_id.clone(),
        });
    }
    Ok(())
}

/// Auth material and compatibility environment resolved for a selected profile.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ResolvedProviderAuth {
    pub auth: bcode_model::ProviderAuthContext,
    pub env: BTreeMap<String, String>,
}

/// Resolve only provider-declared process environment credentials for one enabled plugin.
///
/// This is request-local: it does not import secrets, select a chat model, or mutate profiles.
/// Callers must verify the contribution belongs to the selected enabled plugin before calling.
/// Multiple populated names for one field must agree; ambiguous keys fail closed.
///
/// # Errors
/// Returns a secret-safe error when the declaration is invalid, the environment method is
/// missing or ambiguous, or a credential is missing, invalid, or ambiguous.
pub fn resolve_declared_environment_context(
    contribution: &bcode_provider_auth_models::AuthProviderContribution,
) -> Result<bcode_model::ProviderRequestContext, &'static str> {
    resolve_declared_environment_context_with(contribution, |name| std::env::var(name).ok())
}

fn resolve_declared_environment_context_with(
    contribution: &bcode_provider_auth_models::AuthProviderContribution,
    mut read_env: impl FnMut(&str) -> Option<String>,
) -> Result<bcode_model::ProviderRequestContext, &'static str> {
    use bcode_provider_auth_models::AuthMethodContribution;
    contribution
        .validate()
        .map_err(|_| "invalid provider auth declaration")?;
    let mut selected = None;
    for method in &contribution.methods {
        if let AuthMethodContribution::SecretFields {
            fields, method_id, ..
        } = method
            && fields.iter().any(|field| !field.invocation_env.is_empty())
        {
            if selected.is_some() {
                return Err("provider environment method is unavailable or ambiguous");
            }
            selected = Some((method_id, fields));
        }
    }
    let (method_id, fields) =
        selected.ok_or("provider environment method is unavailable or ambiguous")?;
    let mut credentials = BTreeMap::new();
    for field in fields {
        if field.invocation_env.is_empty() {
            if !field.optional {
                return Err("provider environment credentials are incomplete");
            }
            continue;
        }
        let mut selected: Option<(String, String)> = None;
        for name in &field.invocation_env {
            if let Some(value) = read_env(name) {
                if value.is_empty() {
                    return Err("provider environment credential is invalid");
                }
                field
                    .validation
                    .validate_secret(&value)
                    .map_err(|_| "provider environment credential is invalid")?;
                if selected
                    .as_ref()
                    .is_some_and(|(_, previous)| previous != &value)
                {
                    return Err("provider environment credentials conflict");
                }
                if selected.is_none() {
                    selected = Some((name.clone(), value));
                }
            }
        }
        match selected {
            Some((source, value)) => {
                credentials.insert(
                    field.credential_id.clone(),
                    bcode_model::ProviderAuthCredential {
                        value,
                        source: Some(source),
                    },
                );
            }
            None if !field.optional => {
                return Err("provider environment credentials are unavailable");
            }
            None => {}
        }
    }
    let auth = bcode_model::ProviderAuthContext {
        profile: Some("environment".into()),
        backend: Some("environment".into()),
        scheme: Some(method_id.clone()),
        credentials,
        ..Default::default()
    };
    Ok(bcode_model::ProviderRequestContext {
        auth_profile: Some("environment".into()),
        auth: Some(auth),
        ..Default::default()
    })
}

/// The vault and the storage profile where `profile` keeps its credentials.
fn exact_vault_place(
    profile_name: &str,
    profile: &bcode_config::AuthProfileConfig,
) -> Option<(PathBuf, String)> {
    if profile.backend != "sshenv" || profile_name.is_empty() {
        return None;
    }
    let vault = (profile.settings.get("vault"))
        .map_or_else(bcode_config::default_auth_vault_path, PathBuf::from);
    let storage_profile = (profile.settings.get("profile"))
        .map_or(profile_name, String::as_str)
        .to_owned();
    let is_exact = vault.is_absolute()
        && !storage_profile.is_empty()
        && vault.components().all(|part| {
            matches!(
                part,
                std::path::Component::RootDir
                    | std::path::Component::Prefix(_)
                    | std::path::Component::Normal(_)
            )
        });
    is_exact.then_some((vault, storage_profile))
}

fn place_name(vault: &Path, storage_profile: &str) -> Option<String> {
    serde_json::to_string(&(vault.to_str()?, storage_profile)).ok()
}

/// The credential namespace of `profile`, as [`resolve_exact_vault_credential`] takes it. `None` for
/// one that is not in a vault at an exact place.
#[must_use]
pub fn exact_vault_namespace(
    profile_name: &str,
    profile: &bcode_config::AuthProfileConfig,
) -> Option<String> {
    let (vault, storage_profile) = exact_vault_place(profile_name, profile)?;
    place_name(&vault, &storage_profile)
}

/// Resolve one explicitly mapped vault credential without process-environment fallback.
///
/// The caller must retain current ownership and verify the plugin's credential declaration.
/// Namespace is the JSON encoding of `[absolute_vault_path, storage_profile]`.
/// # Errors
/// Returns only fixed diagnostics for invalid selection, namespace mismatch or missing material.
pub fn resolve_exact_vault_credential(
    profile_name: &str,
    profile: &bcode_config::AuthProfileConfig,
    credential_id: &str,
    namespace: &str,
) -> Result<String, &'static str> {
    let (vault, storage_profile) =
        exact_vault_place(profile_name, profile).ok_or("vault credential unavailable")?;
    if place_name(&vault, &storage_profile).as_deref() != Some(namespace) {
        return Err("vault credential namespace mismatch");
    }
    let mapping = profile
        .map
        .get(credential_id)
        .ok_or("vault credential unavailable")?;
    // `env` is also the canonical vault storage-key spelling; never read the process here.
    let key = mapping
        .key
        .as_ref()
        .or(mapping.env.as_ref())
        .ok_or("vault credential unavailable")?;
    let values = security::read_auth_vault_profile(&vault, &storage_profile)
        .map_err(|_| "vault credential unavailable")?
        .ok_or("vault credential unavailable")?;
    values
        .get(key)
        .filter(|value| !value.trim().is_empty() && value.len() <= 16_384)
        .cloned()
        .ok_or("vault credential unavailable")
}

/// Resolve one configured auth profile.
///
/// For the `sshenv` backend this can create the vault recipient key and upgrade vault security
/// before reading it; security and read problems are reported as diagnostics.
#[must_use]
pub fn resolve_auth_profile(
    auth_profile_name: &str,
    auth_profile: &bcode_config::AuthProfileConfig,
) -> ResolvedProviderAuth {
    let mut env = BTreeMap::new();
    let mut storage_profile = auth_profile_name.to_string();
    let mut storage_vault = None;

    let mut diagnostics = Vec::new();
    match auth_profile.backend.as_str() {
        "sshenv" => {
            let vault = auth_profile
                .settings
                .get("vault")
                .map_or_else(bcode_config::default_auth_vault_path, PathBuf::from);
            let profile = auth_profile
                .settings
                .get("profile")
                .map_or(auth_profile_name, String::as_str);
            storage_profile = profile.to_string();
            storage_vault = Some(vault.display().to_string());
            let options = security::device_seal_options_for_auth_profile(auth_profile);
            let recipient_key = auth_profile
                .settings
                .get("recipient_key")
                .map(String::as_str)
                .map_or_else(
                    || security::ensure_vault_recipient_key(&vault).ok(),
                    |key| Some(key.to_string()),
                );
            let report = security::reconcile_auth_vault_security_report_with_options(
                &vault,
                profile,
                options,
                recipient_key.as_deref(),
            );
            diagnostics.extend(report.diagnostics);
            match security::read_auth_vault_profile(&vault, profile) {
                Ok(Some(profile_env)) => {
                    for (key, value) in profile_env {
                        env.entry(key).or_insert(value);
                    }
                }
                Ok(None) => {}
                Err(error) => diagnostics.push(security::AuthSecurityDiagnostic {
                    severity: security::AuthSecurityDiagnosticSeverity::Warning,
                    code: "auth_vault_profile_unavailable".to_string(),
                    message: error,
                    remediation: Some(
                        "Run `bcode login` to recreate this profile using the Bcode-managed per-vault key."
                            .to_string(),
                    ),
                }),
            }
            merge_metadata_env(auth_profile, profile, &vault, &mut env);
            merge_mapped_process_env(auth_profile, &mut env);
            merge_settings_env(auth_profile, &mut env);
        }
        "env" => {
            merge_mapped_process_env(auth_profile, &mut env);
            merge_settings_env(auth_profile, &mut env);
        }
        "aws" | "aws_default_chain" => merge_settings_env(auth_profile, &mut env),
        _ => {}
    }

    let auth = provider_auth_context(
        auth_profile_name,
        auth_profile,
        &storage_profile,
        storage_vault.as_deref(),
        &env,
        diagnostics,
    );
    ResolvedProviderAuth { auth, env }
}

/// Whether a request with `context` has credentials, or an account whose provider finds them.
///
/// An account of the AWS default chain is accepted without looking for credentials: they can come
/// from the machine's role, which only a request shows. An `aws` account must name an AWS profile
/// or bring keys, since the provider does not search for credentials on its behalf.
#[must_use]
pub fn can_authenticate(context: &bcode_model::ProviderRequestContext) -> bool {
    let Some(auth) = &context.auth else {
        return false;
    };
    let given = |value: Option<&String>| value.is_some_and(|value| !value.trim().is_empty());
    let variable = |name: &str| given(context.env.get(name));
    if !auth.credentials.is_empty() {
        return true;
    }
    match auth.backend.as_deref() {
        Some("aws_default_chain") => true,
        Some("aws") => {
            ["profile", "aws_profile"]
                .into_iter()
                .any(|key| given(auth.attributes.get(key)) || given(context.settings.get(key)))
                || [
                    "BCODE_BEDROCK_AWS_PROFILE",
                    "AWS_PROFILE",
                    "AWS_BEARER_TOKEN_BEDROCK",
                ]
                .into_iter()
                .any(variable)
                || (variable("AWS_ACCESS_KEY_ID") && variable("AWS_SECRET_ACCESS_KEY"))
        }
        _ => false,
    }
}

fn merge_metadata_env(
    auth_profile: &bcode_config::AuthProfileConfig,
    profile: &str,
    vault: &std::path::Path,
    env: &mut BTreeMap<String, String>,
) {
    match auth_profile.settings.get("provider").map(String::as_str) {
        Some("openai") => {
            env.entry("BCODE_OPENAI_AUTH_PROFILE".to_string())
                .or_insert_with(|| profile.to_string());
            env.entry("BCODE_OPENAI_AUTH_VAULT".to_string())
                .or_insert_with(|| vault.display().to_string());
        }
        Some("xai" | "grok") => {
            env.entry("BCODE_XAI_AUTH_PROFILE".to_string())
                .or_insert_with(|| profile.to_string());
            env.entry("BCODE_XAI_AUTH_VAULT".to_string())
                .or_insert_with(|| vault.display().to_string());
        }
        _ => {}
    }
}

fn merge_mapped_process_env(
    auth_profile: &bcode_config::AuthProfileConfig,
    env: &mut BTreeMap<String, String>,
) {
    for source_key in auth_credential_source_keys(auth_profile).values() {
        if let Ok(value) = std::env::var(source_key)
            && !value.trim().is_empty()
        {
            env.entry(source_key.clone()).or_insert(value);
        }
    }
}

fn merge_settings_env(
    auth_profile: &bcode_config::AuthProfileConfig,
    env: &mut BTreeMap<String, String>,
) {
    for (key, value) in &auth_profile.settings {
        if let Some(env_key) = key.strip_prefix("env.") {
            env.entry(env_key.to_string())
                .or_insert_with(|| value.clone());
        }
    }
    match auth_profile.settings.get("provider").map(String::as_str) {
        Some("openai") => {
            copy_setting_to_env(auth_profile, env, "mode", "BCODE_OPENAI_AUTH_MODE");
            copy_setting_to_env(auth_profile, env, "base_url", "BCODE_OPENAI_BASE_URL");
        }
        Some("xai" | "grok") => {
            copy_setting_to_env(auth_profile, env, "base_url", "BCODE_XAI_BASE_URL");
        }
        Some("aws" | "bedrock") => {
            // `profile` names an AWS named profile only for the AWS credential-chain backends.
            // For vault-backed profiles (`sshenv`) the same key names the vault storage profile,
            // and exporting it as `AWS_PROFILE` would point the SigV4 chain at a nonexistent
            // `~/.aws/config` profile, breaking control-plane discovery. Vault-backed profiles
            // opt in with an explicit `aws_profile` setting.
            let aws_profile_key = if auth_profile.backend == "sshenv" {
                "aws_profile"
            } else {
                "profile"
            };
            copy_setting_to_env(auth_profile, env, aws_profile_key, "AWS_PROFILE");
            copy_setting_to_env(
                auth_profile,
                env,
                aws_profile_key,
                "BCODE_BEDROCK_AWS_PROFILE",
            );
            copy_setting_to_env(auth_profile, env, "region", "AWS_REGION");
            copy_setting_to_env(auth_profile, env, "region", "BCODE_BEDROCK_REGION");
            copy_setting_to_env(
                auth_profile,
                env,
                "endpoint_url",
                "BCODE_BEDROCK_ENDPOINT_URL",
            );
        }
        _ => {}
    }
}

fn copy_setting_to_env(
    auth_profile: &bcode_config::AuthProfileConfig,
    env: &mut BTreeMap<String, String>,
    setting_key: &str,
    env_key: &str,
) {
    if let Some(value) = auth_profile.settings.get(setting_key) {
        env.entry(env_key.to_string())
            .or_insert_with(|| value.clone());
    }
}

fn provider_auth_context(
    auth_profile_name: &str,
    auth_profile: &bcode_config::AuthProfileConfig,
    storage_profile: &str,
    storage_vault: Option<&str>,
    env: &BTreeMap<String, String>,
    diagnostics: Vec<security::AuthSecurityDiagnostic>,
) -> bcode_model::ProviderAuthContext {
    let source_keys = auth_credential_source_keys(auth_profile);
    let credentials = source_keys
        .iter()
        .filter_map(|(credential, source_key)| {
            env.get(source_key)
                .filter(|value| !value.is_empty())
                .map(|value| {
                    (
                        credential.clone(),
                        bcode_model::ProviderAuthCredential {
                            value: value.clone(),
                            source: Some(source_key.clone()),
                        },
                    )
                })
        })
        .collect::<BTreeMap<_, _>>();
    let storage = source_keys
        .into_iter()
        .map(|(credential, source_key)| {
            (
                credential,
                bcode_model::ProviderAuthStorageRef {
                    backend: auth_profile.backend.clone(),
                    profile: storage_profile.to_string(),
                    key: source_key,
                    vault: storage_vault.map(ToString::to_string),
                },
            )
        })
        .collect();
    bcode_model::ProviderAuthContext {
        profile: Some(auth_profile_name.to_string()),
        backend: Some(auth_profile.backend.clone()),
        scheme: auth_profile
            .scheme
            .clone()
            .or_else(|| auth_profile.settings.get("mode").cloned())
            .or_else(|| (!credentials.is_empty()).then(|| "api_key".to_string())),
        credentials,
        attributes: auth_profile.settings.clone(),
        storage,
        diagnostics: diagnostics
            .into_iter()
            .map(|diagnostic| bcode_model::ProviderAuthDiagnostic {
                severity: diagnostic.severity.as_str().to_string(),
                code: diagnostic.code,
                message: diagnostic.message,
                remediation: diagnostic.remediation,
            })
            .collect(),
    }
}

fn auth_credential_source_keys(
    auth_profile: &bcode_config::AuthProfileConfig,
) -> BTreeMap<String, String> {
    let mut source_keys = auth_profile
        .map
        .iter()
        .filter_map(|(credential, mapping)| {
            mapping
                .env
                .as_ref()
                .or(mapping.key.as_ref())
                .filter(|key| !key.trim().is_empty())
                .map(|key| (credential.clone(), key.clone()))
        })
        .collect::<BTreeMap<_, _>>();
    if let Some(api_key_env) = auth_profile
        .settings
        .get("api_key_env")
        .filter(|value| !value.trim().is_empty())
    {
        source_keys
            .entry("api_key".to_string())
            .or_insert_with(|| api_key_env.clone());
    }
    if matches!(
        auth_profile.settings.get("provider").map(String::as_str),
        Some("aws" | "bedrock")
    ) {
        for (credential, key) in [
            ("access_key_id", "AWS_ACCESS_KEY_ID"),
            ("secret_access_key", "AWS_SECRET_ACCESS_KEY"),
            ("session_token", "AWS_SESSION_TOKEN"),
            ("bearer_token", "AWS_BEARER_TOKEN_BEDROCK"),
        ] {
            source_keys
                .entry(credential.to_string())
                .or_insert_with(|| key.to_string());
        }
    }
    if auth_profile
        .settings
        .get("mode")
        .is_some_and(|mode| mode == "chatgpt")
    {
        for (credential, key) in [
            ("access_token", "BCODE_OPENAI_CODEX_ACCESS_TOKEN"),
            ("refresh_token", "BCODE_OPENAI_CODEX_REFRESH_TOKEN"),
            ("id_token", "BCODE_OPENAI_CODEX_ID_TOKEN"),
            ("expires_at", "BCODE_OPENAI_CODEX_EXPIRES_AT"),
            ("account_id", "BCODE_OPENAI_CODEX_ACCOUNT_ID"),
        ] {
            source_keys
                .entry(credential.to_string())
                .or_insert_with(|| key.to_string());
        }
    }
    source_keys
}

/// Project one selected pool's declarative strategy, priming and quota policy.
/// Runtime membership refresh must reuse this projection rather than inventing routing defaults.
#[must_use]
pub fn selected_auth_pool_routing(
    config: &bcode_config::BcodeConfig,
    auth_pool: Option<&str>,
) -> bcode_model::ProviderAuthPoolRouting {
    let Some(auth_pool) = auth_pool else {
        return bcode_model::ProviderAuthPoolRouting::default();
    };
    let Some(pool) = config.auth.pools.get(auth_pool) else {
        return bcode_model::ProviderAuthPoolRouting::default();
    };
    let required_windows = pool.priming.required_windows.clone();
    // Naming every field makes the compiler report a quota setting that is not passed on.
    let bcode_config::AuthPoolQuotaConfig {
        unknown_cooldown,
        rate_limit_cooldown,
        weekly_cooldown,
    } = pool.quota.clone();
    bcode_model::ProviderAuthPoolRouting {
        strategy: Some(match pool.strategy {
            bcode_config::AuthPoolStrategy::Failover => "failover".to_string(),
            bcode_config::AuthPoolStrategy::RoundRobin => "round_robin".to_string(),
        }),
        priming_enabled: pool.priming.enabled,
        priming_include_primary: pool.priming.include_primary,
        priming_reprime_after: pool.priming.reprime_after.clone(),
        priming_provider_windows: pool.priming.provider_windows,
        priming_fallback_reprime_after: pool.priming.fallback_reprime_after.clone(),
        priming_required_windows: required_windows,
        quota: Some(Box::new(bcode_model::ProviderAuthPoolQuota {
            unknown_cooldown,
            rate_limit_cooldown,
            weekly_cooldown,
        })),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn an_aws_account_needs_a_source_of_credentials() {
        let context = |backend: &str, attributes: &[(&str, &str)], env: &[(&str, &str)]| {
            let texts = |pairs: &[(&str, &str)]| {
                pairs
                    .iter()
                    .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
                    .collect::<std::collections::BTreeMap<_, _>>()
            };
            bcode_model::ProviderRequestContext {
                auth: Some(bcode_model::ProviderAuthContext {
                    backend: Some(backend.to_owned()),
                    attributes: texts(attributes),
                    ..Default::default()
                }),
                env: texts(env),
                ..Default::default()
            }
        };
        for (accepted, context) in [
            (true, context("aws_default_chain", &[], &[])),
            (true, context("aws", &[("profile", "admin")], &[])),
            (true, context("aws", &[], &[("AWS_PROFILE", "admin")])),
            (
                true,
                context(
                    "aws",
                    &[],
                    &[
                        ("AWS_ACCESS_KEY_ID", "id"),
                        ("AWS_SECRET_ACCESS_KEY", "key"),
                    ],
                ),
            ),
            (false, context("aws", &[], &[])),
            (false, context("aws", &[("profile", " ")], &[])),
            (false, context("aws", &[], &[("AWS_ACCESS_KEY_ID", "id")])),
            (false, context("sshenv", &[("profile", "admin")], &[])),
            (false, bcode_model::ProviderRequestContext::default()),
        ] {
            assert_eq!(super::can_authenticate(&context), accepted, "{context:?}");
        }
    }

    #[test]
    fn environment_invocation_requires_declaration_and_unambiguous_keys() {
        use bcode_provider_auth_models::{
            AUTH_PROVIDER_CONTRIBUTION_SCHEMA_VERSION, AuthMethodContribution,
            AuthProviderContribution, AuthSecretField, AuthSecretValidation,
        };
        let contribution = AuthProviderContribution {
            purpose: bcode_provider_auth_models::AuthProviderPurpose::Bcode,
            external_sources: Vec::new(),
            schema_version: AUTH_PROVIDER_CONTRIBUTION_SCHEMA_VERSION,
            provider_id: "test-provider".into(),
            display_name: "Test provider".into(),
            methods: vec![AuthMethodContribution::SecretFields {
                method_id: "api_key".into(),
                display_name: "API key".into(),
                fields: vec![AuthSecretField {
                    credential_id: "api_key".into(),
                    storage_key: "BCODE_TEST_KEY".into(),
                    prompt: "API key".into(),
                    optional: false,
                    validation: AuthSecretValidation {
                        min_bytes: Some(1),
                        max_bytes: Some(64),
                        required_prefix: None,
                    },
                    discovery_sources: Vec::new(),
                    invocation_env: vec!["BCODE_TEST_KEY".into(), "TEST_KEY".into()],
                }],
                supports_verification: false,
                supports_revocation: false,
            }],
        };
        let context = super::resolve_declared_environment_context_with(&contribution, |name| {
            (name == "TEST_KEY").then(|| "secret".into())
        })
        .unwrap();
        assert_eq!(
            context.auth.unwrap().credentials["api_key"]
                .source
                .as_deref(),
            Some("TEST_KEY")
        );
        assert!(super::resolve_declared_environment_context_with(&contribution, |_| None).is_err());
        assert_eq!(
            super::resolve_declared_environment_context_with(
                &contribution,
                |_| Some(String::new())
            )
            .unwrap_err(),
            "provider environment credential is invalid"
        );
        assert_eq!(
            super::resolve_declared_environment_context_with(&contribution, |name| Some(
                name.into()
            ))
            .unwrap_err(),
            "provider environment credentials conflict"
        );
        let mut undeclared = contribution.clone();
        if let AuthMethodContribution::SecretFields { fields, .. } = &mut undeclared.methods[0] {
            fields[0].invocation_env.clear();
        }
        assert!(
            super::resolve_declared_environment_context_with(&undeclared, |_| Some(
                "secret".into()
            ))
            .is_err()
        );
        let mut ambiguous = contribution;
        ambiguous.methods.push(ambiguous.methods[0].clone());
        assert!(
            super::resolve_declared_environment_context_with(&ambiguous, |_| Some("secret".into()))
                .is_err()
        );
        let mut invalid = ambiguous;
        if let AuthMethodContribution::SecretFields { fields, .. } = &mut invalid.methods[0] {
            fields[0].invocation_env = vec!["TEST_KEY".into(), "TEST_KEY".into()];
        }
        assert!(invalid.validate().is_err());
    }

    #[test]
    fn explicit_profile_rejects_blank_selection_before_materialization() {
        let config = bcode_config::BcodeConfig::default();
        for (provider, profile) in [("", "profile"), ("provider", ""), ("provider", " \t")] {
            assert_eq!(
                super::resolve_explicit_profile_context(&config, provider, profile).unwrap_err(),
                "an explicit provider and auth profile are required"
            );
        }
    }
    #[test]
    fn explicit_profile_rejects_unverifiable_ownership_before_materialization() {
        for (owner, provider) in [
            (None, Some("provider")),
            (Some(""), Some("provider")),
            (Some("other-plugin"), Some("provider")),
            (Some("plugin"), None),
            (Some("plugin"), Some(" \t")),
        ] {
            let mut config = bcode_config::BcodeConfig::default();
            config.auth.profiles.insert(
                "selected".into(),
                bcode_config::AuthProfileConfig {
                    backend: "sshenv".into(),
                    owner_plugin_id: owner.map(str::to_owned),
                    provider_id: provider.map(str::to_owned),
                    ..Default::default()
                },
            );
            assert_eq!(
                super::resolve_explicit_profile_context(&config, "plugin", "selected").unwrap_err(),
                "selected auth profile ownership cannot be verified"
            );
        }
    }

    #[test]
    fn owned_judgement_profile_distinguishes_provider_id_from_plugin_id() {
        let mut config = bcode_config::BcodeConfig::default();
        config.auth.profiles.insert(
            "jev".into(),
            bcode_config::AuthProfileConfig {
                backend: "aws".into(),
                owner_plugin_id: Some("bcode.jev".into()),
                provider_id: Some("jev".into()),
                scheme: Some("api_key".into()),
                map: BTreeMap::from([(
                    "api_key".into(),
                    bcode_config::AuthCredentialMapping {
                        env: Some("BCODE_JEV_API_KEY".into()),
                        key: None,
                    },
                )]),
                settings: BTreeMap::from([("env.BCODE_JEV_API_KEY".into(), "test-only".into())]),
            },
        );
        let runtime = bcode_config::RuntimeAuthSubscriptions::default();
        let context =
            super::resolve_owned_profile_context_with(&config, &runtime, "jev", "bcode.jev", "jev")
                .unwrap();
        assert_eq!(context.auth_profile.as_deref(), Some("jev"));
        assert_eq!(
            context.auth.unwrap().credentials["api_key"].value,
            "test-only"
        );
        for (provider, owner) in [("other", "bcode.jev"), ("jev", "bcode.other")] {
            assert!(
                super::resolve_owned_profile_context_with(
                    &config, &runtime, provider, owner, "jev",
                )
                .is_err()
            );
        }
    }

    #[test]
    fn explicit_preference_updates_only_matching_owned_state() {
        let mut config = bcode_config::BcodeConfig::default();
        config.auth.pools.insert(
            "pool".into(),
            bcode_config::AuthPoolConfig {
                profiles: vec!["a".into(), "b".into()],
                ..bcode_config::AuthPoolConfig::default()
            },
        );
        let mut subscriptions = bcode_config::RuntimeAuthSubscriptions::default();
        let mut routing = super::auth_pool_state::AuthPoolState::default();
        routing.pools.insert(
            "pool".into(),
            super::auth_pool_state::AuthPoolRoutingState {
                last_selected_profile: Some("b".into()),
            },
        );
        let untouched = routing.clone();
        assert!(
            super::update_auth_pool_preference(
                &config,
                &mut subscriptions,
                &mut routing,
                "pool",
                Some("unknown")
            )
            .is_err()
        );
        assert_eq!(routing, untouched);
        assert!(subscriptions.pools.is_empty());
        super::update_auth_pool_preference(
            &config,
            &mut subscriptions,
            &mut routing,
            "pool",
            Some("a"),
        )
        .expect("valid preference");
        assert_eq!(
            subscriptions.pools["pool"].preferred_profile.as_deref(),
            Some("a")
        );
        assert_eq!(routing.pools["pool"].last_selected_profile, None);
        assert_eq!(
            untouched.pools["pool"].last_selected_profile.as_deref(),
            Some("b")
        );
    }
    use super::*;

    fn legacy_openai_method(
        mode: &bcode_config::AuthMode,
    ) -> bcode_provider_auth_models::AuthMethodContribution {
        match mode {
            bcode_config::AuthMode::ApiKey => {
                bcode_provider_auth_models::AuthMethodContribution::SecretFields {
                    method_id: "api_key".to_owned(),
                    display_name: "API key".to_owned(),
                    fields: vec![bcode_provider_auth_models::AuthSecretField {
                        invocation_env: Vec::new(),
                        discovery_sources: Vec::new(),
                        credential_id: "api_key".to_owned(),
                        storage_key: "BCODE_OPENAI_API_KEY".to_owned(),
                        prompt: "OpenAI API key".to_owned(),
                        optional: false,
                        validation: bcode_provider_auth_models::AuthSecretValidation::default(),
                    }],
                    supports_verification: false,
                    supports_revocation: false,
                }
            }
            bcode_config::AuthMode::ChatGpt => {
                bcode_provider_auth_models::AuthMethodContribution::Interactive {
                    method_id: "chatgpt".to_owned(),
                    display_name: "ChatGPT".to_owned(),
                    credentials: [
                        ("access_token", "BCODE_OPENAI_CODEX_ACCESS_TOKEN"),
                        ("refresh_token", "BCODE_OPENAI_CODEX_REFRESH_TOKEN"),
                        ("id_token", "BCODE_OPENAI_CODEX_ID_TOKEN"),
                        ("expires_at", "BCODE_OPENAI_CODEX_EXPIRES_AT"),
                        ("account_id", "BCODE_OPENAI_CODEX_ACCOUNT_ID"),
                    ]
                    .into_iter()
                    .map(|(credential_id, storage_key)| {
                        bcode_provider_auth_models::AuthCredentialStorage {
                            credential_id: credential_id.to_owned(),
                            storage_key: storage_key.to_owned(),
                        }
                    })
                    .collect(),
                    supports_revocation: false,
                }
            }
        }
    }

    #[test]
    fn bounded_discovery_separates_same_plugin_accounts_and_context() {
        let mut config = bcode_config::BcodeConfig::default();
        let owner = "bcode.openai-compatible";
        for (name, provider) in [("sol-account", "openai"), ("go-account", "opencode-go")] {
            config.auth.profiles.insert(
                name.into(),
                bcode_config::AuthProfileConfig {
                    backend: "sshenv".into(),
                    provider_id: Some(provider.into()),
                    owner_plugin_id: Some(owner.into()),
                    scheme: Some("api_key".into()),
                    ..Default::default()
                },
            );
        }
        let mut runtime = bcode_config::RuntimeAuthSubscriptions::default();
        runtime.profiles.insert(
            "runtime-go".into(),
            bcode_config::RuntimeAuthProfile {
                provider_id: "opencode-go".into(),
                owner_plugin_id: owner.into(),
                backend: "sshenv".into(),
                scheme: "api_key".into(),
                storage_profile: "stored-go".into(),
                vault: "/fixture/go.vault".into(),
                ..Default::default()
            },
        );
        let go = discover_provider_profiles_bounded(&config, "opencode-go", owner, &runtime, 64);
        assert_eq!(go.len(), 2);
        assert!(go.values().all(Result::is_ok));
        assert!(!go.contains_key("sol-account"));
        assert_eq!(
            discover_provider_profiles_bounded(&config, "opencode-go", owner, &runtime, 1).len(),
            1
        );
        assert!(
            discover_provider_profiles_bounded(&config, "opencode-go", owner, &runtime, 0)
                .is_empty()
        );
        assert!(
            discover_provider_profiles_bounded(&config, "opencode-go", "bcode.other", &runtime, 64)
                .is_empty()
        );
        config.active_context = Some("isolated".into());
        let scoped =
            discover_provider_profiles_bounded(&config, "opencode-go", owner, &runtime, 64);
        assert!(!scoped.contains_key("runtime-go"));
        assert!(scoped.values().all(Result::is_err));
    }

    fn legacy_openai_resolved(auth: &bcode_config::AuthProviderConfig) -> ResolvedAuthProfile {
        let mut profile = legacy_openai_profile(auth);
        profile
            .settings
            .insert("device_seal".to_owned(), "off".to_owned());
        ResolvedAuthProfile {
            profile_name: auth.profile.clone(),
            provider_id: "openai".to_owned(),
            owner_plugin_id: "bcode.openai-compatible".to_owned(),
            profile,
            source: AuthProfileSource::Declarative,
        }
    }

    #[test]
    #[cfg(not(feature = "custody-simulation"))]
    fn legacy_openai_api_key_round_trips_through_host_custody() {
        let temp = tempfile::tempdir().expect("tempdir");
        let auth = bcode_config::AuthProviderConfig {
            backend: "sshenv".to_owned(),
            mode: bcode_config::AuthMode::ApiKey,
            profile: "legacy-openai-api".to_owned(),
            vault: Some(temp.path().join("vault")),
        };
        let resolved = legacy_openai_resolved(&auth);
        let method = legacy_openai_method(&auth.mode);
        lifecycle::AuthVaultLifecycle::new(&resolved, "openai", "bcode.openai-compatible", &method)
            .expect("owned legacy lifecycle")
            .upsert(BTreeMap::from([(
                "api_key".to_owned(),
                "legacy-api-key".to_owned(),
            )]))
            .expect("store legacy API key");

        let config = bcode_config::BcodeConfig {
            auth: bcode_config::AuthConfig {
                openai: Some(auth),
                ..bcode_config::AuthConfig::default()
            },
            ..bcode_config::BcodeConfig::default()
        };
        let context = resolve_provider_request_context(ProviderRequestContextResolution {
            config: &config,
            selection: bcode_config::ResolvedModelSelection::default(),
        });
        let semantic = context.auth.expect("host semantic auth");
        assert_eq!(semantic.profile.as_deref(), Some("legacy-openai-api"));
        assert_eq!(semantic.scheme.as_deref(), Some("api_key"));
        assert_eq!(
            semantic
                .credentials
                .get("api_key")
                .map(|credential| credential.value.as_str()),
            Some("legacy-api-key")
        );
    }

    #[test]
    #[cfg(not(feature = "custody-simulation"))]
    fn legacy_openai_chatgpt_round_trips_through_host_custody() {
        let temp = tempfile::tempdir().expect("tempdir");
        let auth = bcode_config::AuthProviderConfig {
            backend: "sshenv".to_owned(),
            mode: bcode_config::AuthMode::ChatGpt,
            profile: "legacy-openai-chatgpt".to_owned(),
            vault: Some(temp.path().join("vault")),
        };
        let resolved = legacy_openai_resolved(&auth);
        let method = legacy_openai_method(&auth.mode);
        lifecycle::AuthVaultLifecycle::new(&resolved, "openai", "bcode.openai-compatible", &method)
            .expect("owned legacy lifecycle")
            .replace_owned(BTreeMap::from([
                ("access_token".to_owned(), "legacy-access".to_owned()),
                ("refresh_token".to_owned(), "legacy-refresh".to_owned()),
                ("expires_at".to_owned(), "12345".to_owned()),
                ("account_id".to_owned(), "account-1".to_owned()),
            ]))
            .expect("store legacy ChatGPT credentials");

        let config = bcode_config::BcodeConfig {
            auth: bcode_config::AuthConfig {
                openai: Some(auth),
                ..bcode_config::AuthConfig::default()
            },
            ..bcode_config::BcodeConfig::default()
        };
        let context = resolve_provider_request_context(ProviderRequestContextResolution {
            config: &config,
            selection: bcode_config::ResolvedModelSelection::default(),
        });
        let semantic = context.auth.expect("host semantic auth");
        assert_eq!(semantic.profile.as_deref(), Some("legacy-openai-chatgpt"));
        assert_eq!(semantic.scheme.as_deref(), Some("chatgpt"));
        assert_eq!(
            semantic
                .credentials
                .get("access_token")
                .map(|credential| credential.value.as_str()),
            Some("legacy-access")
        );
        assert_eq!(
            semantic
                .credentials
                .get("refresh_token")
                .map(|credential| credential.value.as_str()),
            Some("legacy-refresh")
        );
        assert_eq!(
            semantic
                .credentials
                .get("account_id")
                .map(|credential| credential.value.as_str()),
            Some("account-1")
        );
    }

    #[test]
    fn legacy_openai_ownership_fails_before_vault_access() {
        let temp = tempfile::tempdir().expect("tempdir");
        let vault = temp.path().join("must-not-exist");
        let auth = bcode_config::AuthProviderConfig {
            backend: "sshenv".to_owned(),
            mode: bcode_config::AuthMode::ApiKey,
            profile: "legacy-openai".to_owned(),
            vault: Some(vault.clone()),
        };
        let resolved = legacy_openai_resolved(&auth);
        let method = legacy_openai_method(&auth.mode);
        assert!(matches!(
            lifecycle::AuthVaultLifecycle::new(&resolved, "openai", "bcode.other", &method,),
            Err(lifecycle::AuthVaultLifecycleError::Ownership(
                AuthProfileResolutionError::OwnerMismatch { .. }
            ))
        ));
        assert!(!vault.exists());
    }

    #[test]
    fn legacy_openai_profile_is_host_materialized_only_without_explicit_selection() {
        let config = bcode_config::BcodeConfig {
            auth: bcode_config::AuthConfig {
                openai: Some(bcode_config::AuthProviderConfig {
                    backend: "sshenv".to_owned(),
                    mode: bcode_config::AuthMode::ChatGpt,
                    profile: "legacy-openai".to_owned(),
                    vault: Some(PathBuf::from("/missing/legacy-vault")),
                }),
                ..bcode_config::AuthConfig::default()
            },
            ..bcode_config::BcodeConfig::default()
        };
        let legacy = resolve_provider_request_context(ProviderRequestContextResolution {
            config: &config,
            selection: bcode_config::ResolvedModelSelection::default(),
        });
        let auth = legacy.auth.expect("legacy auth is host materialized");
        assert_eq!(legacy.auth_profile.as_deref(), Some("legacy-openai"));
        assert_eq!(auth.profile.as_deref(), Some("legacy-openai"));
        assert_eq!(auth.scheme.as_deref(), Some("chatgpt"));
        assert!(auth.credentials.is_empty());
        assert_ne!(
            auth.diagnostics,
            [] as [bcode_model::ProviderAuthDiagnostic; 0]
        );

        let explicit = resolve_provider_request_context(ProviderRequestContextResolution {
            config: &config,
            selection: bcode_config::ResolvedModelSelection {
                auth_profile: Some("missing-explicit".to_owned()),
                ..bcode_config::ResolvedModelSelection::default()
            },
        });
        assert_eq!(explicit.auth_profile.as_deref(), Some("missing-explicit"));
        assert!(explicit.auth.is_none());
    }

    #[test]
    fn request_context_selected_profile_and_pool_precedence_are_characterized() {
        let profile = |name: &str| bcode_config::AuthProfileConfig {
            backend: "env".to_owned(),
            provider_id: Some("openai".to_owned()),
            owner_plugin_id: Some("bcode.openai-compatible".to_owned()),
            scheme: Some("api_key".to_owned()),
            map: BTreeMap::from([(
                "api_key".to_owned(),
                bcode_config::AuthCredentialMapping {
                    env: Some(format!("BCODE_TEST_{}_KEY", name.to_ascii_uppercase())),
                    key: None,
                },
            )]),
            settings: BTreeMap::new(),
        };
        let config = bcode_config::BcodeConfig {
            auth: bcode_config::AuthConfig {
                profiles: BTreeMap::from([
                    ("custody-one".to_owned(), profile("custody-one")),
                    ("custody-two".to_owned(), profile("custody-two")),
                ]),
                pools: BTreeMap::from([(
                    "custody-test-pool".to_owned(),
                    bcode_config::AuthPoolConfig {
                        profiles: vec!["custody-one".to_owned(), "custody-two".to_owned()],
                        preferred_profile: Some("custody-two".to_owned()),
                        ..bcode_config::AuthPoolConfig::default()
                    },
                )]),
                ..bcode_config::AuthConfig::default()
            },
            ..bcode_config::BcodeConfig::default()
        };

        let selected = resolve_provider_request_context(ProviderRequestContextResolution {
            config: &config,
            selection: bcode_config::ResolvedModelSelection {
                auth_profile: Some("custody-one".to_owned()),
                ..bcode_config::ResolvedModelSelection::default()
            },
        });
        assert_eq!(selected.auth_profile.as_deref(), Some("custody-one"));
        assert_eq!(
            selected.auth.and_then(|auth| auth.scheme).as_deref(),
            Some("api_key")
        );

        let pooled = resolve_provider_request_context(ProviderRequestContextResolution {
            config: &config,
            selection: bcode_config::ResolvedModelSelection {
                auth_profile: Some("custody-one".to_owned()),
                auth_pool: Some("custody-test-pool".to_owned()),
                ..bcode_config::ResolvedModelSelection::default()
            },
        });
        assert_eq!(pooled.auth_candidates.len(), 2);
        assert_eq!(pooled.auth_profile.as_deref(), Some("custody-two"));
        assert_eq!(
            pooled
                .auth_candidates
                .iter()
                .map(|candidate| candidate.profile.as_deref())
                .collect::<Vec<_>>(),
            vec![Some("custody-two"), Some("custody-one")]
        );
    }

    #[test]
    fn explicitly_selected_runtime_account_materializes_only_for_its_owner() {
        let config = bcode_config::BcodeConfig::default();
        let registry = bcode_config::RuntimeAuthSubscriptions {
            profiles: BTreeMap::from([(
                "custom-account".to_owned(),
                bcode_config::RuntimeAuthProfile {
                    provider_id: "example".to_owned(),
                    owner_plugin_id: "example.plugin".to_owned(),
                    backend: "sshenv".to_owned(),
                    scheme: "oauth".to_owned(),
                    storage_profile: "stored-account".to_owned(),
                    vault: PathBuf::from("/fixture/vault"),
                    map: BTreeMap::new(),
                    device_seal: None,
                },
            )]),
            ..Default::default()
        };
        for owner in [None, Some("foreign.plugin"), Some("example.plugin")] {
            let profile = runtime_pool_candidate_profile(
                &config,
                &registry,
                "arbitrary-pool",
                "custom-account",
                owner,
            );
            assert_eq!(profile.is_some(), owner == Some("example.plugin"));
            if let Some(profile) = profile {
                assert_eq!(profile.settings["profile"], "stored-account");
            }
            let mut calls = 0;
            let context = resolve_provider_request_context_with_resolver(
                ProviderRequestContextResolution {
                    config: &config,
                    selection: bcode_config::ResolvedModelSelection {
                        provider_plugin_id: owner.map(str::to_owned),
                        auth_profile: Some("custom-account".to_owned()),
                        ..Default::default()
                    },
                },
                &registry,
                |name, profile| {
                    calls += 1;
                    assert_eq!(name, "custom-account");
                    assert_eq!(profile.settings["profile"], "stored-account");
                    ResolvedProviderAuth {
                        auth: bcode_model::ProviderAuthContext {
                            scheme: profile.scheme.clone(),
                            ..Default::default()
                        },
                        env: BTreeMap::new(),
                    }
                },
            );
            assert_eq!(calls, usize::from(owner == Some("example.plugin")));
            assert_eq!(context.auth.is_some(), owner == Some("example.plugin"));
        }
    }

    #[test]
    fn context_pool_ignores_ambient_runtime_members_and_preferences() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("bcode.toml");
        std::fs::write(
            &path,
            r#"
[contexts]
active = "custom"
[contexts.entries.custom.model]
provider_plugin_id = "example.plugin"
auth_pool = "pool"
[contexts.entries.custom.auth.profiles.account]
backend = "env"
provider_id = "example"
owner_plugin_id = "example.plugin"
[contexts.entries.custom.auth.pools.pool]
profiles = ["account"]
"#,
        )
        .unwrap();
        let config = bcode_config::load_config_from_paths(&[path]).unwrap();
        let pool = bcode_config::contexts::qualify("custom", "pool").unwrap();
        let registry = bcode_config::RuntimeAuthSubscriptions {
            pools: BTreeMap::from([(
                pool,
                bcode_config::RuntimeAuthSubscriptionPool {
                    preferred_profile: Some("foreign-account".to_owned()),
                    profiles: vec![bcode_config::RuntimeAuthSubscriptionProfile {
                        auth_profile: "foreign-account".to_owned(),
                        ..Default::default()
                    }],
                    ..Default::default()
                },
            )]),
            ..Default::default()
        };
        let mut names = Vec::new();
        let context = resolve_provider_request_context_with_resolver(
            ProviderRequestContextResolution {
                config: &config,
                selection: config.resolved_model_selection(),
            },
            &registry,
            |name, _| {
                names.push(name.to_owned());
                ResolvedProviderAuth::default()
            },
        );
        assert_eq!(names, vec!["ctx-6-custom-account"]);
        assert_eq!(context.auth_candidates.len(), 1);
        assert_eq!(
            context.auth_profile.as_deref(),
            Some("ctx-6-custom-account")
        );
        assert!(!request_needs_runtime_registry(
            &ProviderRequestContextResolution {
                config: &config,
                selection: config.resolved_model_selection()
            }
        ));
    }

    #[test]
    fn strict_pool_owner_must_match_even_when_members_are_compatible() {
        let mut config = bcode_config::BcodeConfig::default();
        config.auth.profiles.insert(
            "account".to_owned(),
            bcode_config::AuthProfileConfig {
                backend: "env".to_owned(),
                owner_plugin_id: Some("example.plugin".to_owned()),
                ..Default::default()
            },
        );
        config.auth.pools.insert(
            "pool".to_owned(),
            bcode_config::AuthPoolConfig {
                profiles: vec!["account".to_owned()],
                provider_plugin_id: Some("example.plugin".to_owned()),
                ..Default::default()
            },
        );
        let request = ProviderRequestContextResolution {
            config: &config,
            selection: bcode_config::ResolvedModelSelection {
                provider_plugin_id: Some("example.plugin".to_owned()),
                auth_pool: Some("pool".to_owned()),
                ..Default::default()
            },
        };
        for owner in ["example.plugin", "foreign.plugin", ""] {
            let registry = bcode_config::RuntimeAuthSubscriptions {
                pools: BTreeMap::from([(
                    "pool".to_owned(),
                    bcode_config::RuntimeAuthSubscriptionPool {
                        owner_plugin_id: Some(owner.to_owned()),
                        ..Default::default()
                    },
                )]),
                ..Default::default()
            };
            assert_eq!(
                validate_runtime_pool_selection(&request, &registry).is_ok(),
                owner == "example.plugin"
            );
        }
    }

    #[test]
    fn strict_selection_checks_declared_ownership_for_primary_and_pool_members() {
        let mut config = bcode_config::BcodeConfig::default();
        config.auth.profiles.insert(
            "account".to_owned(),
            bcode_config::AuthProfileConfig {
                backend: "env".to_owned(),
                owner_plugin_id: Some("example.plugin".to_owned()),
                ..Default::default()
            },
        );
        config.auth.pools.insert(
            "pool".to_owned(),
            bcode_config::AuthPoolConfig {
                profiles: vec!["account".to_owned()],
                ..Default::default()
            },
        );
        let registry = bcode_config::RuntimeAuthSubscriptions::default();
        for owner in [None, Some("foreign.plugin"), Some("example.plugin")] {
            let request = ProviderRequestContextResolution {
                config: &config,
                selection: bcode_config::ResolvedModelSelection {
                    provider_plugin_id: owner.map(str::to_owned),
                    auth_profile: Some("account".to_owned()),
                    auth_pool: Some("pool".to_owned()),
                    ..Default::default()
                },
            };
            let expected = owner == Some("example.plugin");
            assert_eq!(
                validate_runtime_account_selection(&request, &registry).is_ok(),
                expected
            );
            assert_eq!(
                validate_runtime_pool_selection(&request, &registry).is_ok(),
                expected
            );
        }
    }

    #[test]
    fn strict_pool_selection_rejects_missing_empty_and_dangling_members() {
        let mut config = bcode_config::BcodeConfig::default();
        let selection = bcode_config::ResolvedModelSelection {
            auth_pool: Some("custom-pool".to_owned()),
            provider_plugin_id: Some("example.plugin".to_owned()),
            ..Default::default()
        };
        let registry = bcode_config::RuntimeAuthSubscriptions::default();
        assert!(
            validate_runtime_pool_selection(
                &ProviderRequestContextResolution {
                    config: &config,
                    selection: selection.clone()
                },
                &registry
            )
            .is_err()
        );
        config.auth.pools.insert(
            "custom-pool".to_owned(),
            bcode_config::AuthPoolConfig::default(),
        );
        assert!(
            validate_runtime_pool_selection(
                &ProviderRequestContextResolution {
                    config: &config,
                    selection: selection.clone()
                },
                &registry
            )
            .is_err()
        );
        config
            .auth
            .pools
            .get_mut("custom-pool")
            .unwrap()
            .profiles
            .push("missing-member".to_owned());
        assert!(
            validate_runtime_pool_selection(
                &ProviderRequestContextResolution {
                    config: &config,
                    selection
                },
                &registry
            )
            .is_err()
        );
    }

    #[test]
    fn strict_resolution_rejects_missing_explicit_account_without_substitution() {
        let config = bcode_config::BcodeConfig::default();
        let result = try_resolve_with_registry_loader(
            ProviderRequestContextResolution {
                config: &config,
                selection: bcode_config::ResolvedModelSelection {
                    provider_plugin_id: Some("example.plugin".to_owned()),
                    auth_profile: Some("missing-account".to_owned()),
                    ..Default::default()
                },
            },
            || Ok(bcode_config::RuntimeAuthSubscriptions::default()),
        );
        assert!(result.is_err());
    }

    #[test]
    fn strict_resolution_propagates_required_registry_failure() {
        let config = bcode_config::BcodeConfig::default();
        for selection in [
            bcode_config::ResolvedModelSelection {
                auth_profile: Some("runtime-account".to_owned()),
                ..Default::default()
            },
            bcode_config::ResolvedModelSelection {
                auth_pool: Some("runtime-pool".to_owned()),
                ..Default::default()
            },
        ] {
            let result = try_resolve_with_registry_loader(
                ProviderRequestContextResolution {
                    config: &config,
                    selection,
                },
                || {
                    Err(bcode_config::ConfigError::Composition {
                        message: "registry requires maintenance".to_owned(),
                    })
                },
            );
            assert!(result.is_err());
        }
        let context = try_resolve_with_registry_loader(
            ProviderRequestContextResolution {
                config: &config,
                selection: bcode_config::ResolvedModelSelection::default(),
            },
            || panic!("unrelated requests must not read auth metadata"),
        )
        .unwrap();
        assert!(context.auth.is_none());
    }

    #[test]
    fn standalone_runtime_selection_loads_registry_without_a_pool() {
        let config = bcode_config::BcodeConfig::default();
        let mut loaded = false;
        let context = resolve_provider_request_context_with_registry_loader(
            ProviderRequestContextResolution {
                config: &config,
                selection: bcode_config::ResolvedModelSelection {
                    provider_plugin_id: Some("example.plugin".to_owned()),
                    auth_profile: Some("enrolled-account".to_owned()),
                    ..Default::default()
                },
            },
            || {
                loaded = true;
                bcode_config::RuntimeAuthSubscriptions {
                    profiles: BTreeMap::from([(
                        "enrolled-account".to_owned(),
                        bcode_config::RuntimeAuthProfile {
                            provider_id: "example".to_owned(),
                            owner_plugin_id: "example.plugin".to_owned(),
                            backend: "env".to_owned(),
                            scheme: "test-scheme".to_owned(),
                            storage_profile: "stored-account".to_owned(),
                            vault: PathBuf::from("unused"),
                            map: BTreeMap::new(),
                            device_seal: None,
                        },
                    )]),
                    ..Default::default()
                }
            },
        );
        assert!(loaded);
        assert_eq!(context.auth.unwrap().scheme.as_deref(), Some("test-scheme"));
        assert!(context.auth_pool.is_none());
    }

    #[test]
    fn request_context_uses_supplied_runtime_subscriptions() {
        let config = bcode_config::BcodeConfig::default();
        let request = || ProviderRequestContextResolution {
            config: &config,
            selection: bcode_config::ResolvedModelSelection {
                auth_pool: Some("explicit-pool".into()),
                provider_plugin_id: Some("example.plugin".into()),
                ..Default::default()
            },
        };
        let registry = bcode_config::RuntimeAuthSubscriptions {
            pools: BTreeMap::from([(
                "explicit-pool".into(),
                bcode_config::RuntimeAuthSubscriptionPool {
                    preferred_profile: Some("explicit-profile".into()),
                    owner_plugin_id: Some("example.plugin".into()),
                    profiles: vec![bcode_config::RuntimeAuthSubscriptionProfile {
                        auth_profile: "explicit-profile".into(),
                        storage_profile: "stored-profile".into(),
                        vault: PathBuf::from("/fixture/auth.vault"),
                        provider: "openai".into(),
                        scheme: "api_key".into(),
                        ..Default::default()
                    }],
                    ..Default::default()
                },
            )]),
            ..Default::default()
        };
        let mut resolved_profiles = Vec::new();
        let controlled = resolve_provider_request_context_with_resolver(
            request(),
            &registry,
            |name, profile| {
                resolved_profiles.push(name.to_owned());
                assert_eq!(profile.backend, "sshenv");
                ResolvedProviderAuth {
                    auth: bcode_model::ProviderAuthContext {
                        scheme: profile.scheme.clone(),
                        ..bcode_model::ProviderAuthContext::default()
                    },
                    env: BTreeMap::from([("fixture".into(), "controlled".into())]),
                }
            },
        );
        assert_eq!(resolved_profiles, ["explicit-profile"]);
        assert_eq!(
            controlled.env.get("fixture").map(String::as_str),
            Some("controlled")
        );
        assert_eq!(controlled.auth_candidates.len(), 1);
        assert_eq!(controlled.auth_profile.as_deref(), Some("explicit-profile"));
        assert_eq!(
            controlled
                .auth
                .as_ref()
                .and_then(|auth| auth.scheme.as_deref()),
            Some("api_key")
        );
        let empty = resolve_provider_request_context_with_resolver(
            request(),
            &bcode_config::RuntimeAuthSubscriptions::default(),
            |_, _| panic!("empty pool must not acquire profile credentials"),
        );
        assert_eq!(
            empty.auth_candidates,
            [] as [bcode_model::ProviderAuthCandidate; 0]
        );
        assert!(empty.auth.is_none());
    }

    #[test]
    fn request_context_missing_profile_is_explicit_and_does_not_fallback() {
        let context = resolve_provider_request_context(ProviderRequestContextResolution {
            config: &bcode_config::BcodeConfig::default(),
            selection: bcode_config::ResolvedModelSelection {
                auth_profile: Some("missing".to_owned()),
                ..bcode_config::ResolvedModelSelection::default()
            },
        });
        assert_eq!(context.auth_profile.as_deref(), Some("missing"));
        assert!(context.auth.is_none());
        assert_eq!(
            context.auth_candidates,
            [] as [bcode_model::ProviderAuthCandidate; 0]
        );
        assert!(context.env.is_empty());
    }

    #[test]
    fn fresh_provider_lookup_is_unconfigured_without_hiding_dangling_selections() {
        assert_eq!(
            lookup_auth_provider_profile(
                &bcode_config::BcodeConfig::default(),
                "exa",
                "bcode.web-search",
                None,
                &bcode_config::RuntimeAuthSubscriptions::default(),
            )
            .expect("fresh provider lookup"),
            AuthProviderProfileLookup::Unconfigured {
                profile_name: "exa".to_owned(),
            }
        );

        let config = bcode_config::BcodeConfig {
            auth: bcode_config::AuthConfig {
                bindings: BTreeMap::from([(
                    "exa".to_owned(),
                    bcode_config::AuthBindingConfig {
                        profile: Some("missing".to_owned()),
                    },
                )]),
                ..bcode_config::AuthConfig::default()
            },
            ..bcode_config::BcodeConfig::default()
        };
        assert!(matches!(
            lookup_auth_provider_profile(
                &config,
                "exa",
                "bcode.web-search",
                None,
                &bcode_config::RuntimeAuthSubscriptions::default(),
            ),
            Err(AuthProfileResolutionError::MissingProfile { profile, .. })
                if profile == "missing"
        ));
        assert!(matches!(
            lookup_auth_provider_profile(
                &bcode_config::BcodeConfig::default(),
                "exa",
                "bcode.web-search",
                Some("missing"),
                &bcode_config::RuntimeAuthSubscriptions::default(),
            ),
            Err(AuthProfileResolutionError::MissingProfile { profile, .. })
                if profile == "missing"
        ));
    }

    #[test]
    fn unowned_declarative_profile_fails_closed() {
        for (provider_id, owner_plugin_id, missing) in [
            (None, Some("bcode.web-search".to_owned()), "provider_id"),
            (Some("exa".to_owned()), None, "owner_plugin_id"),
        ] {
            let config = bcode_config::BcodeConfig {
                auth: bcode_config::AuthConfig {
                    profiles: BTreeMap::from([(
                        "exa".to_owned(),
                        bcode_config::AuthProfileConfig {
                            backend: "sshenv".to_owned(),
                            provider_id,
                            owner_plugin_id,
                            scheme: Some("api_key".to_owned()),
                            ..bcode_config::AuthProfileConfig::default()
                        },
                    )]),
                    ..bcode_config::AuthConfig::default()
                },
                ..bcode_config::BcodeConfig::default()
            };
            assert!(matches!(
                resolve_auth_provider_profile(
                    &config,
                    "exa",
                    "bcode.web-search",
                    Some("exa"),
                    &bcode_config::RuntimeAuthSubscriptions::default(),
                ),
                Err(AuthProfileResolutionError::OwnershipUnverifiable {
                    missing: actual,
                    ..
                }) if actual == missing
            ));
        }
    }

    #[test]
    fn owned_profile_metadata_resolves_pool_member_without_materializing_credentials() {
        let config = bcode_config::BcodeConfig::default();
        let runtime = pool_member_runtime(None, Some("bcode.openai-compatible"));
        let resolved = super::resolve_owned_profile_metadata_with(
            &config,
            &runtime,
            "bcode.openai-compatible",
            "openai-2",
        )
        .unwrap();
        assert_eq!(resolved.provider_id, "openai");
        assert_eq!(resolved.owner_plugin_id, "bcode.openai-compatible");
        assert_eq!(resolved.profile_name, "openai-2");
        // The fixture's vault is not opened by metadata resolution.
        assert_eq!(resolved.source, super::AuthProfileSource::Runtime);
    }

    #[test]
    fn owned_profile_metadata_rejects_ambiguous_foreign_and_missing_profiles() {
        let config = bcode_config::BcodeConfig::default();
        let runtime = pool_member_runtime(None, Some("bcode.openai-compatible"));
        for (owner, profile) in [
            ("bcode.foreign", "openai-2"),
            ("bcode.openai-compatible", "missing"),
        ] {
            assert!(
                super::resolve_owned_profile_metadata_with(&config, &runtime, owner, profile)
                    .is_err()
            );
        }
        for field in ["provider", "owner", "destination"] {
            let mut runtime = runtime.clone();
            let mut conflicting = runtime.pools["openai"].clone();
            let member = &mut conflicting.profiles[0];
            match field {
                "provider" => member.provider = "openrouter".into(),
                "owner" => member.owner_plugin_id = Some("bcode.foreign".into()),
                _ => member.storage_profile = "different-account".into(),
            }
            runtime.pools.insert("conflicting".into(), conflicting);
            assert!(
                super::resolve_owned_profile_metadata_with(
                    &config,
                    &runtime,
                    "bcode.openai-compatible",
                    "openai-2",
                )
                .is_err()
            );
        }
    }

    #[test]
    fn owned_profile_metadata_never_falls_back_from_invalid_declaration() {
        let runtime = pool_member_runtime(None, Some("bcode.openai-compatible"));
        let mut config = bcode_config::BcodeConfig::default();
        config.auth.profiles.insert(
            "openai-2".into(),
            bcode_config::AuthProfileConfig {
                backend: "not-a-credential-backend".into(),
                provider_id: Some("openai".into()),
                owner_plugin_id: Some("bcode.foreign".into()),
                ..Default::default()
            },
        );
        assert!(
            super::resolve_owned_profile_metadata_with(
                &config,
                &runtime,
                "bcode.openai-compatible",
                "openai-2",
            )
            .is_err()
        );
        config
            .auth
            .profiles
            .get_mut("openai-2")
            .unwrap()
            .owner_plugin_id = Some("bcode.openai-compatible".into());
        // An unsupported credential backend is harmless during metadata-only inspection.
        assert!(
            super::resolve_owned_profile_metadata_with(
                &config,
                &runtime,
                "bcode.openai-compatible",
                "openai-2",
            )
            .is_ok()
        );
    }

    #[test]
    fn owned_profile_metadata_checks_runtime_registration_and_context_isolation() {
        let mut config = bcode_config::BcodeConfig::default();
        let mut runtime = pool_member_runtime(None, Some("bcode.openai-compatible"));
        runtime.profiles.insert(
            "openai-2".into(),
            bcode_config::RuntimeAuthProfile {
                provider_id: "openrouter".into(),
                owner_plugin_id: "bcode.foreign".into(),
                backend: "sshenv".into(),
                scheme: "api_key".into(),
                storage_profile: "foreign-account".into(),
                vault: PathBuf::from("/fixture/not-opened"),
                map: BTreeMap::new(),
                device_seal: None,
            },
        );
        // An invalid top-level registration must not fall through to a valid pool member.
        assert!(
            super::resolve_owned_profile_metadata_with(
                &config,
                &runtime,
                "bcode.openai-compatible",
                "openai-2",
            )
            .is_err()
        );
        runtime
            .profiles
            .get_mut("openai-2")
            .unwrap()
            .owner_plugin_id = "bcode.openai-compatible".into();
        let resolved = super::resolve_owned_profile_metadata_with(
            &config,
            &runtime,
            "bcode.openai-compatible",
            "openai-2",
        )
        .unwrap();
        assert_eq!(resolved.provider_id, "openrouter");
        config.active_context = Some("isolated".into());
        assert!(
            super::resolve_owned_profile_metadata_with(
                &config,
                &runtime,
                "bcode.openai-compatible",
                "openai-2",
            )
            .is_err()
        );
    }

    fn pool_member_runtime(
        member_owner: Option<&str>,
        pool_owner: Option<&str>,
    ) -> bcode_config::RuntimeAuthSubscriptions {
        bcode_config::RuntimeAuthSubscriptions {
            pools: BTreeMap::from([(
                "openai".to_owned(),
                bcode_config::RuntimeAuthSubscriptionPool {
                    provider_plugin_id: pool_owner.map(str::to_owned),
                    automatic_group: None,
                    provider_id: None,
                    owner_plugin_id: None,
                    preferred_profile: None,
                    profiles: vec![bcode_config::RuntimeAuthSubscriptionProfile {
                        auth_profile: "openai-2".to_owned(),
                        storage_profile: "openai-2".to_owned(),
                        vault: PathBuf::from("/tmp/openai-vault"),
                        provider: "openai".to_owned(),
                        scheme: "chatgpt".to_owned(),
                        owner_plugin_id: member_owner.map(str::to_owned),
                        map: BTreeMap::new(),
                        device_seal: None,
                    }],
                },
            )]),
            ..bcode_config::RuntimeAuthSubscriptions::default()
        }
    }

    /// Subscription logins historically registered only a pool member, never a top-level runtime
    /// profile. Pool routing reads those members, so lifecycle resolution must too; otherwise a
    /// stale member keeps routing turns while `status`/`logout` report it as not configured.
    #[test]
    fn duplicate_legacy_names_require_identical_account_destinations() {
        let config = bcode_config::BcodeConfig::default();
        let mut runtime = pool_member_runtime(None, Some("bcode.openai-compatible"));
        let copy = runtime.pools["openai"].clone();
        runtime.pools.insert("another-pool".to_owned(), copy);
        assert!(
            resolve_auth_provider_profile(
                &config,
                "openai",
                "bcode.openai-compatible",
                Some("openai-2"),
                &runtime
            )
            .is_ok()
        );
        runtime.pools.get_mut("another-pool").unwrap().profiles[0].storage_profile =
            "different-account".to_owned();
        assert!(matches!(
            resolve_auth_provider_profile(
                &config,
                "openai",
                "bcode.openai-compatible",
                Some("openai-2"),
                &runtime
            ),
            Err(AuthProfileResolutionError::AmbiguousProfile { .. })
        ));
        for pool in ["openai", "another-pool"] {
            assert!(
                runtime_pool_candidate_profile(
                    &config,
                    &runtime,
                    pool,
                    "openai-2",
                    Some("bcode.openai-compatible")
                )
                .is_none()
            );
        }
    }

    #[test]
    fn pool_only_candidates_require_verified_owner_before_materialization() {
        let config = bcode_config::BcodeConfig::default();
        for (member_owner, pool_owner, expected) in [
            (None, None, false),
            (
                Some("foreign.plugin"),
                Some("bcode.openai-compatible"),
                false,
            ),
            (None, Some("bcode.openai-compatible"), true),
        ] {
            let registry = pool_member_runtime(member_owner, pool_owner);
            let (pool_name, pool) = registry.pools.iter().next().unwrap();
            let name = &pool.profiles[0].auth_profile;
            let resolved = runtime_pool_candidate_profile(
                &config,
                &registry,
                pool_name,
                name,
                Some("bcode.openai-compatible"),
            );
            assert_eq!(resolved.is_some(), expected);
            assert!(
                runtime_pool_candidate_profile(&config, &registry, pool_name, name, None).is_none()
            );
        }
    }

    #[test]
    fn profile_discovery_includes_pool_members_and_respects_declarative_shadowing() {
        let mut config = bcode_config::BcodeConfig::default();
        let mut runtime = pool_member_runtime(None, Some("bcode.openai-compatible"));
        runtime.profiles.insert(
            "other".into(),
            bcode_config::RuntimeAuthProfile {
                provider_id: "other-provider".into(),
                owner_plugin_id: "other-plugin".into(),
                ..Default::default()
            },
        );
        let profiles = super::discover_provider_profiles(
            &config,
            "openai",
            "bcode.openai-compatible",
            &runtime,
        );
        assert_eq!(profiles.len(), 2);
        assert_eq!(
            profiles["openai-2"].as_ref().unwrap().profile_name,
            "openai-2"
        );
        assert!(profiles["other"].is_err());
        // An invalid declarative override must not fall back to runtime credentials.
        config.auth.profiles.insert(
            "openai-2".into(),
            bcode_config::AuthProfileConfig::default(),
        );
        assert!(
            super::discover_provider_profiles(
                &config,
                "openai",
                "bcode.openai-compatible",
                &runtime
            )["openai-2"]
                .is_err()
        );
        config.auth.profiles.clear();
        config.active_context = Some("isolated".into());
        assert!(
            super::discover_provider_profiles(
                &config,
                "openai",
                "bcode.openai-compatible",
                &runtime
            )
            .is_empty()
        );
    }

    #[test]
    fn pool_member_only_runtime_profile_resolves_with_pool_ownership() {
        let config = bcode_config::BcodeConfig::default();
        let resolved = resolve_auth_provider_profile(
            &config,
            "openai",
            "bcode.openai-compatible",
            Some("openai-2"),
            &pool_member_runtime(None, Some("bcode.openai-compatible")),
        )
        .expect("pool member resolves");
        assert_eq!(resolved.profile_name, "openai-2");
        assert_eq!(resolved.source, AuthProfileSource::Runtime);
        assert_eq!(resolved.profile.scheme.as_deref(), Some("chatgpt"));
        assert_eq!(
            resolved.profile.settings.get("profile").map(String::as_str),
            Some("openai-2")
        );
        assert_eq!(
            resolved.profile.settings.get("vault").map(String::as_str),
            Some("/tmp/openai-vault")
        );

        // A member-level owner takes precedence and still must match the caller.
        assert!(matches!(
            resolve_auth_provider_profile(
                &config,
                "openai",
                "bcode.openai-compatible",
                Some("openai-2"),
                &pool_member_runtime(Some("bcode.other"), Some("bcode.openai-compatible")),
            ),
            Err(AuthProfileResolutionError::OwnerMismatch { actual, .. })
                if actual == "bcode.other"
        ));
        // Provider mismatch fails closed before ownership.
        assert!(matches!(
            resolve_auth_provider_profile(
                &config,
                "xai",
                "bcode.openai-compatible",
                Some("openai-2"),
                &pool_member_runtime(None, Some("bcode.openai-compatible")),
            ),
            Err(AuthProfileResolutionError::ProviderMismatch { .. })
        ));
        // No verifiable owner anywhere fails closed rather than trusting the caller.
        assert!(matches!(
            resolve_auth_provider_profile(
                &config,
                "openai",
                "bcode.openai-compatible",
                Some("openai-2"),
                &pool_member_runtime(None, None),
            ),
            Err(AuthProfileResolutionError::OwnershipUnverifiable { .. })
        ));
        // Unknown names are still missing.
        assert!(matches!(
            resolve_auth_provider_profile(
                &config,
                "openai",
                "bcode.openai-compatible",
                Some("openai-3"),
                &pool_member_runtime(None, Some("bcode.openai-compatible")),
            ),
            Err(AuthProfileResolutionError::MissingProfile { profile, .. })
                if profile == "openai-3"
        ));
    }

    #[test]
    fn runtime_binding_owner_mismatch_fails_closed() {
        let runtime = bcode_config::RuntimeAuthSubscriptions {
            bindings: BTreeMap::from([(
                "exa".to_owned(),
                bcode_config::RuntimeAuthBinding {
                    profile: "exa".to_owned(),
                    owner_plugin_id: "bcode.other".to_owned(),
                },
            )]),
            profiles: BTreeMap::from([(
                "exa".to_owned(),
                bcode_config::RuntimeAuthProfile {
                    provider_id: "exa".to_owned(),
                    owner_plugin_id: "bcode.web-search".to_owned(),
                    backend: "sshenv".to_owned(),
                    scheme: "api_key".to_owned(),
                    storage_profile: "exa".to_owned(),
                    vault: PathBuf::from("/tmp/exa-vault"),
                    map: BTreeMap::new(),
                    device_seal: None,
                },
            )]),
            ..bcode_config::RuntimeAuthSubscriptions::default()
        };
        assert!(matches!(
            resolve_auth_provider_profile(
                &bcode_config::BcodeConfig::default(),
                "exa",
                "bcode.web-search",
                None,
                &runtime,
            ),
            Err(AuthProfileResolutionError::OwnerMismatch { actual, .. })
                if actual == "bcode.other"
        ));
    }

    #[test]
    fn declarative_binding_precedes_runtime_and_enforces_ownership() {
        let declarative_profile = bcode_config::AuthProfileConfig {
            backend: "sshenv".to_owned(),
            provider_id: Some("exa".to_owned()),
            owner_plugin_id: Some("bcode.web-search".to_owned()),
            scheme: Some("api_key".to_owned()),
            map: BTreeMap::new(),
            settings: BTreeMap::new(),
        };
        let config = bcode_config::BcodeConfig {
            auth: bcode_config::AuthConfig {
                profiles: BTreeMap::from([("exa-work".to_owned(), declarative_profile)]),
                bindings: BTreeMap::from([(
                    "exa".to_owned(),
                    bcode_config::AuthBindingConfig {
                        profile: Some("exa-work".to_owned()),
                    },
                )]),
                ..bcode_config::AuthConfig::default()
            },
            ..bcode_config::BcodeConfig::default()
        };
        let runtime = bcode_config::RuntimeAuthSubscriptions {
            bindings: BTreeMap::from([(
                "exa".to_owned(),
                bcode_config::RuntimeAuthBinding {
                    profile: "runtime-exa".to_owned(),
                    owner_plugin_id: "bcode.web-search".to_owned(),
                },
            )]),
            ..bcode_config::RuntimeAuthSubscriptions::default()
        };

        let resolved =
            resolve_auth_provider_profile(&config, "exa", "bcode.web-search", None, &runtime)
                .expect("declarative binding resolves");
        assert_eq!(resolved.profile_name, "exa-work");
        assert_eq!(resolved.source, AuthProfileSource::Declarative);
        assert!(matches!(
            resolve_auth_provider_profile(&config, "exa", "bcode.other", None, &runtime),
            Err(AuthProfileResolutionError::OwnerMismatch { .. })
        ));
    }

    #[test]
    fn runtime_binding_resolves_only_without_declarative_profile() {
        let runtime = bcode_config::RuntimeAuthSubscriptions {
            bindings: BTreeMap::from([(
                "exa".to_owned(),
                bcode_config::RuntimeAuthBinding {
                    profile: "exa".to_owned(),
                    owner_plugin_id: "bcode.web-search".to_owned(),
                },
            )]),
            profiles: BTreeMap::from([(
                "exa".to_owned(),
                bcode_config::RuntimeAuthProfile {
                    provider_id: "exa".to_owned(),
                    owner_plugin_id: "bcode.web-search".to_owned(),
                    backend: "sshenv".to_owned(),
                    scheme: "api_key".to_owned(),
                    storage_profile: "exa".to_owned(),
                    vault: PathBuf::from("/vault"),
                    map: BTreeMap::from([(
                        "api_key".to_owned(),
                        bcode_config::AuthCredentialMapping {
                            env: None,
                            key: Some("TEST_PROVIDER_API_KEY".to_owned()),
                        },
                    )]),
                    device_seal: Some("off".to_owned()),
                },
            )]),
            ..bcode_config::RuntimeAuthSubscriptions::default()
        };

        let resolved = resolve_auth_provider_profile(
            &bcode_config::BcodeConfig::default(),
            "exa",
            "bcode.web-search",
            None,
            &runtime,
        )
        .expect("runtime profile resolves");
        assert_eq!(resolved.source, AuthProfileSource::Runtime);
        assert_eq!(resolved.profile.provider_id.as_deref(), Some("exa"));
        assert_eq!(
            resolved
                .profile
                .settings
                .get("device_seal")
                .map(String::as_str),
            Some("off")
        );
        assert_eq!(
            resolved
                .profile
                .map
                .get("api_key")
                .and_then(|mapping| mapping.key.as_deref()),
            Some("TEST_PROVIDER_API_KEY")
        );
    }

    #[test]
    fn environment_profile_materializes_chatgpt_credentials_without_vault() {
        let profile = bcode_config::AuthProfileConfig {
            backend: "env".into(),
            provider_id: Some("openai".into()),
            owner_plugin_id: Some("bcode.openai-compatible".into()),
            scheme: Some("chatgpt".into()),
            map: BTreeMap::new(),
            settings: BTreeMap::from([
                ("provider".into(), "openai".into()),
                ("mode".into(), "chatgpt".into()),
                (
                    "env.BCODE_OPENAI_CODEX_ACCESS_TOKEN".into(),
                    "test-access".into(),
                ),
                (
                    "env.BCODE_OPENAI_CODEX_ACCOUNT_ID".into(),
                    "test-account".into(),
                ),
            ]),
        };
        let resolved = resolve_auth_profile("environment-test", &profile);
        let auth = resolved.auth;
        assert_eq!(auth.scheme.as_deref(), Some("chatgpt"));
        assert_eq!(auth.credentials["access_token"].value, "test-access");
        assert_eq!(auth.credentials["account_id"].value, "test-account");
        assert_eq!(resolved.env["BCODE_OPENAI_AUTH_MODE"], "chatgpt");
    }

    #[test]
    fn mapped_api_key_uses_canonical_credential_name() {
        let profile = bcode_config::AuthProfileConfig {
            backend: "sshenv".to_string(),
            provider_id: None,
            owner_plugin_id: None,
            scheme: Some("api_key".to_string()),
            map: BTreeMap::from([(
                "api_key".to_string(),
                bcode_config::AuthCredentialMapping {
                    env: Some("TEST_PROVIDER_KEY".to_string()),
                    key: None,
                },
            )]),
            settings: BTreeMap::new(),
        };
        unsafe {
            std::env::set_var("TEST_PROVIDER_KEY", "secret");
        }
        let resolved = resolve_auth_profile("test", &profile);
        unsafe {
            std::env::remove_var("TEST_PROVIDER_KEY");
        }
        assert_eq!(
            resolved
                .auth
                .credentials
                .get("api_key")
                .map(|credential| credential.value.as_str()),
            Some("secret")
        );
        assert_eq!(
            resolved
                .auth
                .storage
                .get("api_key")
                .map(|storage| storage.key.as_str()),
            Some("TEST_PROVIDER_KEY")
        );
    }

    #[test]
    fn aws_profile_env_mapping_distinguishes_vault_profile_from_aws_named_profile() {
        let mut settings = BTreeMap::from([
            ("provider".to_string(), "aws".to_string()),
            ("profile".to_string(), "bedrock".to_string()),
        ]);
        let mut env = BTreeMap::new();
        // The AWS credential-chain backend: `profile` is an AWS named profile.
        let chain_profile = bcode_config::AuthProfileConfig {
            backend: "aws_default_chain".to_string(),
            settings: settings.clone(),
            ..bcode_config::AuthProfileConfig::default()
        };
        merge_settings_env(&chain_profile, &mut env);
        assert_eq!(env.get("AWS_PROFILE").map(String::as_str), Some("bedrock"));
        assert_eq!(
            env.get("BCODE_BEDROCK_AWS_PROFILE").map(String::as_str),
            Some("bedrock")
        );

        // The vault backend: `profile` is the vault storage profile and must not leak into the
        // AWS SDK profile selection, which would point SigV4 at a nonexistent `~/.aws` profile.
        let mut env = BTreeMap::new();
        let vault_profile = bcode_config::AuthProfileConfig {
            backend: "sshenv".to_string(),
            settings: settings.clone(),
            ..bcode_config::AuthProfileConfig::default()
        };
        merge_settings_env(&vault_profile, &mut env);
        assert!(!env.contains_key("AWS_PROFILE"));
        assert!(!env.contains_key("BCODE_BEDROCK_AWS_PROFILE"));

        // An explicit `aws_profile` opts a vault-backed profile into AWS named-profile selection.
        settings.insert("aws_profile".to_string(), "america-admin".to_string());
        let mut env = BTreeMap::new();
        let vault_profile = bcode_config::AuthProfileConfig {
            backend: "sshenv".to_string(),
            settings,
            ..bcode_config::AuthProfileConfig::default()
        };
        merge_settings_env(&vault_profile, &mut env);
        assert_eq!(
            env.get("AWS_PROFILE").map(String::as_str),
            Some("america-admin")
        );
    }

    #[test]
    fn openai_pool_priming_defers_window_defaults_to_provider() {
        let config = bcode_config::BcodeConfig {
            auth: bcode_config::AuthConfig {
                pools: BTreeMap::from([(
                    "openai".to_string(),
                    bcode_config::AuthPoolConfig {
                        provider_plugin_id: Some("bcode.openai-compatible".to_string()),
                        priming: bcode_config::AuthPoolPrimingConfig {
                            enabled: true,
                            ..bcode_config::AuthPoolPrimingConfig::default()
                        },
                        ..bcode_config::AuthPoolConfig::default()
                    },
                )]),
                ..bcode_config::AuthConfig::default()
            },
            ..bcode_config::BcodeConfig::default()
        };

        let routing = selected_auth_pool_routing(&config, Some("openai"));

        assert!(routing.priming_enabled);
        assert!(routing.priming_required_windows.is_empty());
    }

    #[test]
    fn quota_cooldowns_of_the_pool_reach_the_provider() {
        let mut config = bcode_config::BcodeConfig::default();
        config.auth.pools.insert(
            "work".to_owned(),
            bcode_config::AuthPoolConfig {
                quota: bcode_config::AuthPoolQuotaConfig {
                    unknown_cooldown: Some("10m".to_owned()),
                    rate_limit_cooldown: Some("20m".to_owned()),
                    weekly_cooldown: Some("2d".to_owned()),
                },
                ..bcode_config::AuthPoolConfig::default()
            },
        );

        let routing = selected_auth_pool_routing(&config, Some("work"));

        let quota = routing.quota.expect("the pool's cooldowns");
        assert_eq!(quota.unknown_cooldown.as_deref(), Some("10m"));
        assert_eq!(quota.rate_limit_cooldown.as_deref(), Some("20m"));
        assert_eq!(quota.weekly_cooldown.as_deref(), Some("2d"));
    }

    #[test]
    fn explicit_priming_windows_override_openai_defaults() {
        let config = bcode_config::BcodeConfig {
            auth: bcode_config::AuthConfig {
                pools: BTreeMap::from([(
                    "openai".to_string(),
                    bcode_config::AuthPoolConfig {
                        provider_plugin_id: Some("bcode.openai-compatible".to_string()),
                        priming: bcode_config::AuthPoolPrimingConfig {
                            required_windows: BTreeMap::from([(
                                "custom".to_string(),
                                vec!["daily".to_string()],
                            )]),
                            ..bcode_config::AuthPoolPrimingConfig::default()
                        },
                        ..bcode_config::AuthPoolConfig::default()
                    },
                )]),
                ..bcode_config::AuthConfig::default()
            },
            ..bcode_config::BcodeConfig::default()
        };

        let routing = selected_auth_pool_routing(&config, Some("openai"));

        assert_eq!(
            routing.priming_required_windows,
            BTreeMap::from([("custom".to_string(), vec!["daily".to_string()])])
        );
    }
}

#[cfg(test)]
mod exact_vault_selection_tests {
    use super::*;

    #[test]
    fn nonvault_and_wrong_namespace_reject_before_any_vault_read() {
        let mut profile = bcode_config::AuthProfileConfig {
            backend: "env".into(),
            ..Default::default()
        };
        assert!(resolve_exact_vault_credential("selected", &profile, "api_key", "wrong").is_err());
        profile.backend = "sshenv".into();
        profile
            .settings
            .insert("vault".into(), "/fixture/not-opened/vault".into());
        profile
            .settings
            .insert("profile".into(), "stored-account".into());
        // The profile label and a caller-selected namespace cannot alias the actual
        // vault path/storage-profile pair. This test never creates or reads a vault.
        assert!(
            resolve_exact_vault_credential("selected", &profile, "api_key", "selected").is_err()
        );
        let namespace =
            serde_json::to_string(&("/fixture/not-opened/vault", "stored-account")).unwrap();
        // Even the exact namespace cannot authorize a credential without a mapping.
        assert!(
            resolve_exact_vault_credential("selected", &profile, "api_key", &namespace).is_err()
        );
    }
}

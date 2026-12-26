//! Caller-scoped, secret-free account model discovery and exact selection routing.

use bcode_model::{ModelList, ProviderAccountModels, ProviderRequestContext};
use bcode_session_models::{ClientId, SessionId};

use crate::ServerState;

#[cfg(test)]
mod tests;

const MAX_ACCOUNTS: usize = 64;
const MAX_MODELS: usize = 512;
/// How long materializing an account waits for a credential operation that is in progress.
/// Refreshing an access token exchanges it with the provider, which usually takes a few seconds.
const CREDENTIAL_WAIT: std::time::Duration = std::time::Duration::from_secs(10);
/// Delay between tries while a credential operation is in progress.
const CREDENTIAL_POLL: std::time::Duration = std::time::Duration::from_millis(200);

/// Why an account cannot be used. The message is secret-safe.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct AccountError {
    /// Secret-safe explanation.
    pub message: String,
    /// Whether the same request may succeed shortly without anyone changing anything.
    pub transient: bool,
}

impl AccountError {
    fn transient(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            transient: true,
        }
    }
}

impl From<String> for AccountError {
    fn from(message: String) -> Self {
        Self {
            message,
            transient: false,
        }
    }
}

impl From<&str> for AccountError {
    fn from(message: &str) -> Self {
        message.to_owned().into()
    }
}

impl From<AccountError> for String {
    fn from(error: AccountError) -> Self {
        error.message
    }
}

pub async fn caller_config(
    state: &ServerState,
    client: ClientId,
) -> Result<bcode_config::BcodeConfig, String> {
    let runtime = state.client_runtime_context(client).await;
    explicit_config(runtime.as_ref())
}

pub fn explicit_config(
    runtime: Option<&crate::ClientRuntimeContext>,
) -> Result<bcode_config::BcodeConfig, String> {
    let contents = runtime
        .and_then(|context| context.effective_config_toml.as_deref())
        .ok_or("account selection requires caller configuration")?;
    bcode_config::decode_effective_config(contents)
        .map_err(|_| "caller configuration is unavailable".into())
}

/// Read exactly one canonical event. Cached provider contexts, attached clients and
/// startup configuration cannot authorize a persisted selection after reconnect.
pub async fn authorized_turn_config(
    state: &ServerState,
    session: SessionId,
    runtime: Option<&crate::ClientRuntimeContext>,
    selection: &mut crate::SessionModelSelection,
    trigger_sequence: u64,
) -> Result<Option<bcode_config::BcodeConfig>, String> {
    const UNAVAILABLE: &str =
        "session execution binding changed or unavailable; reselect the model";
    let revision = state
        .sessions
        .session_model_revision(session)
        .await
        .map_err(|_| UNAVAILABLE)?;
    if revision == 0 {
        return Ok(None);
    }
    let event = state
        .sessions
        .session_events_range(session, revision, revision, 1)
        .await
        .map_err(|_| UNAVAILABLE)?
        .pop()
        .ok_or(UNAVAILABLE)?;
    let bcode_session_models::SessionEventKind::ModelChanged {
        provider,
        model,
        account_reference,
        external_auth_binding,
        execution_fingerprint,
        ..
    } = event.kind
    else {
        return Err(UNAVAILABLE.into());
    };
    if revision > trigger_sequence || event.sequence != revision {
        return Err(UNAVAILABLE.into());
    }
    let Some(expected) = execution_fingerprint else {
        if account_reference.is_some() || external_auth_binding.is_some() {
            return Err(UNAVAILABLE.into());
        }
        return Ok(None);
    };
    if selection.provider_context.account_reference != account_reference
        || selection.provider_context.external_auth_binding != external_auth_binding
        || (account_reference.is_some() && external_auth_binding.is_some())
    {
        return Err(UNAVAILABLE.into());
    }
    let config = explicit_config(runtime)?;
    if !bcode_config::recovery::execution_fingerprint_matches(&config, &expected)
        .map_err(|_| UNAVAILABLE)?
    {
        return Err(UNAVAILABLE.into());
    }
    let defaults = config.resolved_model_selection();
    let bound_provider = crate::provider_to_selection(&provider).or(defaults.provider_plugin_id);
    let bound_model = crate::model_to_selection(&model).or(defaults.model_id);
    if bound_provider.is_none()
        || bound_model.is_none()
        || selection.provider_plugin_id != bound_provider
        || selection.model_id != bound_model
    {
        return Err(UNAVAILABLE.into());
    }
    if account_reference.is_none() && external_auth_binding.is_none() {
        // Re-resolve the selected provider from this caller's verified configuration.
        // Never use the daemon's same-provider credentials as a shortcut.
        selection.provider_context = crate::configured_provider_context(
            &config,
            bound_provider.as_deref(),
            bound_model.as_deref(),
        );
    }
    selection.native_default = false;
    if account_reference.is_some() {
        state
            .session_authorized_account_configs
            .lock()
            .await
            .insert(
                session,
                AuthorizedAccountCaller {
                    revision,
                    config: config.clone(),
                    launch: runtime.and_then(|runtime| runtime.config_launch.as_deref().cloned()),
                },
            );
    }
    Ok(Some(config))
}

/// Source of the binding-refresh note in session history.
const BINDING_REFRESH_NOTICE_SOURCE_ID: &str = "bcode.model-selection";
/// Identifier of the binding-refresh note in session history.
const BINDING_REFRESH_NOTICE_ID: &str = "execution-binding-refreshed";

/// Re-record `session`'s execution binding for a submitting client whose configuration changed
/// while the selection itself did not.
///
/// Admission calls this before the submission is accepted, so the refreshed binding precedes the
/// event that triggers the turn. It acts only when all of these hold:
///
/// * the caller has an explicit effective configuration;
/// * the latest model selection is an explicit user choice carrying an execution fingerprint
///   that no longer verifies against that configuration;
/// * it names an explicit provider and model, and the selection this submission would run (the
///   session's current selection with the admission's model overrides) is that same provider,
///   model, account and external connection;
/// * the selected provider is loaded.
///
/// The refresh is an ordinary checked model change for the same selection with the current
/// fingerprint: it applies every check a manual reselect applies (account and connection
/// validity under the caller's configuration, skill model policy) and the revision CAS. Any
/// failure leaves the binding untouched, so the turn reports the existing "reselect the model"
/// error. A successful refresh records a presentation note so it is never silent.
///
/// Returns the new binding's revision when a refresh was recorded.
pub async fn refresh_stale_execution_binding(
    state: &ServerState,
    session: SessionId,
    runtime: Option<&crate::ClientRuntimeContext>,
    execution: &bcode_session_models::TurnExecutionOptions,
) -> Option<u64> {
    let config = explicit_config(runtime).ok()?;
    let revision = state.sessions.session_model_revision(session).await.ok()?;
    if revision == 0 {
        return None;
    }
    let event = state
        .sessions
        .session_events_range(session, revision, revision, 1)
        .await
        .ok()?
        .pop()
        .filter(|event| event.sequence == revision)?;
    let bcode_session_models::SessionEventKind::ModelChanged {
        provider,
        model,
        account_reference,
        external_auth_binding,
        selection_source: bcode_session_models::ModelSelectionSource::UserExplicit,
        execution_fingerprint: Some(expected),
    } = event.kind
    else {
        return None;
    };
    if bcode_config::recovery::execution_fingerprint_matches(&config, &expected).ok()? {
        return None;
    }
    let bound_provider = crate::provider_to_selection(&provider)?;
    let bound_model = crate::model_to_selection(&model)?;
    if !crate::has_model_provider(state, Some(&bound_provider)) {
        return None;
    }
    let mut current = crate::session_model_selection(state, session).await;
    crate::apply_turn_model_selection(&mut current, execution);
    if current.provider_plugin_id.as_deref() != Some(bound_provider.as_str())
        || current.model_id.as_deref() != Some(bound_model.as_str())
        || current.provider_context.account_reference != account_reference
        || current.provider_context.external_auth_binding != external_auth_binding
    {
        return None;
    }
    let refreshed = match crate::session_operations::set_model_checked(
        state,
        session,
        &config,
        crate::session_operations::ModelChange {
            provider_plugin_id: Some(provider),
            model_id: model,
            external_auth_binding,
            account_reference,
            expected_revision: revision,
        },
    )
    .await
    {
        Ok(refreshed) => refreshed,
        Err(error) => {
            tracing::debug!(%error, "stale execution binding was not refreshed");
            return None;
        }
    };
    if let Err(error) = crate::session_operations::append_presentation_note(
        state,
        session,
        BINDING_REFRESH_NOTICE_SOURCE_ID.to_owned(),
        BINDING_REFRESH_NOTICE_ID.to_owned(),
        format!(
            "Model binding refreshed for {bound_provider} / {bound_model}: the configuration changed since the model was selected."
        ),
        bcode_command::CommandTextFormat::PlainText,
    )
    .await
    {
        tracing::warn!(%error, "execution binding refresh notice was not recorded");
    }
    Some(refreshed)
}

/// The caller that authorized a session's account-bound selection at one model revision.
#[derive(Debug, Clone)]
pub struct AuthorizedAccountCaller {
    /// Model revision of the selection this caller authorized.
    pub revision: u64,
    /// The caller's verified effective configuration.
    pub config: bcode_config::BcodeConfig,
    /// The caller's configuration launch provenance, which exact account routing keys on.
    pub launch: Option<bcode_config::ConfigLaunchContext>,
}

/// The caller that authorized `session`'s current account-bound selection.
///
/// Requests outside the model turn itself (context compaction, delegated children) route the
/// same account and need the same verified configuration. It is only returned while the
/// selection it authorized is still the session's current one.
pub async fn authorized_account_caller(
    state: &ServerState,
    session: SessionId,
) -> Option<AuthorizedAccountCaller> {
    let caller = state
        .session_authorized_account_configs
        .lock()
        .await
        .get(&session)
        .cloned()?;
    let current = state.sessions.session_model_revision(session).await.ok()?;
    (current == caller.revision).then_some(caller)
}

impl AuthorizedAccountCaller {
    /// A runtime context that stands for this caller executing `selection`.
    ///
    /// Host-produced work that outlives the request which started it (a settled turn's
    /// follow-up, a delegated child) runs under the configuration the session's own turn
    /// verified, not under whichever client happens to be connected. The account itself is
    /// revalidated against that configuration when the work's turn starts. `None` when the
    /// caller carries no launch provenance, which exact account routing keys on, or its
    /// configuration cannot be encoded again.
    #[must_use]
    pub fn runtime_context(
        self,
        selection: &crate::SessionModelSelection,
        working_directory: Option<std::path::PathBuf>,
    ) -> Option<crate::ClientRuntimeContext> {
        let launch = self.launch?;
        let effective_config = bcode_config::encode_effective_config(&self.config).ok()?;
        Some(crate::ClientRuntimeContext {
            config_launch: Some(Box::new(launch)),
            working_directory,
            effective_config_toml: Some(Box::new(effective_config)),
            selected_provider_plugin_id: selection.provider_plugin_id.clone(),
            selected_model_id: selection.model_id.clone(),
            requested_model_id: selection.requested_model_id.clone(),
            provider_context: selection.provider_context.clone(),
            ..crate::ClientRuntimeContext::default()
        })
    }
}

/// The runtime context host-produced work in `session` runs with when it is account-bound.
///
/// It stands for the caller configuration the session's latest turn verified for its current
/// account selection, so the work does not depend on that turn's client still being
/// connected. `None` when the session's selection has no account or no turn has verified it.
pub async fn authorized_account_runtime_context(
    state: &ServerState,
    session: SessionId,
) -> Option<crate::ClientRuntimeContext> {
    let selection = crate::session_model_selection(state, session).await;
    selection.provider_context.account_reference.as_ref()?;
    let caller = authorized_account_caller(state, session).await?;
    caller.runtime_context(&selection, None)
}

/// The configuration that authorized `session`'s current account-bound selection.
pub async fn authorized_account_config(
    state: &ServerState,
    session: SessionId,
) -> Option<bcode_config::BcodeConfig> {
    authorized_account_caller(state, session)
        .await
        .map(|caller| caller.config)
}

fn metadata(
    state: &ServerState,
    config: &bcode_config::BcodeConfig,
    provider: &str,
    account: &str,
) -> Result<bcode_provider_auth::ResolvedAuthProfile, String> {
    if account.trim().is_empty() || account.len() > 256 || account.chars().any(char::is_control) {
        return Err("invalid account reference".into());
    }
    let resolved = bcode_provider_auth::resolve_owned_profile_metadata(config, provider, account)
        .map_err(str::to_owned)?;
    if resolved.profile_name != account {
        return Err("account reference is outside the selected context".into());
    }
    let registered = state
        .plugins
        .auth_provider_registry()
        .get(&resolved.provider_id)
        .filter(|entry| entry.plugin_id == provider)
        .ok_or("account provider is unavailable")?;
    let method = registered
        .contribution
        .methods
        .iter()
        .find(|method| Some(method.method_id()) == resolved.profile.scheme.as_deref())
        .ok_or("account method is unavailable")?;
    // Validate lifecycle ownership without unlocking the vault in the model picker.
    bcode_provider_auth::lifecycle::AuthVaultLifecycle::new(
        &resolved,
        &resolved.provider_id,
        provider,
        method,
    )
    .map_err(|error| credentials_unavailable(provider, account, &error))?;
    let vault = resolved.profile.settings.get("vault").map_or_else(
        bcode_config::default_auth_vault_path,
        std::path::PathBuf::from,
    );
    if !std::fs::metadata(vault).is_ok_and(|metadata| metadata.is_file()) {
        return Err(format!(
            "account credentials are unavailable for {provider} account '{account}': the credential vault does not exist; sign in again"
        ));
    }
    Ok(resolved)
}

type AccountRouteFuture<'a> = std::pin::Pin<
    Box<
        dyn std::future::Future<Output = Result<(ProviderRequestContext, ModelList), AccountError>>
            + Send
            + 'a,
    >,
>;

pub fn route<'a>(
    state: &'a ServerState,
    config: &'a bcode_config::BcodeConfig,
    provider: &'a str,
    account: &'a str,
    selected_model: Option<&'a str>,
) -> AccountRouteFuture<'a> {
    Box::pin(route_inner(
        state,
        config,
        provider,
        account,
        selected_model,
    ))
}

async fn route_inner(
    state: &ServerState,
    config: &bcode_config::BcodeConfig,
    provider: &str,
    account: &str,
    selected_model: Option<&str>,
) -> Result<(ProviderRequestContext, ModelList), AccountError> {
    let resolved = metadata(state, config, provider, account)?;
    let choices = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        crate::invoke_model_provider::<bcode_model::contract::client::StartupModelChoicesEndpoint>(
            state,
            Some(provider.to_owned()),
            bcode_model::contract::client::StartupModelChoicesRequest {
                request: bcode_model::StartupRecommendationRequest {
                    auth_provider_id: resolved.provider_id.clone(),
                    method_id: resolved
                        .profile
                        .scheme
                        .ok_or("account method is unavailable")?,
                },
            },
        ),
    )
    .await
    .map_err(|_| AccountError::transient("account model choices timed out"))?
    .map_err(|_| AccountError::transient("account model choices are unavailable"))?;
    if choices.choices.len() > MAX_MODELS {
        return Err("account model choices exceed the source limit".into());
    }
    let choices = choices
        .choices
        .into_iter()
        .take(MAX_MODELS)
        .filter(|choice| choice.provider_plugin_id == provider)
        .collect::<Vec<_>>();
    let choice = choices
        .iter()
        .find(|choice| selected_model.is_none_or(|model| choice.model_id == model))
        .or_else(|| choices.first())
        .ok_or("model is unavailable for the selected account")?;
    let context = ProviderRequestContext {
        account_reference: Some(account.to_owned()),
        auth_profile: Some(account.to_owned()),
        settings: choice.settings.clone(),
        ..Default::default()
    };
    // Routing comes from the provider's offline choices. Membership starts there and is
    // supplemented by the provider's bounded live list when one is available without
    // credentials: the request carries routing settings only, and the provider decides
    // whether a credential-free listing is possible. No ambient endpoint, model profile or
    // credential is inherited.
    let catalog_provider = choice
        .settings
        .get("catalog_provider_id")
        .cloned()
        .unwrap_or(resolved.provider_id);
    let live = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        crate::invoke_model_provider::<bcode_model::contract::client::ModelsEndpoint>(
            state,
            Some(provider.to_owned()),
            bcode_model::contract::client::ModelsRequest {
                request: bcode_model::ModelListRequest {
                    provider_context: context.clone(),
                    selected_model_id: selected_model.map(str::to_string),
                },
            },
        ),
    )
    .await
    .ok()
    .and_then(Result::ok)
    .filter(|list| !list.models.is_empty() && list.models.len() <= MAX_MODELS);
    let list = live.unwrap_or_else(|| offline_choice_list(&choices, &catalog_provider));
    let list = state
        .model_catalog
        .resolve_view(
            list,
            selected_model,
            None,
            &crate::models_in_use(state, Some(provider), None, Some(config)).await,
            bcode_model_catalog::ModelListView::Complete,
        )
        .await;
    Ok((context, list))
}

/// Minimal offline fallback when the provider's live list is unavailable.
fn offline_choice_list(
    choices: &[bcode_model::StartupRecommendation],
    catalog_provider: &str,
) -> ModelList {
    ModelList {
        models: choices
            .iter()
            .map(|choice| bcode_model::ModelInfo {
                model_id: choice.model_id.clone(),
                display_name: choice.model_id.clone(),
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
            })
            .collect(),
        catalog: bcode_model::ModelCatalogHints {
            policy: bcode_model::ModelCatalogPolicy::EnrichOnly {
                provider_id: catalog_provider.to_owned(),
                target: None,
                authority: bcode_model::ModelListAuthority::Authoritative,
            },
            ..Default::default()
        },
    }
}

fn require_discovery_budget(
    config: &bcode_config::BcodeConfig,
    runtime: &bcode_config::RuntimeAuthSubscriptions,
) -> Result<(), String> {
    // Reject oversized sources explicitly before enumerating or cloning candidate names.
    let unavailable = || {
        "account discovery exceeds the 64-account source limit; narrow the configuration context"
            .to_owned()
    };
    if config.auth.profiles.len() > MAX_ACCOUNTS
        || runtime.profiles.len() > MAX_ACCOUNTS
        || runtime.pools.len() > MAX_ACCOUNTS
    {
        return Err(unavailable());
    }
    let mut total = config.auth.profiles.len() + runtime.profiles.len();
    for pool in runtime.pools.values() {
        total = total.saturating_add(pool.profiles.len());
        if total > MAX_ACCOUNTS {
            return Err(unavailable());
        }
    }
    if total > MAX_ACCOUNTS {
        return Err(unavailable());
    }
    Ok(())
}

pub async fn discover(
    state: &ServerState,
    client: ClientId,
) -> Result<Vec<ProviderAccountModels>, String> {
    let config = caller_config(state, client).await?;
    let runtime = if config.active_context.is_some() {
        bcode_config::RuntimeAuthSubscriptions::default()
    } else {
        bcode_config::try_load_runtime_auth_subscriptions()
            .map_err(|_| "account registry is unavailable")?
    };
    require_discovery_budget(&config, &runtime)?;
    if state.plugins.auth_provider_registry().len() > MAX_ACCOUNTS {
        return Err("account discovery exceeds the provider limit".into());
    }
    let mut result = Vec::new();
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(20);
    let mut inspected = 0;
    for registered in state
        .plugins
        .auth_provider_registry()
        .providers()
        .into_iter()
        .take(MAX_ACCOUNTS)
    {
        for resolved in bcode_provider_auth::discover_provider_profiles_bounded(
            &config,
            &registered.contribution.provider_id,
            &registered.plugin_id,
            &runtime,
            // The source budget is checked once above. Each provider must scan the
            // whole bounded source: earlier providers may own its first entries.
            MAX_ACCOUNTS,
        )
        .into_values()
        .filter_map(Result::ok)
        {
            if inspected >= MAX_ACCOUNTS {
                return Err("account discovery exceeds the account limit".into());
            }
            if resolved.profile_name.chars().any(char::is_control)
                || resolved.profile_name.len() > 256
                || resolved.profile_name.trim().is_empty()
            {
                return Err("account discovery encountered an invalid account reference".into());
            }
            inspected += 1;
            if tokio::time::Instant::now() >= deadline {
                return Err("account discovery timed out; results are incomplete".into());
            }
            let resolved_models = tokio::time::timeout_at(
                deadline,
                route(
                    state,
                    &config,
                    &registered.plugin_id,
                    &resolved.profile_name,
                    None,
                ),
            )
            .await;
            let (models, unavailable) = match resolved_models {
                Ok(Ok((_, mut models))) => {
                    models
                        .models
                        .retain(|model| model.visibility == bcode_model::ModelVisibility::Visible);
                    (models, false)
                }
                _ => (
                    ModelList {
                        models: Vec::new(),
                        catalog: bcode_model::ModelCatalogHints::default(),
                    },
                    true,
                ),
            };
            result.push(ProviderAccountModels {
                display_name: format!(
                    "{} · {}{}",
                    registered.contribution.display_name,
                    resolved.profile_name,
                    if unavailable { " (unavailable)" } else { "" }
                ),
                account_reference: resolved.profile_name,
                provider_plugin_id: registered.plugin_id.clone(),
                models,
            });
        }
    }
    Ok(result)
}

pub async fn validate(
    state: &ServerState,
    config: &bcode_config::BcodeConfig,
    provider: &str,
    model: &str,
    account: &str,
) -> Result<ProviderRequestContext, AccountError> {
    let (mut context, catalog) = route(state, config, provider, account, Some(model)).await?;
    let selected = catalog
        .models
        .iter()
        .find(|entry| entry.model_id == model)
        .ok_or("model is unavailable for the selected account")?;
    context.api_surface = selected.api_surface;
    Ok(context)
}

/// Materialize exactly the selected account at execution; never inherit a pool or transient auth.
pub fn materialize<'a>(
    state: &'a ServerState,
    config: &'a bcode_config::BcodeConfig,
    provider: &'a str,
    model: &'a str,
    account: &'a str,
) -> impl std::future::Future<Output = Result<ProviderRequestContext, AccountError>> + Send + 'a {
    Box::pin(materialize_inner(state, config, provider, model, account))
}

async fn materialize_inner(
    state: &ServerState,
    config: &bcode_config::BcodeConfig,
    provider: &str,
    model: &str,
    account: &str,
) -> Result<ProviderRequestContext, AccountError> {
    let mut context = validate(state, config, provider, model, account).await?;
    let metadata = metadata(state, config, provider, account)?;
    let registered = state
        .plugins
        .auth_provider_registry()
        .get(&metadata.provider_id)
        .filter(|registered| registered.plugin_id == provider)
        .ok_or("account provider is unavailable")?;
    let method = registered
        .contribution
        .methods
        .iter()
        .find(|method| Some(method.method_id()) == metadata.profile.scheme.as_deref())
        .ok_or("account method is unavailable")?;
    let deadline = tokio::time::Instant::now() + CREDENTIAL_WAIT;
    context.auth = Some(loop {
        let materialized = bcode_provider_auth::lifecycle::AuthVaultLifecycle::new(
            &metadata,
            &metadata.provider_id,
            provider,
            method,
        )
        .and_then(|lifecycle| lifecycle.materialize_exact());
        match materialized {
            Ok(auth) => break auth,
            // Another request is refreshing or replacing this vault's credentials, so they are
            // unreadable for a moment although the account works.
            Err(error)
                if credential_operation_in_progress(&error)
                    && tokio::time::Instant::now() < deadline =>
            {
                tokio::time::sleep(CREDENTIAL_POLL).await;
            }
            Err(error) => {
                return Err(AccountError {
                    transient: credential_operation_in_progress(&error),
                    message: credentials_unavailable(provider, account, &error),
                });
            }
        }
    });
    bcode_provider_auth::account_routing::validate_required_account(&context, account)?;
    Ok(context)
}

const fn credential_operation_in_progress(
    error: &bcode_provider_auth::lifecycle::AuthVaultLifecycleError,
) -> bool {
    use bcode_provider_auth::lifecycle::AuthVaultLifecycleError as Error;
    matches!(error, Error::VaultBusy | Error::RefreshBlocked)
}

/// A secret-safe explanation of why `account`'s credentials could not be materialized.
///
/// Names the provider, the account, and the failure category, and whether retrying or signing
/// in again resolves it. Vault paths and storage error details are never included.
fn credentials_unavailable(
    provider: &str,
    account: &str,
    error: &bcode_provider_auth::lifecycle::AuthVaultLifecycleError,
) -> String {
    use bcode_provider_auth::lifecycle::AuthVaultLifecycleError as Error;
    let reason = match error {
        Error::VaultBusy => {
            "the credential vault stayed busy with another credential operation; retry"
        }
        Error::RefreshBlocked => {
            "a credential refresh for this account is in progress or did not finish; retry, and sign in again if it persists"
        }
        Error::VaultUnavailable(_) => "the credential vault could not be read",
        Error::ProfileUnavailable(_) => {
            "the account's stored credentials could not be read; sign in again"
        }
        Error::InvalidCredential => {
            "the account's stored credentials are incomplete; sign in again"
        }
        Error::DeviceSealRequired(_) => {
            "the credential vault's device-seal requirement is not satisfied"
        }
        _ => "the account's credential configuration is invalid",
    };
    format!("account credentials are unavailable for {provider} account '{account}': {reason}")
}

/// Resolve an account-bound context's credentials for a dispatch outside the model turn.
///
/// Model turns materialize the selected account at dispatch; compaction dispatches its own
/// requests and needs the same credentials, resolved with the configuration that authorized
/// the session's current selection. Contexts without an account are left unchanged.
///
/// # Errors
/// Returns an error when the account needs a provider, has not been authorized for the
/// session's current selection, or cannot be materialized.
pub async fn materialize_for_session(
    state: &ServerState,
    session: SessionId,
    provider: Option<&str>,
    model: &str,
    context: &mut ProviderRequestContext,
) -> Result<(), String> {
    let Some(account) = context.account_reference.clone() else {
        return Ok(());
    };
    let provider = provider.ok_or("an explicit provider is required for an account")?;
    let config = authorized_account_config(state, session).await.ok_or(
        "the selected account has not been authorized by a turn in this session; send a message to authorize it",
    )?;
    let mut materialized = materialize(state, &config, provider, model, &account).await?;
    preserve_request_context(&mut materialized, context);
    *context = materialized;
    Ok(())
}

/// Keep invocation-specific non-auth semantics while replacing all account routing/auth policy.
pub fn preserve_request_context(
    context: &mut ProviderRequestContext,
    original: &ProviderRequestContext,
) {
    context.request.clone_from(&original.request);
    context.api_surface = context.api_surface.or(original.api_surface);
}

#[cfg(test)]
pub async fn set(
    state: &ServerState,
    session: SessionId,
    config: &bcode_config::BcodeConfig,
    provider: Option<String>,
    model: String,
    account: String,
) -> Result<(), String> {
    let expected_revision = state
        .sessions
        .session_model_revision(session)
        .await
        .map_err(|error| error.to_string())?;
    crate::session_operations::set_model_checked(
        state,
        session,
        config,
        crate::session_operations::ModelChange {
            provider_plugin_id: provider,
            model_id: model,
            account_reference: Some(account),
            external_auth_binding: None,
            expected_revision,
        },
    )
    .await
    .map(|_| ())
    .map_err(|error| error.to_string())
}

pub async fn preflight(
    state: &ServerState,
    config: &bcode_config::BcodeConfig,
    provider: Option<&str>,
    model: &str,
    account: &str,
) -> Result<ProviderRequestContext, AccountError> {
    let provider = provider.ok_or("an explicit provider is required for an account")?;
    // Explicit selection preflights the complete owned credential set, then discards it.
    // Discovery never performs this unlock; no credentials enter the model-change event.
    let mut preflight = materialize(state, config, provider, model, account).await?;
    if let Some(auth) = &mut preflight.auth {
        for credential in auth.credentials.values_mut() {
            zeroize::Zeroize::zeroize(&mut credential.value);
        }
    }
    preflight.auth = None;
    Ok(preflight)
}

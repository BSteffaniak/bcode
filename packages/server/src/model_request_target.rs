//! Centralized model request-target resolution.
//!
//! Every production model invocation resolves its effective model identity and normalized provider
//! API surface here before constructing a provider request. Request-purpose behavior remains in the
//! owning caller; this module owns only the application-level target shared by those requests.

use super::*;

/// Unresolved inputs needed to select one provider model request target.
pub struct ModelRequestTargetInput<'a> {
    /// Session-local routing scope, absent for non-session probes.
    pub session_id: Option<SessionId>,
    pub provider_plugin_id: Option<&'a str>,
    pub selected_model_id: Option<&'a str>,
    pub provider_context: &'a bcode_model::ProviderRequestContext,
    /// Trusted in-process provenance, never read from serialized credentials.
    pub native_default: bool,
}

/// Complete application-level target for one provider model request.
#[derive(Debug, Clone)]
pub struct ResolvedModelRequestTarget {
    pub provider_plugin_id: Option<String>,
    pub requested_model_id: Option<String>,
    pub model_id: String,
    pub provider_context: bcode_model::ProviderRequestContext,
    /// Cache capabilities from the same catalog-resolved model snapshot as identity and pricing.
    pub cache: bcode_model::ModelCacheInfo,
    pub max_output_tokens: Option<u32>,
    pub pricing: Option<bcode_model::ModelPricingInfo>,
    pub catalog_provider_id: Option<String>,
    pub pricing_target: Option<Box<bcode_session_models::SessionPricingTarget>>,
    pub catalog_identity: Option<bcode_model_catalog::ModelCatalogIdentity>,
}

impl ResolvedModelRequestTarget {
    pub(super) fn effective_max_output_tokens(
        &self,
        provider_context: &bcode_model::ProviderRequestContext,
    ) -> Option<u32> {
        model_metadata_override(provider_context, &self.model_id)
            .max_output_tokens
            .or(self.max_output_tokens)
    }
}

/// Failure to resolve a usable model request target.
#[derive(Debug, Error)]
pub enum ModelRequestTargetError {
    /// The provider model view could not be resolved.
    #[error("failed to resolve provider models: {0}")]
    ModelList(String),
    /// The provider does not offer the model that the caller selected. No other model replaces it.
    #[error("the selected model `{0}` is unavailable: the provider does not offer it")]
    SelectedModelUnavailable(String),
    /// The resolved provider model view contained no usable model.
    #[error("model provider has no usable models")]
    NoUsableModel,
    /// Managed membership or credential ownership could not be verified.
    ///
    /// The reason is secret-safe: it names pools and profiles, never credential material.
    #[error("managed default authentication unavailable: {0}")]
    ManagedAuthentication(String),
    /// An account-bound selection has no verified caller configuration to route with.
    #[error(
        "the selected account has not been authorized by a turn in this session; send a message to authorize it"
    )]
    AccountUnauthorized,
    /// The selected account could not be routed with the authorized configuration.
    #[error("the selected account is unavailable: {0}")]
    AccountRoute(String),
    /// Every pool credential was rejected in this session.
    #[error(
        "all auth-pool profiles failed authentication in this session; reconnect a profile or start a new session to retry"
    )]
    SessionAuthentication,
}

/// Resolve one request's effective model and normalized request-critical metadata.
///
/// Identity, API surface, cache capabilities, and pricing come from the same resolved provider-model
/// snapshot. When live discovery has not supplied a surface, the application catalog is consulted;
/// an existing context surface is retained only when neither source knows the model's surface.
pub fn resolve_model_request_target<'a>(
    state: &'a ServerState,
    input: ModelRequestTargetInput<'a>,
) -> impl std::future::Future<Output = Result<ResolvedModelRequestTarget, ModelRequestTargetError>>
+ Send
+ 'a {
    Box::pin(resolve_model_request_target_inner(state, input, None))
}

pub async fn resolve_model_request_target_inner(
    state: &ServerState,
    input: ModelRequestTargetInput<'_>,
    turn_config: Option<&bcode_config::BcodeConfig>,
) -> Result<ResolvedModelRequestTarget, ModelRequestTargetError> {
    let explicit_account = input.provider_context.account_reference.as_deref();
    let account_route = resolve_account_route(state, &input, turn_config).await?;
    let (mut provider_context, account_models) = if let Some((context, models)) = account_route {
        (context, Some(models))
    } else {
        (
            managed_default_routing::refresh(
                state,
                input.provider_plugin_id,
                input.provider_context,
                input.native_default,
            )
            .await?,
            None,
        )
    };
    if explicit_account.is_some() {
        provider_accounts::preserve_request_context(&mut provider_context, input.provider_context);
    }
    if let Some(session) = input.session_id.filter(|_| explicit_account.is_none()) {
        bcode_provider_auth::session_routing::prepare_session_auth_pool(
            &session.to_string(),
            &mut provider_context,
        )
        .map_err(|_| ModelRequestTargetError::SessionAuthentication)?;
    }
    let models = if let Some(models) = account_models {
        models
    } else {
        resolved_provider_models(
            state,
            input.provider_plugin_id.map(ToOwned::to_owned),
            bcode_model::ModelListRequest {
                provider_context: provider_context.clone(),
                selected_model_id: input.selected_model_id.map(ToOwned::to_owned),
            },
        )
        .await
        .map_err(ModelRequestTargetError::ModelList)?
    };
    let model = requested_model(&models.models, input.selected_model_id)?;
    let model_id = model.model_id.clone();
    let cache = model.cache.clone();
    let catalog_provider_id = catalog_provider_id_for_policy(&models.catalog.policy);
    let max_output_tokens = resolve_request_max_output_tokens(
        &state.model_catalog,
        &models.catalog.policy,
        &model_id,
        model.max_output_tokens,
    )
    .await;
    let pricing = model.pricing.clone();
    let api_surface = resolve_request_api_surface(
        &state.model_catalog,
        &models.catalog.policy,
        &model_id,
        model.api_surface,
        input.provider_context.api_surface,
    )
    .await;
    provider_context.api_surface = api_surface;
    select_host_auth_pool_candidate(state, input.provider_plugin_id, &mut provider_context).await;
    let catalog_identity = if let Some(provider_id) = catalog_provider_id.as_deref() {
        state
            .model_catalog
            .model_identity(provider_id, &model_id)
            .await
    } else {
        None
    };
    let pricing_target = model_pricing_target(&models.catalog.policy);
    Ok(ResolvedModelRequestTarget {
        pricing_target,
        provider_plugin_id: input.provider_plugin_id.map(ToOwned::to_owned),
        requested_model_id: input.selected_model_id.map(ToOwned::to_owned),
        model_id,
        provider_context,
        cache,
        max_output_tokens,
        pricing,
        catalog_provider_id,
        catalog_identity,
    })
}

/// The model that a request goes to: exactly the selected one, or the default without a selection.
///
/// A selected model is used even when the list hides it.
fn requested_model<'a>(
    models: &'a [bcode_model::ModelInfo],
    selected_model_id: Option<&str>,
) -> Result<&'a bcode_model::ModelInfo, ModelRequestTargetError> {
    if let Some(selected) = selected_model_id.filter(|id| !id.trim().is_empty()) {
        return models
            .iter()
            .find(|model| model.model_id == selected)
            .ok_or_else(|| ModelRequestTargetError::SelectedModelUnavailable(selected.to_owned()));
    }
    models
        .iter()
        .find(|model| model.is_default)
        .or_else(|| models.first())
        .ok_or(ModelRequestTargetError::NoUsableModel)
}

async fn resolve_request_max_output_tokens(
    catalog: &bcode_model_catalog::ModelCatalogResolver,
    policy: &bcode_model::ModelCatalogPolicy,
    model_id: &str,
    resolved_limit: Option<u32>,
) -> Option<u32> {
    if resolved_limit.is_some_and(|limit| limit > 0) {
        return resolved_limit;
    }
    let provider_id = catalog_provider_id_for_policy(policy)?;
    catalog
        .model_max_output_tokens(&provider_id, model_id)
        .await
}

async fn resolve_request_api_surface(
    catalog: &bcode_model_catalog::ModelCatalogResolver,
    policy: &bcode_model::ModelCatalogPolicy,
    model_id: &str,
    resolved_surface: Option<bcode_model::ModelApiSurface>,
    existing_surface: Option<bcode_model::ModelApiSurface>,
) -> Option<bcode_model::ModelApiSurface> {
    if resolved_surface.is_some() {
        return resolved_surface;
    }
    let Some(catalog_provider_id) = catalog_provider_id_for_policy(policy) else {
        return existing_surface;
    };
    catalog
        .model_api_surface(&catalog_provider_id, model_id)
        .await
        .or(existing_surface)
}

async fn resolve_account_route(
    state: &ServerState,
    input: &ModelRequestTargetInput<'_>,
    turn_config: Option<&bcode_config::BcodeConfig>,
) -> Result<
    Option<(bcode_model::ProviderRequestContext, bcode_model::ModelList)>,
    ModelRequestTargetError,
> {
    let explicit_account = input.provider_context.account_reference.as_deref();
    let account_route = if let Some(account) = explicit_account {
        let provider = input
            .provider_plugin_id
            .ok_or(ModelRequestTargetError::SessionAuthentication)?;
        let model = input
            .selected_model_id
            .ok_or(ModelRequestTargetError::SessionAuthentication)?;
        let authorized = match (turn_config, input.session_id) {
            (None, Some(session)) => {
                provider_accounts::authorized_account_config(state, session).await
            }
            _ => None,
        };
        let config = turn_config
            .or(authorized.as_ref())
            .ok_or(ModelRequestTargetError::AccountUnauthorized)?;
        Some(
            provider_accounts::route(state, config, provider, account, Some(model))
                .await
                .map_err(|error| ModelRequestTargetError::AccountRoute(error.message))?,
        )
    } else {
        None
    };
    Ok(account_route)
}

fn model_pricing_target(
    policy: &bcode_model::ModelCatalogPolicy,
) -> Option<Box<bcode_session_models::SessionPricingTarget>> {
    let support_hint = match policy {
        bcode_model::ModelCatalogPolicy::ExpandSupported { target, .. } => Some(target),
        bcode_model::ModelCatalogPolicy::EnrichOnly { target, .. } => target.as_ref(),
        _ => None,
    };
    support_hint
        .map(|hint| bcode_session_models::SessionPricingTarget {
            provider: hint.provider.clone(),
            auth_mode: hint.auth_mode.clone(),
            api_surface: hint.api_surface.clone(),
            integration: hint.integration.clone(),
        })
        .map(Box::new)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_selected_model_is_used_or_named_in_the_error_but_never_replaced() {
        let state = crate::tests::test_server_state_with_fake_provider(SessionManager::default());
        let context = bcode_model::ProviderRequestContext::default();
        let resolve = async |selected_model_id| {
            resolve_model_request_target(
                &state,
                ModelRequestTargetInput {
                    session_id: None,
                    provider_plugin_id: Some("bcode.fake-provider"),
                    selected_model_id,
                    provider_context: &context,
                    native_default: false,
                },
            )
            .await
            .map(|target| target.model_id)
            .map_err(|error| error.to_string())
        };
        assert_eq!(
            resolve(Some("fake-cache-prefix")).await.as_deref(),
            Ok("fake-cache-prefix")
        );
        let default = resolve(None).await.expect("default model");
        assert_eq!(resolve(Some(" ")).await, Ok(default));
        let error = resolve(Some("retired-model"))
            .await
            .expect_err("not offered");
        assert!(error.contains("`retired-model`"), "{error}");
        drop(state);
    }

    #[test]
    fn a_hidden_selected_model_is_requested_instead_of_the_default() {
        let model = |id: &str, is_default, visibility| bcode_model::ModelInfo {
            model_id: id.to_owned(),
            display_name: id.to_owned(),
            is_default,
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
            visibility,
        };
        let hidden = bcode_model::ModelVisibility::Unsupported {
            reason: "unavailable".to_owned(),
        };
        let models = [
            model("offered", true, bcode_model::ModelVisibility::Visible),
            model("hidden", false, hidden),
        ];
        let requested = |selected| {
            requested_model(&models, selected)
                .expect("model")
                .model_id
                .as_str()
        };
        assert_eq!(requested(Some("hidden")), "hidden");
        assert_eq!(requested(None), "offered");
    }

    #[tokio::test]
    async fn request_limit_falls_back_to_canonical_fable_catalog_alias() {
        let catalog = bcode_model_catalog::ModelCatalogResolver::embedded();
        let policy = bcode_model::ModelCatalogPolicy::ExpandSupported {
            provider_id: "bedrock".to_string(),
            target: bcode_model::ModelCatalogSupportHint {
                provider: "bedrock".to_string(),
                auth_mode: "bearer_token".to_string(),
                api_surface: "messages".to_string(),
                integration: Some("bcode".to_string()),
            },
            authority: bcode_model::ModelListAuthority::Authoritative,
        };

        assert_eq!(
            resolve_request_max_output_tokens(
                &catalog,
                &policy,
                "global.anthropic.claude-fable-5-1",
                None,
            )
            .await,
            Some(128_000)
        );
        assert_eq!(
            resolve_request_max_output_tokens(
                &catalog,
                &policy,
                "global.anthropic.claude-fable-5-1",
                Some(64_000),
            )
            .await,
            Some(64_000)
        );
    }

    #[test]
    fn resolved_target_owns_output_limit_after_alias_or_default_resolution() {
        let mut target = ResolvedModelRequestTarget {
            provider_plugin_id: Some("bcode.bedrock".to_string()),
            requested_model_id: None,
            model_id: "global.anthropic.claude-fable-5-1".to_string(),
            provider_context: bcode_model::ProviderRequestContext::default(),
            cache: bcode_model::ModelCacheInfo::default(),
            max_output_tokens: Some(128_000),
            pricing: None,
            catalog_provider_id: Some("bedrock".to_string()),
            catalog_identity: None,
            pricing_target: None,
        };
        let mut context = bcode_model::ProviderRequestContext::default();

        assert_eq!(target.effective_max_output_tokens(&context), Some(128_000));

        context.settings.insert(
            "model_metadata.global.anthropic.claude-fable-5-1.max_output_tokens".to_string(),
            "64000".to_string(),
        );
        assert_eq!(target.effective_max_output_tokens(&context), Some(64_000));

        target.max_output_tokens = None;
        assert_eq!(target.effective_max_output_tokens(&context), Some(64_000));
    }

    #[tokio::test]
    async fn catalog_surface_overrides_stale_context_and_unknown_models_keep_context() {
        let catalog = bcode_model_catalog::ModelCatalogResolver::embedded();
        let policy = bcode_model::ModelCatalogPolicy::ExpandAll {
            provider_id: "bedrock".to_string(),
        };

        let known = resolve_request_api_surface(
            &catalog,
            &policy,
            "openai.gpt-5.6-sol",
            None,
            Some(bcode_model::ModelApiSurface::Messages),
        )
        .await;
        let unknown = resolve_request_api_surface(
            &catalog,
            &policy,
            "openai.unknown-future-model",
            None,
            Some(bcode_model::ModelApiSurface::Messages),
        )
        .await;

        assert_eq!(known, Some(bcode_model::ModelApiSurface::Responses));
        assert_eq!(unknown, Some(bcode_model::ModelApiSurface::Messages));
    }
}

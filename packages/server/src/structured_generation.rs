//! One tool-free structured answer from the model that a plugin names.
//!
//! The name resolves to a provider, a model and a sign-in as a user's own choice does, and the
//! request then runs as auxiliary inference: without a turn, and with its use recorded in the
//! session that the caller made for it. No other model ever takes the place of the named one.

use super::auxiliary_generation::{self, ResolvedRequest};
use super::model_request_target::{
    ModelRequestTargetError, ModelRequestTargetInput, ResolvedModelRequestTarget,
    resolve_model_request_target_inner,
};
use super::{Arc, ClientId, ServerState, SessionId, SessionModelSelection};
use bcode_model::{
    CapabilityScope, ModelParameterKey, NegotiatedFeatureSupport, RequestedModelFeature,
};
use bcode_plugin_sdk::ServiceCancellation;
use bcode_plugin_sdk::generation::{
    MAX_GENERATION_OUTPUT_TOKENS, MAX_GENERATION_TIMEOUT_MS, PluginStructuredGenerationCost,
    PluginStructuredGenerationFailure as Failure,
    PluginStructuredGenerationFailureKind as FailureKind, PluginStructuredGenerationRequest,
    PluginStructuredGenerationResult, PluginStructuredGenerationUsage,
};
use bcode_session_models::{SessionCostEstimate, TurnStructuredOutputRequest};
use std::time::Duration;

#[cfg(test)]
#[path = "structured_generation_tests.rs"]
mod tests;

const MAX_ENCODED_REQUEST_BYTES: usize = 2 * 1024 * 1024;
const MAX_MODEL_NAME_BYTES: usize = 256;

/// Answer an encoded request, and cancel it once the client that asked is gone.
///
/// The provider call still settles then, so that what it used is recorded.
pub async fn serve(
    state: &Arc<ServerState>,
    client_id: ClientId,
    session_id: SessionId,
    request_json: &str,
    mut client_gone: tokio::sync::watch::Receiver<bool>,
) -> Result<PluginStructuredGenerationResult, Failure> {
    if request_json.len() > MAX_ENCODED_REQUEST_BYTES {
        return Err(invalid("the request is too large"));
    }
    let request = serde_json::from_str(request_json)
        .map_err(|_| invalid("the request could not be decoded"))?;
    let runtime = state.client_runtime_context(client_id).await;
    let cancellation = ServiceCancellation::default();
    let generation = generate(state, runtime, session_id, request, cancellation.clone());
    tokio::pin!(generation);
    tokio::select! {
        biased;
        result = &mut generation => return result,
        // The writer that owns the sender outlives this request.
        _ = client_gone.wait_for(|gone| *gone) => cancellation.cancel(),
    }
    generation.await
}

/// Ask the model that `request` names, or the configured one, for one structured answer.
///
/// # Errors
/// Fails with the kind that a caller can act on, and never asks another model instead.
pub async fn generate(
    state: &ServerState,
    runtime: Option<super::ClientRuntimeContext>,
    session_id: SessionId,
    request: PluginStructuredGenerationRequest,
    cancellation: ServiceCancellation,
) -> Result<PluginStructuredGenerationResult, Failure> {
    validate(&request)?;
    let deadline = tokio::time::Instant::now() + Duration::from_millis(request.timeout_ms);
    let (provider, target) = tokio::time::timeout_at(
        deadline,
        Box::pin(resolve(
            state,
            runtime,
            session_id,
            request.model.as_deref(),
            request.max_output_tokens.is_some(),
        )),
    )
    .await
    .map_err(|_| {
        Failure::new(
            FailureKind::TimedOut,
            "the time ran out before the model was asked",
        )
    })??;
    let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
    let output = TurnStructuredOutputRequest {
        name: bcode_session_models::structured_output_name(&request.output_name),
        schema: request.output_schema,
        strict: true,
        max_corrections: 0,
    };
    let pricing = target.pricing.clone();
    let max_output_tokens = request
        .max_output_tokens
        .unwrap_or(MAX_GENERATION_OUTPUT_TOKENS)
        .min(
            target
                .effective_max_output_tokens(&target.provider_context)
                .filter(|limit| *limit > 0)
                .unwrap_or(MAX_GENERATION_OUTPUT_TOKENS),
        );
    let answer = Box::pin(auxiliary_generation::generate_classified(
        state,
        ResolvedRequest {
            session_id,
            provider_plugin_id: provider,
            target,
            system_prompt: request.system_prompt,
            prompt: request.prompt,
            structured_output: Some(bcode_model::StructuredOutputRequest {
                name: output.name.clone(),
                schema: output.schema.clone(),
                strict: output.strict,
            }),
            max_input_tokens: auxiliary_generation::MAX_RESOLVED_INPUT_TOKENS,
            max_output_tokens,
            timeout_ms: u64::try_from(remaining.as_millis())
                .unwrap_or(MAX_GENERATION_TIMEOUT_MS)
                .max(1),
        },
        cancellation,
    ))
    .await?;
    let output = super::normalized_structured_result_candidate(&output, &answer.text)
        .and_then(|output| serde_json::from_str(&output).map_err(|error| error.to_string()))
        .map_err(|error| {
            Failure::new(
                FailureKind::InvalidOutput,
                format!(
                    "the answer of {} does not fit the schema: {error}",
                    answer.model_id
                ),
            )
        })?;
    let cost = answer
        .usage
        .as_ref()
        .zip(pricing.as_ref())
        .and_then(|(usage, pricing)| {
            let usage = super::session_token_usage(usage, None);
            match bcode_model_catalog::price_usage_with_tariff(&usage, pricing) {
                SessionCostEstimate::Estimated {
                    currency,
                    total_micros,
                    ..
                } => Some(PluginStructuredGenerationCost {
                    currency,
                    micros: total_micros,
                }),
                SessionCostEstimate::Unavailable { .. } => None,
            }
        });
    Ok(PluginStructuredGenerationResult {
        output,
        source: None,
        usage: Some(PluginStructuredGenerationUsage {
            provider_plugin_id: answer.provider_plugin_id,
            model_id: answer.model_id,
            input_tokens: answer.usage.as_ref().and_then(|usage| usage.input_tokens),
            output_tokens: answer.usage.as_ref().and_then(|usage| usage.output_tokens),
            cost,
        }),
    })
}

fn invalid(message: impl Into<String>) -> Failure {
    Failure::new(FailureKind::InvalidRequest, message)
}

fn validate(request: &PluginStructuredGenerationRequest) -> Result<(), Failure> {
    if request.source_session_id.is_some() {
        return Err(invalid(
            "a request with a source session can neither name a model nor limit the output",
        ));
    }
    if request.model.as_ref().is_some_and(|model| {
        model.trim().is_empty()
            || model.len() > MAX_MODEL_NAME_BYTES
            || model.chars().any(char::is_control)
    }) {
        return Err(invalid(format!(
            "a model name has 1 to {MAX_MODEL_NAME_BYTES} printable characters"
        )));
    }
    if !(1..=MAX_GENERATION_TIMEOUT_MS).contains(&request.timeout_ms) {
        return Err(invalid(format!(
            "the time limit is 1 to {MAX_GENERATION_TIMEOUT_MS} ms"
        )));
    }
    if !(1..=MAX_GENERATION_OUTPUT_TOKENS).contains(
        &request
            .max_output_tokens
            .unwrap_or(MAX_GENERATION_OUTPUT_TOKENS),
    ) {
        return Err(invalid(format!(
            "the output limit is 1 to {MAX_GENERATION_OUTPUT_TOKENS} tokens"
        )));
    }
    if request.prompt.trim().is_empty() {
        return Err(invalid("the prompt is empty"));
    }
    if !request.output_schema.is_object() {
        return Err(invalid("the output schema is not an object"));
    }
    jsonschema::validator_for(&request.output_schema)
        .map(|_| ())
        .map_err(|_| invalid("the output schema is not a valid JSON Schema"))
}

/// The provider and dispatchable target of the named or configured model.
///
/// # Errors
/// Fails when the model cannot be used, or cannot do what the request needs: structured output,
/// and an output limit when it is `limited`.
pub async fn resolve(
    state: &ServerState,
    runtime: Option<super::ClientRuntimeContext>,
    session_id: SessionId,
    name: Option<&str>,
    limited: bool,
) -> Result<(String, ResolvedModelRequestTarget), Failure> {
    let config = match runtime
        .as_ref()
        .and_then(|context| context.effective_config_toml.as_deref())
    {
        // Another configuration could mean another model or account by the same name.
        Some(contents) => bcode_config::decode_effective_config(contents).map_err(|_| {
            Failure::new(
                FailureKind::Failed,
                "the client's configuration could not be read",
            )
        })?,
        None => state.session_config(session_id).await,
    };
    let selection = select(state, &config, runtime, session_id, name.map(str::trim)).await;
    let shown = name
        .or(selection.model_id.as_deref())
        .unwrap_or("the configured model")
        .to_owned();
    let provider = super::model_provider_route(state, selection.provider_plugin_id.as_deref())
        .map_err(|error| {
            Failure::new(FailureKind::ModelUnavailable, format!("{shown}: {error}"))
        })?;
    let mut target = resolve_model_request_target_inner(
        state,
        ModelRequestTargetInput {
            session_id: Some(session_id),
            provider_plugin_id: Some(&provider),
            selected_model_id: selection.model_id.as_deref(),
            provider_context: &selection.provider_context,
            native_default: selection.native_default,
        },
        Some(&config),
    )
    .await
    .map_err(|error| target_failure(&shown, &error))?;
    check_support(state, &provider, &target, limited).await?;
    // Routing and negotiation above stay without credentials, as they are for turns.
    if let Some(account) = target.provider_context.account_reference.clone() {
        let mut context = super::provider_accounts::materialize(
            state,
            &config,
            &provider,
            &target.model_id,
            &account,
        )
        .await
        .map_err(|error| Failure::new(FailureKind::NotSignedIn, error))?;
        super::provider_accounts::preserve_request_context(&mut context, &target.provider_context);
        target.provider_context = context;
    }
    Ok((provider, target))
}

/// Refuse a model that does not promise what the request needs.
async fn check_support(
    state: &ServerState,
    provider: &str,
    target: &ResolvedModelRequestTarget,
    limited: bool,
) -> Result<(), Failure> {
    let model = &target.model_id;
    let facts = super::resolve_model_feature_negotiation(
        state,
        Some(provider),
        model,
        &target.provider_context,
    )
    .await
    .ok_or_else(|| {
        Failure::new(
            FailureKind::Failed,
            format!("{provider} did not tell what {model} can do"),
        )
    })?;
    match auxiliary_generation::strict_output_support(&facts) {
        NegotiatedFeatureSupport::Guaranteed { .. } => {}
        // Providers take any name, and the catalog tells of a model that it lists only what it
        // can do, never what it cannot.
        NegotiatedFeatureSupport::Unknown {
            scope: CapabilityScope::Model,
        } => {
            return Err(if target.catalog_identity.is_some() {
                Failure::new(
                    FailureKind::StructuredOutputUnsupported,
                    format!(
                        "{model} of {provider} is not known to give structured output; name \
                         another model"
                    ),
                )
            } else {
                Failure::new(
                    FailureKind::ModelUnavailable,
                    format!(
                        "{provider} does not list {model}, so Bcode cannot tell whether it exists \
                         or gives structured output; check the name"
                    ),
                )
            });
        }
        _ => {
            return Err(Failure::new(
                FailureKind::StructuredOutputUnsupported,
                format!("{model} of {provider} does not guarantee structured output"),
            ));
        }
    }
    let limit = facts.provider.feature_support.negotiate(
        &facts.model.feature_support,
        RequestedModelFeature::Parameter(ModelParameterKey::MaxOutputTokens),
    );
    if limited && matches!(limit, NegotiatedFeatureSupport::Unsupported { .. }) {
        return Err(invalid(format!(
            "{model} of {provider} takes no output limit with this sign-in"
        )));
    }
    Ok(())
}

fn target_failure(shown: &str, error: &ModelRequestTargetError) -> Failure {
    let kind = match error {
        ModelRequestTargetError::SelectedModelUnavailable(_)
        | ModelRequestTargetError::NoUsableModel => FailureKind::ModelUnavailable,
        ModelRequestTargetError::ManagedAuthentication(_)
        | ModelRequestTargetError::AccountUnauthorized
        | ModelRequestTargetError::AccountRoute(_)
        | ModelRequestTargetError::SessionAuthentication => FailureKind::NotSignedIn,
        ModelRequestTargetError::ModelList(_) => FailureKind::Failed,
    };
    Failure::new(
        kind,
        bcode_model_provider_runtime::sanitize_provider_diagnostic(&format!("{shown}: {error}")),
    )
}

/// Select what `name` means: a model profile, an alias, `provider/model`, or a model of the
/// configured provider, in this order. A provider that is not enabled is no provider here, since
/// model IDs contain slashes too.
async fn select(
    state: &ServerState,
    config: &bcode_config::BcodeConfig,
    runtime: Option<super::ClientRuntimeContext>,
    session_id: SessionId,
    name: Option<&str>,
) -> SessionModelSelection {
    let environment = runtime
        .as_ref()
        .map_or_default(|context| context.process_env.clone());
    let configured =
        super::session_model_selection_with_runtime_context(state, session_id, runtime).await;
    let Some(name) = name else {
        return configured;
    };
    if let Some(profile) = config.resolved_model_profile(name) {
        let mut selection = SessionModelSelection {
            provider_plugin_id: profile.provider_plugin_id.clone(),
            model_id: profile.model_id.clone(),
            provider_context: bcode_provider_auth::resolve_provider_request_context(
                bcode_provider_auth::ProviderRequestContextResolution {
                    config,
                    selection: profile,
                },
            ),
            ..SessionModelSelection::default()
        };
        super::overlay_transient_process_env(&mut selection.provider_context, environment);
        return selection;
    }
    let mut named = config.resolved_model_name(name);
    if !config.model.aliases.contains_key(name)
        && let Some((provider, model)) = name.split_once('/')
        && !model.is_empty()
        && super::serves_model_provider(state, provider)
    {
        named.provider_plugin_id = Some(provider.to_owned());
        named.model_id = Some(model.to_owned());
    }
    let configured_provider = configured
        .provider_plugin_id
        .clone()
        .or_else(|| super::model_provider_route(state, None).ok());
    let provider = named
        .provider_plugin_id
        .or_else(|| configured_provider.clone());
    // The configured sign-in belongs to its provider; another provider brings its own.
    let mut selection = if provider == configured_provider {
        configured
    } else {
        let mut provider_context = super::configured_provider_context(
            config,
            provider.as_deref(),
            named.model_id.as_deref(),
        );
        super::overlay_transient_process_env(&mut provider_context, environment);
        SessionModelSelection {
            provider_context,
            ..SessionModelSelection::default()
        }
    };
    for (key, value) in named.request {
        selection
            .provider_context
            .request
            .entry(key)
            .or_insert(value);
    }
    selection.provider_plugin_id = provider;
    selection.model_id = named.model_id;
    selection
}

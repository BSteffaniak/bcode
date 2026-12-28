//! Request-only, bounded auxiliary inference through the ordinary centralized model boundary.

mod error;
use error::GenerationError;

#[cfg(test)]
mod fallback_tests;

use super::model_request_target::ResolvedModelRequestTarget;
use super::{
    ModelRequestAttempt, ModelRequestTargetInput, ServerState, append_model_usage_event,
    local_request_estimate, record_pending_request_usage, resolve_model_request_target,
    session_token_usage, stable_json_hash,
};
use bcode_model::{
    ContentBlock, ContextManagementRequest, ConversationReuseHints, MessageRole, ModelMessage,
    ModelParameters, ModelTurnRequest, PromptCacheHints, ProviderTurnEvent,
};
use bcode_plugin::{PluginInvocationScope, StreamingServiceInvocationEvent};
use bcode_plugin_sdk::ServiceCancellation;
use bcode_plugin_sdk::auxiliary_generation::{
    AuxiliaryGenerationRequest, AuxiliaryGenerationResult,
};
use bcode_plugin_sdk::generation::PluginStructuredGenerationFailure;
use std::{collections::BTreeMap, time::Duration};

const MAX_REQUEST_BYTES: usize = 256 * 1024;
const MAX_RESULT_BYTES: usize = 16 * 1024;
/// Host-built resolved requests carry contract-bounded evidence plus host framing.
const MAX_RESOLVED_REQUEST_BYTES: usize = 2 * MAX_REQUEST_BYTES;
pub const MAX_RESOLVED_INPUT_TOKENS: u64 = 160_000;

/// Run one explicitly selected tool-free request without creating conversational history.
///
/// # Errors
/// Returns normalized errors for invalid selection or allowances, cancellation, deadline,
/// failed provider settlement, malformed output, or unavailable durable usage recording.
pub async fn generate(
    state: &ServerState,
    input: AuxiliaryGenerationRequest,
    cancellation: bcode_plugin_sdk::ServiceCancellation,
) -> Result<AuxiliaryGenerationResult, String> {
    let session_id = input.session_id;
    traced(
        state,
        session_id,
        Box::pin(generate_inner(state, input, cancellation)).await,
    )
    .await
    .map_err(|failure| failure.diagnostic)
}

/// One bounded tool-free request against a model target the caller already resolved, such as
/// a session's current conversational selection.
pub struct ResolvedRequest {
    /// Canonical session used for configuration, provider custody and usage attribution.
    pub session_id: bcode_session_models::SessionId,
    /// Provider plugin that serves `target`.
    pub provider_plugin_id: String,
    /// Centrally resolved model identity, provider context and pricing.
    pub target: ResolvedModelRequestTarget,
    /// Request-only trusted system instruction.
    pub system_prompt: String,
    /// Request-only bounded untrusted evidence.
    pub prompt: String,
    /// Structured output to request; callers set it only when the provider guarantees it.
    pub structured_output: Option<bcode_model::StructuredOutputRequest>,
    /// Complete request token admission bound, including the system instruction.
    pub max_input_tokens: u64,
    /// Output token cap.
    pub max_output_tokens: u32,
    /// Operation deadline; cancellation propagates to provider work.
    pub timeout_ms: u64,
}

/// Run one tool-free request against an already resolved target without creating
/// conversational history. Observed usage is recorded as auxiliary session usage.
///
/// # Errors
/// Returns normalized errors for invalid allowances, cancellation, deadline, failed provider
/// settlement, malformed output, or unavailable durable usage recording.
pub async fn generate_resolved(
    state: &ServerState,
    request: ResolvedRequest,
    cancellation: ServiceCancellation,
) -> Result<AuxiliaryGenerationResult, String> {
    generate_classified(state, request, cancellation)
        .await
        .map_err(|failure| failure.message)
}

/// [`generate_resolved`] for a caller that acts on the kind of a failure.
///
/// # Errors
/// As [`generate_resolved`].
pub async fn generate_classified(
    state: &ServerState,
    request: ResolvedRequest,
    cancellation: ServiceCancellation,
) -> Result<AuxiliaryGenerationResult, PluginStructuredGenerationFailure> {
    let session_id = request.session_id;
    traced(
        state,
        session_id,
        Box::pin(run(state, request, cancellation)).await,
    )
    .await
    .map_err(|failure| failure.classified)
}

/// A traced auxiliary failure in its two secret-safe presentations.
struct TracedFailure {
    /// Structured normalized diagnostic.
    diagnostic: String,
    /// Kind and short normalized explanation.
    classified: PluginStructuredGenerationFailure,
}

async fn traced(
    state: &ServerState,
    session_id: bcode_session_models::SessionId,
    result: Result<AuxiliaryGenerationResult, GenerationError>,
) -> Result<AuxiliaryGenerationResult, TracedFailure> {
    match result {
        Ok(result) => Ok(result),
        Err(error) => {
            let diagnostic = error.diagnostic().to_string();
            super::append_provider_event_trace(
                state,
                session_id,
                "auxiliary-generation",
                "error",
                Some(diagnostic.clone()),
            )
            .await;
            Err(TracedFailure {
                diagnostic,
                classified: PluginStructuredGenerationFailure::new(
                    error.failure_kind(),
                    error.summary(),
                ),
            })
        }
    }
}

async fn generate_inner(
    state: &ServerState,
    input: AuxiliaryGenerationRequest,
    cancellation: ServiceCancellation,
) -> Result<AuxiliaryGenerationResult, GenerationError> {
    validate_request(&input)?;
    if cancellation.is_cancelled() {
        return Err(GenerationError::Cancelled);
    }
    let started = tokio::time::Instant::now();
    let resolved_request = |provider_plugin_id: String,
                            target: ResolvedModelRequestTarget,
                            timeout_ms: u64| ResolvedRequest {
        session_id: input.session_id,
        provider_plugin_id,
        target,
        system_prompt: input.system_prompt.clone(),
        prompt: input.prompt.clone(),
        structured_output: None,
        max_input_tokens: input.max_input_tokens,
        max_output_tokens: input.max_output_tokens,
        timeout_ms,
    };
    // The configured profile wins whenever it works. Only an unusable model (resolution failure
    // or a provider's model-unavailable classification) falls back to the session's own binding.
    let (error, configured) = match Box::pin(resolve_target(state, &input)).await {
        Ok((provider, target)) => {
            let identity = BindingIdentity::of(&provider, &target);
            match Box::pin(run(
                state,
                resolved_request(provider, target, input.timeout_ms),
                cancellation.clone(),
            ))
            .await
            {
                Err(error) if error.model_unusable() => (error, Some(identity)),
                result => return result,
            }
        }
        Err(error) => (GenerationError::from(error), None),
    };
    let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    let remaining_ms = input.timeout_ms.saturating_sub(elapsed_ms);
    if cancellation.is_cancelled() || remaining_ms == 0 {
        return Err(error);
    }
    let Some((provider, target, _)) =
        tokio::time::timeout(Duration::from_millis(remaining_ms), async {
            Box::pin(resolve_session_target(state, input.session_id)).await
        })
        .await
        .ok()
        .flatten()
    else {
        return Err(error);
    };
    let fallback = BindingIdentity::of(&provider, &target);
    if configured.as_ref() == Some(&fallback) {
        return Err(error);
    }
    record_fallback(
        state,
        input.session_id,
        &input.model_profile,
        configured.as_ref(),
        &fallback,
        &error,
    )
    .await;
    let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    let remaining_ms = input.timeout_ms.saturating_sub(elapsed_ms).max(1);
    Box::pin(run(
        state,
        resolved_request(provider, target, remaining_ms),
        cancellation,
    ))
    .await
    .map_err(|fallback_error| error.secondary(fallback_error))
}

/// Exact provider, model and account a request is bound to; equal bindings fail identically.
#[derive(Debug, Clone, PartialEq, Eq)]
struct BindingIdentity {
    provider_plugin_id: String,
    model_id: String,
    auth_profile: Option<String>,
}

impl BindingIdentity {
    fn of(provider: &str, target: &ResolvedModelRequestTarget) -> Self {
        Self {
            provider_plugin_id: provider.to_owned(),
            model_id: target.model_id.clone(),
            auth_profile: target.provider_context.auth_profile.clone(),
        }
    }
}

/// Make a fallback from a configured auxiliary model to the session's binding observable to
/// operators (trace, metric and log) without surfacing it as user-facing content.
async fn record_fallback(
    state: &ServerState,
    session_id: bcode_session_models::SessionId,
    model_profile: &str,
    configured: Option<&BindingIdentity>,
    fallback: &BindingIdentity,
    cause: &GenerationError,
) {
    let reason = if configured.is_some() {
        "model_unusable"
    } else {
        "resolution_failed"
    };
    let detail = serde_json::json!({
        "model_profile": model_profile,
        "reason": reason,
        "configured_provider": configured.map(|binding| &binding.provider_plugin_id),
        "configured_model": configured.map(|binding| &binding.model_id),
        "fallback_provider": fallback.provider_plugin_id,
        "fallback_model": fallback.model_id,
        "cause": cause.summary(),
    });
    tracing::info!(
        session_id = %session_id,
        model_profile,
        reason,
        configured_model = configured.map_or("", |binding| binding.model_id.as_str()),
        fallback_model = fallback.model_id.as_str(),
        "auxiliary model unusable; falling back to the session's model"
    );
    let mut labels = bcode_metrics::MetricLabels::new();
    labels.insert("reason".to_owned(), reason.to_owned());
    labels.insert(
        "fallback_provider".to_owned(),
        fallback.provider_plugin_id.clone(),
    );
    state
        .metrics
        .add_counter_with_labels("auxiliary_generation.model_fallback_total", 1, labels);
    super::append_provider_event_trace(
        state,
        session_id,
        "auxiliary-generation",
        "model_fallback",
        Some(detail.to_string()),
    )
    .await;
}

async fn run(
    state: &ServerState,
    input: ResolvedRequest,
    cancellation: ServiceCancellation,
) -> Result<AuxiliaryGenerationResult, GenerationError> {
    validate_resolved(&input)?;
    if cancellation.is_cancelled() {
        return Err(GenerationError::Cancelled);
    }
    let mut request = prepare_request(&input);
    super::apply_auxiliary_prompt_cache(
        &mut request,
        &state.session_config(input.session_id).await,
        &input.target.cache,
    );
    if local_request_estimate(&request).tokens > input.max_input_tokens {
        return Err("auxiliary request exceeds input allowance".into());
    }
    let ResolvedRequest {
        session_id,
        provider_plugin_id: provider,
        target,
        timeout_ms,
        ..
    } = input;
    let attempt = prepare_attempt(&provider, &request, target);
    // An approved external connection crosses as its recipe; its credentials are acquired here.
    let deadline = tokio::time::Instant::now() + Duration::from_millis(timeout_ms);
    let external = tokio::time::timeout_at(
        deadline,
        super::external_auth::context_for_dispatch(state, &provider, &request, None),
    )
    .await
    .map_err(|_| GenerationError::DeadlineExceeded)?
    .map_err(GenerationError::ExternalConnection)?;
    if let Some(context) = external {
        request.provider_context = context;
    }
    record_pending_request_usage(state, session_id, &attempt).await?;
    let mut collected = Collected::default();
    let inference = stream(
        state,
        &provider,
        &request,
        &cancellation,
        deadline,
        &mut collected,
    )
    .await;
    let usage_result = if let Some(usage) = &collected.usage {
        append_model_usage_event(
            state,
            session_id,
            request.turn_id.clone(),
            session_token_usage(usage, Some(&attempt)),
            Some(&attempt),
        )
        .await
        .map_err(GenerationError::from)
    } else {
        Ok(())
    };
    // The provider's normalized availability classification, not its error text, decides
    // whether the model itself is unusable for this binding.
    let inference = inference.map_err(|error| {
        if collected.model_unusable(&request.model_id) {
            GenerationError::ModelUnusable {
                cause: Box::new(error),
                denied: collected.availability
                    == Some(bcode_model::ModelCheckStatus::AccountDenied),
            }
        } else {
            error
        }
    });
    match (inference, usage_result) {
        (Err(primary), Err(secondary)) => return Err(primary.secondary(secondary)),
        (Err(error), _) | (_, Err(error)) => return Err(error),
        (Ok(()), Ok(())) => {}
    }
    check_cancel(&cancellation, deadline)?;
    Ok(AuxiliaryGenerationResult {
        text: collected.text,
        usage: collected.usage,
        model_id: request.model_id.clone(),
        provider_plugin_id: provider,
    })
}

async fn resolve_target(
    state: &ServerState,
    input: &AuxiliaryGenerationRequest,
) -> Result<(String, ResolvedModelRequestTarget), String> {
    let config = state.session_config(input.session_id).await;
    let selection = config
        .resolved_model_profile(&input.model_profile)
        .ok_or_else(|| "auxiliary model profile unavailable".to_owned())?;
    let provider = selection
        .provider_plugin_id
        .clone()
        .ok_or_else(|| "auxiliary provider selection unavailable".to_owned())?;
    let context = bcode_provider_auth::resolve_provider_request_context(
        bcode_provider_auth::ProviderRequestContextResolution {
            config: &config,
            selection,
        },
    );
    let target = resolve_model_request_target(
        state,
        ModelRequestTargetInput {
            session_id: Some(input.session_id),
            provider_plugin_id: Some(&provider),
            selected_model_id: config
                .resolved_model_profile(&input.model_profile)
                .and_then(|selection| selection.model_id)
                .as_deref(),
            provider_context: &context,
            native_default: false,
        },
    )
    .await
    .map_err(|error| {
        bcode_model_provider_runtime::sanitize_provider_diagnostic(&format!(
            "auxiliary model resolution failed: {error}"
        ))
    })?;
    Ok((provider, target))
}

/// Resolve the session's current conversational selection exactly as compaction does, and
/// whether its provider guarantees strict JSON schema output.
///
/// This is the same execution binding the session's turns use, including an account-bound
/// selection materialized with the configuration the session's turn verified.
pub async fn resolve_session_target(
    state: &ServerState,
    session_id: bcode_session_models::SessionId,
) -> Option<(String, ResolvedModelRequestTarget, bool)> {
    let selection =
        super::session_model_selection_with_runtime_context(state, session_id, None).await;
    let mut target = Box::pin(resolve_model_request_target(
        state,
        ModelRequestTargetInput {
            session_id: Some(session_id),
            provider_plugin_id: selection.provider_plugin_id.as_deref(),
            selected_model_id: selection.model_id.as_deref(),
            provider_context: &selection.provider_context,
            native_default: selection.native_default,
        },
    ))
    .await
    .ok()?;
    let provider = target
        .provider_plugin_id
        .clone()
        .or_else(|| selection.provider_plugin_id.clone())?;
    let strict = super::resolve_model_feature_negotiation(
        state,
        Some(&provider),
        &target.model_id,
        &target.provider_context,
    )
    .await
    .is_some_and(|facts| {
        matches!(
            strict_output_support(&facts),
            bcode_model::NegotiatedFeatureSupport::Guaranteed { .. }
        )
    });
    // Auxiliary work usually runs after the turn settled, with no client attached. An
    // account-bound selection is materialized for dispatch with the configuration the session's
    // turn verified, as compaction does; without it the request would reach the provider with no
    // credentials. Routing and negotiation above stay credential-free, as they are for turns.
    super::provider_accounts::materialize_for_session(
        state,
        session_id,
        Some(&provider),
        &target.model_id,
        &mut target.provider_context,
    )
    .await
    .ok()?;
    Some((provider, target, strict))
}

/// What a provider and its model together say about strict JSON schema output.
pub fn strict_output_support(
    facts: &super::ModelFeatureNegotiation,
) -> bcode_model::NegotiatedFeatureSupport {
    facts.provider.feature_support.negotiate(
        &facts.model.feature_support,
        bcode_model::RequestedModelFeature::StructuredOutput(
            bcode_model::StructuredOutputMode::StrictJsonSchema,
        ),
    )
}

fn prepare_request(input: &ResolvedRequest) -> ModelTurnRequest {
    let target = &input.target;
    ModelTurnRequest {
        context_lineage: None,
        session_id: input.session_id.into(),
        turn_id: format!("{}-auxiliary-{}", input.session_id, uuid::Uuid::new_v4()),
        model_id: target.model_id.clone(),
        provider_context: target.provider_context.clone(),
        system_prompt: Some(input.system_prompt.clone()),
        messages: vec![ModelMessage {
            role: MessageRole::User,
            content: vec![ContentBlock::Text {
                text: input.prompt.clone(),
            }],
        }],
        tools: Vec::new(),
        tool_call_policy: bcode_model::ToolCallRequestPolicy {
            choice: bcode_model::ToolChoice::None,
            ..Default::default()
        },
        tool_schema_mode: None,
        structured_output: input.structured_output.clone(),
        context_management: ContextManagementRequest::default(),
        parameters: ModelParameters {
            max_output_tokens: Some(input.max_output_tokens),
            ..Default::default()
        },
        prompt_cache: PromptCacheHints::default(),
        conversation_reuse: ConversationReuseHints::default(),
        metadata: BTreeMap::new(),
    }
}

fn prepare_attempt(
    provider: &str,
    request: &ModelTurnRequest,
    target: ResolvedModelRequestTarget,
) -> ModelRequestAttempt {
    ModelRequestAttempt {
        identity: bcode_session_models::ModelRequestIdentity {
            provider_plugin_id: provider.to_owned(),
            requested_model_id: target.requested_model_id.clone(),
            effective_model_id: target.model_id.clone(),
            model_turn_id: request.turn_id.clone(),
            request_id: request.turn_id.clone(),
            round: 0,
            request_fingerprint: stable_json_hash(&request),
            effective_auth_profile: request.provider_context.auth_profile.clone(),
            context_format_version: None,
            compatibility_key: None,
            context_epoch: 0,
        },
        provider_turn_id: request.turn_id.clone(),
        pricing: target.pricing,
        catalog_provider_id: target.catalog_provider_id,
        catalog_entry_id: target
            .catalog_identity
            .as_ref()
            .map(|identity| identity.catalog_entry_id.clone()),
        catalog_family: target
            .catalog_identity
            .as_ref()
            .and_then(|identity| identity.family.clone()),
        pricing_target: target.pricing_target,
        catalog_api_surface: target
            .catalog_identity
            .as_ref()
            .and_then(|identity| identity.api_surface),
        reuse_key: None,
        provider_state_key: None,
        request_message_count: request.messages.len(),
        context_through_sequence: 0,
        portable_context: String::new(),
        local_estimate: local_request_estimate(request),
        original_usage: None,
        managed_compaction_persisted: false,
    }
}

async fn stream(
    state: &ServerState,
    provider: &str,
    request: &ModelTurnRequest,
    cancellation: &ServiceCancellation,
    deadline: tokio::time::Instant,
    collected: &mut Collected,
) -> Result<(), GenerationError> {
    let payload = bcode_model::run_turn_payload(request).map_err(|message| {
        bcode_plugin::PluginServiceCallError::Service {
            code: "invalid_request".to_owned(),
            message,
        }
    })?;
    // External connections are read-only: no credential custody, so no writeback.
    let authority = if request.provider_context.external_auth_binding.is_some() {
        None
    } else {
        Some(super::provider_turn_host::authority(
            state.plugins.clone(),
            state.session_config(request.session_id.into()).await,
            state.optional_judgement.invalidation_handle(),
            provider,
            None,
        ))
    };
    let mut invocation = tokio::time::timeout_at(
        deadline,
        state
            .plugins
            .invoke_service_with_events_and_authority_scoped(
                provider,
                bcode_model::contract::INTERFACE_ID_STR,
                bcode_model::contract::OP_RUN_TURN.as_str(),
                payload,
                PluginInvocationScope::session(request.session_id.to_string()),
                authority,
            ),
    )
    .await
    .map_err(|_| GenerationError::DeadlineExceeded)?
    .map_err(GenerationError::from)?;
    let result = async {
        loop {
            check_cancel(cancellation, deadline)?;
            let next =
                tokio::time::timeout(Duration::from_millis(100), invocation.next_event()).await;
            let Ok(next) = next else {
                continue;
            };
            match next.map_err(GenerationError::from)? {
                StreamingServiceInvocationEvent::Event(payload) => {
                    let event = bcode_model::decode_turn_event(&payload).map_err(|message| {
                        bcode_plugin::PluginServiceCallError::Service {
                            code: "invalid_response".to_owned(),
                            message,
                        }
                    })?;
                    if collected.apply(event)? {
                        return Ok(());
                    }
                }
                StreamingServiceInvocationEvent::Response(result) => {
                    let response = result.map_err(GenerationError::from)?;
                    let _: serde_json::Value = decode_response(response)?;
                    return Err("auxiliary provider ended without terminal outcome".into());
                }
            }
        }
    }
    .await;
    // Preserve executor ownership while cancellation drains the remote invocation.
    let settlement = invocation.cancel_and_settle(Duration::from_secs(2)).await;
    // What the provider had reported when the call was cancelled was used all the same.
    while let Some(payload) = invocation.take_unread_event() {
        if let Ok(ProviderTurnEvent::Usage { usage }) = bcode_model::decode_turn_event(&payload) {
            collected.usage = Some(usage);
        }
    }
    drop(invocation);
    let cleanup = match settlement {
        bcode_plugin::PluginInvocationSettlement::Settled(response) => {
            response.error.map(|error| {
                GenerationError::from(bcode_plugin::PluginServiceCallError::Service {
                    code: error.code,
                    message: error.message,
                })
            })
        }
        bcode_plugin::PluginInvocationSettlement::Unknown => Some(GenerationError::from(
            "auxiliary provider cleanup outcome unknown",
        )),
    };
    match (result, cleanup) {
        (Err(primary), Some(secondary)) => Err(primary.secondary(secondary)),
        (Err(error), None) | (Ok(()), Some(error)) => Err(error),
        (Ok(()), None) => Ok(()),
    }
}

fn decode_response<R: serde::de::DeserializeOwned>(
    response: bcode_plugin_sdk::ServiceResponse,
) -> Result<R, GenerationError> {
    bcode_plugin::decode_service_response(response).map_err(GenerationError::from)
}

fn validate_request(request: &AuxiliaryGenerationRequest) -> Result<(), String> {
    if request.model_profile.trim().is_empty()
        || request.model_profile.len() > 256
        || request.prompt.trim().is_empty()
        || request
            .prompt
            .len()
            .saturating_add(request.system_prompt.len())
            > MAX_REQUEST_BYTES
        || request.max_input_tokens == 0
        || request.max_input_tokens > 64_000
        || request.max_output_tokens == 0
        || request.max_output_tokens > 4096
        || request.timeout_ms == 0
        || request.timeout_ms > 120_000
    {
        return Err("invalid auxiliary generation request".into());
    }
    Ok(())
}

fn validate_resolved(request: &ResolvedRequest) -> Result<(), String> {
    if request.prompt.trim().is_empty()
        || request
            .prompt
            .len()
            .saturating_add(request.system_prompt.len())
            > MAX_RESOLVED_REQUEST_BYTES
        || request.max_input_tokens == 0
        || request.max_input_tokens > MAX_RESOLVED_INPUT_TOKENS
        || request.max_output_tokens == 0
        || request.max_output_tokens > 4096
        || request.timeout_ms == 0
        || request.timeout_ms > 120_000
    {
        return Err("invalid auxiliary generation request".into());
    }
    Ok(())
}

fn check_cancel(
    cancellation: &bcode_plugin_sdk::ServiceCancellation,
    deadline: tokio::time::Instant,
) -> Result<(), GenerationError> {
    if cancellation.is_cancelled() {
        Err(GenerationError::Cancelled)
    } else if tokio::time::Instant::now() >= deadline {
        Err(GenerationError::DeadlineExceeded)
    } else {
        Ok(())
    }
}

#[derive(Default)]
struct Collected {
    text: String,
    usage: Option<bcode_model::TokenUsage>,
    availability: Option<bcode_model::ModelCheckStatus>,
    availability_model: Option<String>,
}

impl Collected {
    /// Whether the provider definitively classified `model_id` as unsupported on the attempted
    /// serving surface or denied to the attempted account.
    fn model_unusable(&self, model_id: &str) -> bool {
        matches!(
            self.availability,
            Some(
                bcode_model::ModelCheckStatus::Unsupported
                    | bcode_model::ModelCheckStatus::AccountDenied
            )
        ) && self.availability_model.as_deref() == Some(model_id)
    }

    fn apply(&mut self, event: ProviderTurnEvent) -> Result<bool, GenerationError> {
        match event {
            ProviderTurnEvent::ModelAvailability { observation } => {
                self.availability = Some(observation.status);
                self.availability_model = Some(observation.model_id);
            }
            ProviderTurnEvent::TextDelta { text }
            | ProviderTurnEvent::Output {
                event: bcode_model::ProviderOutputEvent::TextDelta { text },
                ..
            } => {
                if self.text.len().saturating_add(text.len()) > MAX_RESULT_BYTES {
                    return Err("auxiliary output exceeds allowance".into());
                }
                self.text.push_str(&text);
            }
            ProviderTurnEvent::Usage { usage } => self.usage = Some(usage),
            ProviderTurnEvent::ToolCallStarted { .. }
            | ProviderTurnEvent::ToolCallDelta { .. }
            | ProviderTurnEvent::ToolCallFinished { .. }
            | ProviderTurnEvent::Output {
                event:
                    bcode_model::ProviderOutputEvent::ToolCallStarted { .. }
                    | bcode_model::ProviderOutputEvent::ToolCallDelta { .. }
                    | bcode_model::ProviderOutputEvent::ToolCallFinished { .. },
                ..
            } => return Err("auxiliary tool calls are forbidden".into()),
            ProviderTurnEvent::Cancelled => return Err(GenerationError::Cancelled),
            ProviderTurnEvent::Error { error } => {
                return Err(GenerationError::Provider(Box::new(error)));
            }
            ProviderTurnEvent::TurnFinished {
                stop_reason: bcode_model::StopReason::MaxTokens,
            } => return Err(GenerationError::OutputLimit),
            ProviderTurnEvent::TurnFinished { stop_reason } => {
                if !matches!(
                    stop_reason,
                    bcode_model::StopReason::EndTurn | bcode_model::StopReason::StopSequence
                ) {
                    return Err("auxiliary generation did not complete".into());
                }
                if self.text.trim().is_empty() {
                    return Err("auxiliary provider returned empty output".into());
                }
                return Ok(true);
            }
            _ => {}
        }
        Ok(false)
    }
}

#[cfg(test)]
mod tests {
    use super::{Collected, MAX_RESULT_BYTES, check_cancel};
    use bcode_model::ProviderTurnEvent;
    use bcode_plugin_sdk::ServiceCancellation;
    use std::time::Duration;
    #[test]
    fn observed_usage_survives_malformed_output_and_cancellation() {
        let usage = bcode_model::TokenUsage {
            input_tokens: Some(12),
            output_tokens: Some(3),
            ..bcode_model::TokenUsage::default()
        };
        let mut collected = Collected::default();
        collected
            .apply(ProviderTurnEvent::Usage {
                usage: usage.clone(),
            })
            .unwrap();
        assert!(
            collected
                .apply(ProviderTurnEvent::ToolCallStarted {
                    call_id: "bad".into(),
                    name: "forbidden".into()
                })
                .is_err()
        );
        assert_eq!(collected.usage.as_ref(), Some(&usage));
        let cancellation = ServiceCancellation::default();
        cancellation.cancel();
        assert!(
            check_cancel(
                &cancellation,
                tokio::time::Instant::now() + Duration::from_secs(1)
            )
            .is_err()
        );
        assert_eq!(collected.usage.as_ref(), Some(&usage));
    }

    #[test]
    fn output_is_bounded_and_errors_are_normalized() {
        let mut result = Collected::default();
        assert!(
            result
                .apply(ProviderTurnEvent::TextDelta {
                    text: "x".repeat(MAX_RESULT_BYTES)
                })
                .is_ok()
        );
        assert!(
            result
                .apply(ProviderTurnEvent::TextDelta { text: "x".into() })
                .is_err()
        );
        assert!(
            Collected::default()
                .apply(ProviderTurnEvent::TurnFinished {
                    stop_reason: bcode_model::StopReason::EndTurn
                })
                .is_err()
        );
        assert!(
            Collected::default()
                .apply(ProviderTurnEvent::ToolCallStarted {
                    call_id: "id".into(),
                    name: "shell.run".into()
                })
                .is_err()
        );
    }
}

//! Bounded, non-session checks through the same provider turn runtime as normal generation.
use super::*;
use bcode_model::{
    ModelCheckReason as Reason, ModelCheckReport, ModelCheckResult, ModelCheckStatus as Status,
};

#[derive(Debug)]
pub struct ActiveCheck {
    pub owner: ClientId,
    pub cancellation: CancellationToken,
}

pub async fn cancel(state: &ServerState, owner: ClientId, id: &str) -> bool {
    let checks = state.model_checks.lock().await;
    checks
        .get(id)
        .filter(|check| check.owner == owner)
        .is_some_and(|check| {
            check.cancellation.cancel();
            true
        })
}

fn valid_request(check_id: &str, model_ids: &[String], timeout_seconds: u64) -> bool {
    !check_id.is_empty()
        && check_id.len() <= 128
        && check_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_-".contains(&byte))
        && !model_ids.is_empty()
        && model_ids.len() <= 16
        && (1..=60).contains(&timeout_seconds)
        && model_ids
            .iter()
            .all(|id| !id.is_empty() && id.len() <= 256 && !id.chars().any(char::is_control))
}

fn result(id: &str, status: Status, reason: Reason) -> ModelCheckResult {
    ModelCheckResult {
        model_id: id.to_owned(),
        status,
        reason,
        evidence_persisted: false,
        scope: None,
    }
}

pub struct CheckInput {
    pub check_id: String,
    pub session_id: Option<SessionId>,
    pub provider: Option<String>,
    pub model_ids: Vec<String>,
    pub timeout_seconds: u64,
    pub consent: bool,
}

pub async fn run(
    state: &ServerState,
    client: ClientId,
    input: CheckInput,
) -> Result<ModelCheckReport, &'static str> {
    let CheckInput {
        check_id,
        session_id,
        provider,
        model_ids,
        timeout_seconds,
        consent,
    } = input;
    if !valid_request(&check_id, &model_ids, timeout_seconds) {
        return Err("invalid bounded model check request");
    }
    if !consent {
        return Err("model checks require explicit provider request consent");
    }
    let cancellation = CancellationToken::new();
    {
        let mut checks = state.model_checks.lock().await;
        if checks.len() >= 16 || checks.contains_key(&check_id) {
            return Err("model check capacity or identity conflict");
        }
        checks.insert(
            check_id.clone(),
            ActiveCheck {
                owner: client,
                cancellation: cancellation.clone(),
            },
        );
    }
    let runtime = state.client_runtime_context(client).await;
    let mut selection = if let Some(session_id) = session_id {
        session_model_selection_with_runtime_context(state, session_id, runtime.clone()).await
    } else {
        runtime
            .clone()
            .map_or_else(SessionModelSelection::default, |context| {
                model_selection_from_runtime_context(state, context)
            })
    };
    if provider.is_some() {
        selection.provider_plugin_id = provider;
    }
    let config = runtime
        .as_ref()
        .and_then(|context| context.effective_config_toml.as_deref())
        .and_then(|contents| bcode_config::decode_effective_config(contents).ok())
        .unwrap_or_else(|| state.startup_config.clone());
    let mut results = Vec::with_capacity(model_ids.len());
    for id in &model_ids {
        if cancellation.is_cancelled() {
            results.push(result(id, Status::Cancelled, Reason::Cancelled));
            continue;
        }
        // Complete catalog view retains unverified candidates. Explicit provider lists and local
        // ignore rules still constrain check admission, not merely picker presentation.
        let list = resolved_provider_models(
            state,
            selection.provider_plugin_id.clone(),
            bcode_model::ModelListRequest {
                provider_context: selection.provider_context.clone(),
                selected_model_id: Some(id.clone()),
            },
        )
        .await;
        let admitted = list
            .as_ref()
            .is_ok_and(|list| list.models.iter().any(|model| model.model_id == *id));
        let ignored = selection
            .provider_plugin_id
            .as_deref()
            .and_then(|provider| bcode_config::effective_model_ignore_rules(provider).ok())
            .is_some_and(|rules| {
                let mut models = list
                    .as_ref()
                    .map_or_else(|_| Vec::new(), |list| list.models.clone());
                model_ignores::apply_model_ignores(&mut models, &rules);
                !models
                    .iter()
                    .any(|model| model.model_id == *id && !model_ignores::is_ignored(model))
            });
        if !admitted || ignored {
            results.push(result(id, Status::Inconclusive, Reason::InvalidRequest));
            continue;
        }
        let request = check_request(id, selection.provider_context.clone(), &list);
        results.push(
            check_one(
                state,
                selection.provider_plugin_id.clone(),
                &config,
                request,
                &cancellation,
                timeout_seconds,
            )
            .await,
        );
    }
    state.model_checks.lock().await.remove(&check_id);
    Ok(ModelCheckReport { results })
}

fn check_request(
    id: &str,
    mut context: bcode_model::ProviderRequestContext,
    list: &Result<bcode_model::ModelList, String>,
) -> ModelTurnRequest {
    context.api_surface = list
        .as_ref()
        .ok()
        .and_then(|list| list.models.iter().find(|model| model.model_id == id))
        .and_then(|model| model.api_surface)
        .or(context.api_surface);
    ModelTurnRequest {
        context_lineage: None,
        session_id: SessionId::new().into(),
        turn_id: uuid::Uuid::new_v4().to_string(),
        model_id: id.to_owned(),
        provider_context: context,
        system_prompt: None,
        messages: vec![ModelMessage {
            role: MessageRole::User,
            content: vec![ContentBlock::Text {
                text: "Reply OK.".to_owned(),
            }],
        }],
        tools: Vec::new(),
        tool_call_policy: bcode_model::ToolCallRequestPolicy::default(),
        tool_schema_mode: None,
        parameters: ModelParameters {
            max_output_tokens: Some(32),
            ..Default::default()
        },
        structured_output: None,
        context_management: bcode_model::ContextManagementRequest::default(),
        prompt_cache: bcode_model::PromptCacheHints::off(),
        conversation_reuse: bcode_model::ConversationReuseHints::default(),
        metadata: BTreeMap::new(),
    }
}

async fn check_one(
    state: &ServerState,
    provider: Option<String>,
    config: &bcode_config::BcodeConfig,
    request: ModelTurnRequest,
    cancellation: &CancellationToken,
    timeout_seconds: u64,
) -> ModelCheckResult {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(timeout_seconds);
    let Ok(provider_id) = model_provider_route(state, provider.as_deref()) else {
        return result(
            &request.model_id,
            Status::Inconclusive,
            Reason::InvalidRequest,
        );
    };
    let authority = provider_turn_host::authority(
        state.plugins.clone(),
        config.clone(),
        state.optional_judgement.invalidation_handle(),
        &provider_id,
        None,
    );
    let Ok(payload) = bcode_model::run_turn_payload(&request) else {
        return result(
            &request.model_id,
            Status::Inconclusive,
            Reason::InvalidRequest,
        );
    };
    let start_call = tokio::time::timeout_at(
        deadline,
        state
            .plugins
            .invoke_service_with_events_and_authority_scoped(
                &provider_id,
                bcode_model::contract::INTERFACE_ID_STR.to_owned(),
                bcode_model::contract::OP_RUN_TURN.as_str().to_owned(),
                payload,
                PluginInvocationScope::Global,
                Some(authority),
            ),
    );
    let Ok(Ok(mut invocation)) = (tokio::select! {
        biased;
        () = cancellation.cancelled() => {
            return result(&request.model_id, Status::Cancelled, Reason::Cancelled);
        },
        started = start_call => started,
    }) else {
        let timed_out = tokio::time::Instant::now() >= deadline;
        return result(
            &request.model_id,
            if timed_out {
                Status::Timeout
            } else {
                Status::Inconclusive
            },
            if timed_out {
                Reason::Timeout
            } else {
                Reason::InconclusiveProviderFailure
            },
        );
    };
    let mut report = result(
        &request.model_id,
        Status::Inconclusive,
        Reason::NoDefinitiveObservation,
    );
    let mut terminal = false;
    while !terminal {
        let next = tokio::select! {
            biased;
            () = cancellation.cancelled() => { report.status = Status::Cancelled; report.reason = Reason::Cancelled; break; },
            () = tokio::time::sleep_until(deadline) => { report.status = Status::Timeout; report.reason = Reason::Timeout; break; },
            next = invocation.next_event() => next,
        };
        let Ok(StreamingServiceInvocationEvent::Event(payload)) = next else {
            break;
        };
        match bcode_model::decode_turn_event(&payload) {
            Ok(ProviderTurnEvent::ModelAvailability { observation }) => {
                report.evidence_persisted = model_evidence::persist(state, &observation);
                report.status = observation.status;
                report.reason = observation.reason;
                report.scope = Some(observation.scope);
            }
            Ok(ProviderTurnEvent::TurnFinished { .. } | ProviderTurnEvent::Cancelled) => {
                terminal = true;
            }
            Ok(_) => {}
            Err(_) => break,
        }
    }
    // Cancelling the call cancels an unfinished check turn; settlement is bounded and does not
    // claim the provider stopped.
    let _ = invocation.cancel_and_settle(Duration::from_secs(2)).await;

    report
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn admission_bounds_and_control_characters() {
        let ids = vec!["gpt-example".to_owned()];
        assert!(valid_request("check-1", &ids, 20));
        assert!(!valid_request("", &ids, 20));
        assert!(!valid_request("check 1", &ids, 20));
        assert!(!valid_request("check-1", &[], 20));
        assert!(!valid_request("check-1", &vec!["model".to_owned(); 17], 20));
        assert!(!valid_request("check-1", &ids, 0));
        assert!(!valid_request("check-1", &ids, 61));
        assert!(!valid_request("check-1", &["model\n".to_owned()], 20));
    }

    #[test]
    fn unadmitted_result_has_no_evidence_or_scope() {
        let result = result("model", Status::Cancelled, Reason::Cancelled);
        assert!(!result.evidence_persisted);
        assert!(result.scope.is_none());
    }
}

//! Asks an LLM judge to choose among the best candidates of a route.

use std::collections::BTreeSet;
use std::time::{Duration, Instant};

use brouter_api_models::ChatCompletionRequest;
use brouter_introspection_models::{AccountStatus, IntrospectionSnapshot, ResourceSelector};
use brouter_provider::sent_controls;
use brouter_provider_models::{ModelCapability, ProviderId, RouteableModel};
use brouter_router::{
    JudgeAnswer, JudgeQuestion, deciding_prompt_text, estimated_judge_cost, judge_request,
    judge_shortlist, parse_judge_response, top_2_score_gap,
};
use brouter_router_models::{
    JudgeConfig, ModelReasoning, RoutingDecision, RoutingOptions, ScoredCandidate,
    should_fire_trigger,
};
use brouter_telemetry::{TelemetryError, now_millis};
use brouter_telemetry_models::{RoutingEvent, RoutingEventKind, UsageEvent};
use tokio::time::timeout;
use tracing::{debug, info, warn};

use crate::budget::{release_budget_reservation, reserve_budget};
use crate::decision::RouteInput;
use crate::{
    AppState, RuntimeRoutingState, client_name, context_usage_from_body, next_event_id,
    provider_in_cooldown, provider_status, record_routing_event, should_try_fallback,
};

/// Most models asked for one judgement.
const MAX_ATTEMPTS: usize = 3;

/// What the judge stage did.
pub struct Judgement {
    /// Why the judge was asked or not, for the event log.
    pub trigger: serde_json::Value,
    /// Candidates that the judge was shown; empty if it was not asked.
    pub shown: Vec<ScoredCandidate>,
    /// The answer or, if there is none, the last error.
    pub reasoning: Option<ModelReasoning>,
}

/// Asks the judge if its trigger fires, or if that is forced and there is a choice.
///
/// The decision is not changed. The judge only gets the prompt if the profile, the
/// account state and a local-only route allow it.
pub async fn judge(
    state: &AppState,
    runtime: &RuntimeRoutingState,
    request: &ChatCompletionRequest,
    decision: &RoutingDecision,
    input: &RouteInput,
) -> Judgement {
    let Some(config) = &runtime.llm_judge else {
        return Judgement {
            trigger: serde_json::json!({
                "configured": false,
                "fired": false,
                "reason": "judge not configured",
            }),
            shown: Vec::new(),
            reasoning: None,
        };
    };
    let shortlist = judge_shortlist(
        &decision.candidates,
        runtime.router.models(),
        &config.shortlist,
    );
    let rule_matched = runtime
        .router
        .rules()
        .iter()
        .any(|rule| rule.llm_judge && decision.features.matched_rules.contains(&rule.name));
    let score_gap = top_2_score_gap(&shortlist);
    let shows_top_pick = shortlist
        .first()
        .is_some_and(|candidate| candidate.model_id == decision.selected_model);
    let triggered = should_fire_trigger(&config.trigger, score_gap, rule_matched);

    let blocked = if shortlist.len() < 2 {
        Some("fewer than two candidates on the shortlist")
    } else if !shows_top_pick {
        Some("the best scored candidate is not on the shortlist")
    } else if !triggered && !input.force_judge {
        Some("score gap not below the threshold and no judge-enabled rule matched")
    } else {
        None
    };
    let judges = if blocked.is_none() {
        judge_models(state, runtime, config, decision, &input.options)
    } else {
        Vec::new()
    };
    let mut reason = blocked.unwrap_or(if triggered {
        "score gap or judge-enabled rule triggered"
    } else {
        "judge review requested"
    });
    let mut reasoning = None;
    if blocked.is_none() {
        let question = JudgeQuestion {
            prompt: &deciding_prompt_text(request),
            features: &decision.features,
            objective: decision.objective,
            shortlist: &shortlist,
            resource_summary: &resource_summary(
                &runtime.introspection_snapshots,
                brouter_introspection::now_millis(),
            ),
        };
        let call = Call {
            request,
            decision,
            input,
        };
        reasoning = ask(state, config, &question, &call, &judges).await;
        if reasoning.is_none() {
            reason = "no judge may get the prompt, fits it, is within the budgets and is not cooling down";
        }
    }
    let fired = reasoning.is_some();
    Judgement {
        trigger: serde_json::json!({
            "configured": true,
            "fired": fired,
            "reason": reason,
            "score_gap": (shortlist.len() >= 2).then_some(score_gap),
            "score_gap_threshold": config.trigger.score_gap_threshold,
            "rule_matched": rule_matched,
            "rule_triggered_enabled": config.trigger.rule_triggered,
            "shortlist_size": config.shortlist.size,
            "shortlist": shortlist
                .iter()
                .map(|candidate| candidate.model_id.as_str())
                .collect::<Vec<_>>(),
        }),
        shown: if fired { shortlist } else { Vec::new() },
        reasoning,
    }
}

/// Returns the models that may judge, in the order to try them: that of the judge
/// settings, then others of its provider, then the rest, cheapest first.
///
/// A judge that the user has configured only needs to be allowed to see the prompt. A
/// model that brouter picks must also be one that may answer the request, and its price
/// must be known.
fn judge_models(
    state: &AppState,
    runtime: &RuntimeRoutingState,
    config: &JudgeConfig,
    decision: &RoutingDecision,
    options: &RoutingOptions,
) -> Vec<RouteableModel> {
    let models = runtime.router.models();
    let configured = models
        .iter()
        .find(|model| model.id == config.model)
        .cloned()
        .or_else(|| unlisted_model(state, config));
    let provider = config
        .provider
        .clone()
        .or_else(|| configured.as_ref().map(|model| model.provider.clone()));
    let mut others = models
        .iter()
        .filter(|model| model.has_capability(ModelCapability::Chat))
        .filter(|model| model.metadata.has_known_price)
        .cloned()
        .collect::<Vec<_>>();
    let price =
        |model: &RouteableModel| model.input_cost_per_million + model.output_cost_per_million;
    others.sort_by(|left, right| {
        let is_other = |model: &RouteableModel| Some(&model.provider) != provider.as_ref();
        is_other(left)
            .cmp(&is_other(right))
            .then(price(left).total_cmp(&price(right)))
            .then(left.quality.cmp(&right.quality))
    });

    let is_users_choice = state.config.router.llm_judge.is_some();
    let mut seen = BTreeSet::new();
    configured
        .into_iter()
        .filter(|model| model.has_capability(ModelCapability::Chat))
        .map(|model| (model, is_users_choice))
        .chain(others.into_iter().map(|model| (model, false)))
        .filter(|(model, is_users_choice)| {
            let exclusion = if *is_users_choice {
                runtime.router.prompt_exclusion(model, decision, options)
            } else {
                runtime.router.policy_exclusion(model, decision, options)
            };
            if let Some(reason) = exclusion {
                debug!(model_id = %model.id, %reason, "model may not judge this request");
                return false;
            }
            !provider_in_cooldown(state, &model.provider)
                && !in_judge_cooldown(state, &model.provider)
        })
        .map(|(model, _)| model)
        // Aliases and variants of a model would answer the same.
        .filter(|model| seen.insert((model.provider.clone(), model.upstream_model.clone())))
        .collect()
}

/// Returns a judge that is not a routeable model but has a configured provider. Its
/// price is unknown and counts as free, of which validation warns.
fn unlisted_model(state: &AppState, config: &JudgeConfig) -> Option<RouteableModel> {
    let provider = config.provider.clone()?;
    state
        .config
        .providers
        .contains_key(provider.as_str())
        .then(|| RouteableModel {
            id: config.model.clone(),
            provider,
            upstream_model: config.model.to_string(),
            context_window: 128_000,
            input_cost_per_million: 0.0,
            output_cost_per_million: 0.0,
            quality: 50,
            capabilities: vec![ModelCapability::Chat],
            attributes: std::collections::BTreeMap::new(),
            display_badges: Vec::new(),
            max_estimated_cost: state.config.router.max_estimated_cost,
            metadata: brouter_catalog_models::ResolvedModelMetadata::default(),
        })
}

/// Tries the judges until one gives a usable answer. Returns `None` if none could be
/// asked.
async fn ask(
    state: &AppState,
    config: &JudgeConfig,
    question: &JudgeQuestion<'_>,
    call: &Call<'_>,
    judges: &[RouteableModel],
) -> Option<ModelReasoning> {
    let decision = call.decision;
    let judge_request = judge_request(config, question);
    // The judge shall not use up what the answer itself needs.
    let answer_cost = decision
        .candidates
        .first()
        .map_or(0.0, |candidate| candidate.estimated_cost);
    let mut spent = 0.0;
    let mut attempts = 0;
    let mut failed_providers = BTreeSet::<&ProviderId>::new();
    let mut last_failure = None;
    for model in judges {
        if attempts == MAX_ATTEMPTS {
            break;
        }
        if failed_providers.contains(&model.provider) {
            continue;
        }
        let Some(cost) = estimated_judge_cost(model, &judge_request) else {
            debug!(model_id = %model.id, "the judge request does not fit the model");
            continue;
        };
        let is_over = |limit: Option<f64>, cost: f64| limit.is_some_and(|limit| cost > limit);
        if is_over(model.max_estimated_cost, cost)
            || is_over(config.max_estimated_cost, spent + cost)
        {
            debug!(model_id = %model.id, cost, "judging would exceed a cost limit");
            continue;
        }
        let session_id = call.input.session_id.as_deref();
        let reservation = match reserve_budget(state, session_id, cost, answer_cost).await {
            Ok(Some(reservation)) => reservation,
            Ok(None) => {
                debug!(model_id = %model.id, cost, "the session has no budget left for the judge");
                continue;
            }
            Err(error) => {
                warn!(%error, "the session budget is unknown, so no judge is asked");
                break;
            }
        };
        attempts += 1;
        let limit = if model.id == config.model {
            config.timeout
        } else {
            config.fallback_timeout
        };
        let attempt = attempt(state, model, &judge_request, cost, limit).await;
        spent += attempt.spent;
        if attempt.has_failed {
            failed_providers.insert(&model.provider);
        }
        match call.record(state, model, &judge_request, &attempt).await {
            Ok(true) => release_budget_reservation(state, reservation),
            // The cost is in no record, so it stays reserved.
            Ok(false) => {}
            Err(error) => warn!(%error, "a judge attempt could not be recorded"),
        }
        let answer = attempt
            .answer
            .and_then(|body| parse_judge_response(&body, question.shortlist));
        match answer {
            Ok(answer) => {
                info!(model_id = %model.id, chosen_model = %answer.chosen_model, "judge answered");
                return Some(reasoning(model, answer, decision));
            }
            Err(error) => {
                warn!(model_id = %model.id, %error, "judge failed");
                last_failure = Some(ModelReasoning {
                    model_id: model.id.clone(),
                    rationale: "The judge gave no usable answer; the best scored model stays."
                        .to_string(),
                    chosen_model: decision.selected_model.clone(),
                    service_tier: None,
                    reasoning_effort: None,
                    overridden: false,
                    error: Some(error),
                });
            }
        }
    }
    last_failure
}

/// What one judge did with the request.
struct Attempt {
    /// The body of a successful response, else what went wrong.
    answer: Result<serde_json::Value, String>,
    status: Option<u16>,
    /// Whether other models of the provider would fail as well.
    has_failed: bool,
    estimated_cost: f64,
    /// What counts towards the budget of the judgement. Refused requests cost nothing.
    spent: f64,
    latency: Duration,
}

/// Asks one judge, for a limited time. If it hangs or its provider has trouble, that
/// provider is not asked to judge for a while, so that the next requests need not wait.
async fn attempt(
    state: &AppState,
    model: &RouteableModel,
    request: &ChatCompletionRequest,
    estimated_cost: f64,
    limit: Duration,
) -> Attempt {
    let started_at = Instant::now();
    let response = timeout(
        limit,
        state
            .provider_client
            .chat_completions_best_effort(&state.providers, model, request),
    )
    .await;
    let took_too_long = response.is_err();
    let (answer, status, needs_cooldown) = match response {
        Err(_) => (Err("the judge took too long".to_string()), None, true),
        Ok(Err(error)) => (
            Err(error.to_string()),
            None,
            should_try_fallback(provider_status(error.status())),
        ),
        Ok(Ok(response)) => {
            let status = provider_status(response.status);
            let answer = if status.is_success() {
                Ok(response.body)
            } else {
                Err(format!("the judge returned status {}", response.status))
            };
            (answer, Some(response.status), should_try_fallback(status))
        }
    };
    if needs_cooldown && let Ok(mut cooldowns) = state.judge_cooldowns.lock() {
        let until = Instant::now() + Duration::from_millis(state.provider_cooldown_ms);
        cooldowns.insert(model.provider.clone(), until);
    }
    Attempt {
        has_failed: answer.is_err(),
        spent: if answer.is_ok() || took_too_long {
            estimated_cost
        } else {
            0.0
        },
        answer,
        status,
        estimated_cost,
        latency: started_at.elapsed(),
    }
}

/// Returns an estimated cost for display, or `None` if it leaves out an unknown price.
pub fn known_cost(model: &RouteableModel, estimated_cost: f64) -> Option<f64> {
    model.metadata.has_known_price.then_some(estimated_cost)
}

fn in_judge_cooldown(state: &AppState, provider: &ProviderId) -> bool {
    state.judge_cooldowns.lock().is_ok_and(|cooldowns| {
        cooldowns
            .get(provider)
            .is_some_and(|until| Instant::now() < *until)
    })
}

/// The request whose route is judged.
struct Call<'a> {
    request: &'a ChatCompletionRequest,
    decision: &'a RoutingDecision,
    input: &'a RouteInput,
}

impl Call<'_> {
    /// Records an attempt like any other provider attempt, so that its cost counts for the
    /// session. Returns `false` if the route is only explained, which records nothing.
    async fn record(
        &self,
        state: &AppState,
        model: &RouteableModel,
        judge_request: &ChatCompletionRequest,
        attempt: &Attempt,
    ) -> Result<bool, TelemetryError> {
        let Some(request_id) = &self.input.request_id else {
            return Ok(false);
        };
        let sent = sent_controls(&state.providers, model, judge_request);
        let usage = attempt
            .answer
            .as_ref()
            .ok()
            .map(|body| context_usage_from_body(body, self.decision));
        let event = UsageEvent {
            timestamp_ms: now_millis(),
            session_id: self.input.session_id.clone(),
            selected_model: model.id.clone(),
            provider: Some(model.provider.to_string()),
            upstream_model: Some(model.upstream_model.clone()),
            service_tier: sent.service_tier,
            reasoning_effort: sent.reasoning_effort,
            resource_pools: Vec::new(),
            judge_model: None,
            judge_overridden: None,
            judge_error: None,
            judge_rationale: None,
            routing_reasons: vec!["asked as the judge of a route".to_string()],
            fallback_used: None,
            estimated_cost: attempt.estimated_cost,
            latency_ms: u64::try_from(attempt.latency.as_millis()).ok(),
            status_code: attempt.status,
            provider_error: attempt
                .status
                .is_none()
                .then(|| attempt.answer.as_ref().err().cloned())
                .flatten(),
            prompt_tokens: usage.as_ref().and_then(|usage| usage.prompt_tokens),
            completion_tokens: usage.as_ref().and_then(|usage| usage.completion_tokens),
            total_tokens: usage.as_ref().and_then(|usage| usage.total_tokens),
            // The size of the session is that of its own messages, not of this question.
            context_tokens: None,
            context_window: None,
            context_source: None,
            success: attempt.answer.is_ok(),
        };
        state.telemetry.record(&event).await?;
        let routing_event = RoutingEvent {
            timestamp_ms: event.timestamp_ms,
            event_id: next_event_id(),
            session_id: self.input.session_id.clone(),
            request_id: request_id.clone(),
            kind: RoutingEventKind::JudgeInvocation,
            client: client_name(self.request),
            payload: serde_json::json!({
                "model_id": event.selected_model,
                "provider": event.provider,
                "upstream_model": event.upstream_model,
                "estimated_cost": known_cost(model, event.estimated_cost),
                "latency_ms": event.latency_ms,
                "status_code": event.status_code,
                "provider_error": event.provider_error,
                "prompt_tokens": event.prompt_tokens,
                "completion_tokens": event.completion_tokens,
                "total_tokens": event.total_tokens,
                "success": event.success,
            }),
        };
        if let Err(error) = record_routing_event(state, self.request, routing_event).await {
            warn!(%error, "the event of a judge attempt could not be recorded");
        }
        Ok(true)
    }
}

fn reasoning(
    model: &RouteableModel,
    answer: JudgeAnswer,
    decision: &RoutingDecision,
) -> ModelReasoning {
    ModelReasoning {
        model_id: model.id.clone(),
        rationale: answer.rationale,
        overridden: answer.chosen_model != decision.selected_model,
        chosen_model: answer.chosen_model,
        service_tier: answer.service_tier,
        reasoning_effort: answer.reasoning_effort,
        error: None,
    }
}

/// Describes the resource pools that count now, one per line.
fn resource_summary(snapshots: &[IntrospectionSnapshot], now_ms: u64) -> Vec<String> {
    snapshots
        .iter()
        .filter_map(|snapshot| Some((&snapshot.provider, snapshot.account.as_ref()?)))
        .filter(|(_, account)| account.status != AccountStatus::Disabled)
        .flat_map(|(provider, account)| {
            account
                .pools
                .iter()
                .filter(|pool| !pool.is_expired(now_ms))
                .map(move |pool| {
                    format!(
                        "provider={provider} pool={} kind={:?} unit={:?} remaining={} total={} reset_at_ms={} applies_to={}",
                        pool.id,
                        pool.kind,
                        pool.unit,
                        optional_f64(pool.remaining),
                        optional_f64(pool.total),
                        optional_u64(pool.reset_at_ms.or(pool.refill_at_ms).or(pool.expires_at_ms)),
                        selector_summary(&pool.applies_to),
                    )
                })
        })
        .collect()
}

fn optional_f64(value: Option<f64>) -> String {
    value.map_or_else(|| "unknown".to_string(), |value| format!("{value:.3}"))
}

fn optional_u64(value: Option<u64>) -> String {
    value.map_or_else(|| "unknown".to_string(), |value| value.to_string())
}

fn selector_summary(selector: &ResourceSelector) -> String {
    let mut parts = Vec::new();
    if !selector.providers.is_empty() {
        parts.push(format!(
            "providers=[{}]",
            selector
                .providers
                .iter()
                .map(ProviderId::as_str)
                .collect::<Vec<_>>()
                .join(",")
        ));
    }
    if !selector.attributes.is_empty() {
        parts.push(format!("attributes={:?}", selector.attributes));
    }
    if parts.is_empty() {
        "all".to_string()
    } else {
        parts.join(" ")
    }
}

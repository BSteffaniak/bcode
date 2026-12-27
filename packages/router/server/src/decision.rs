//! Decides the route of a chat request.
//!
//! The server and every way to explain a route use this same code. Deciding changes
//! nothing of a session but its budget, which pays for the judge, and records nothing
//! but the attempts of the judge.

use std::sync::Arc;

use brouter_api_models::{ChatCompletionRequest, ReasoningEffort};
use brouter_introspection::{DynamicPolicyConfig, dynamic_policy_effects, now_millis};
use brouter_introspection_models::{DynamicPolicyEffect, ResourceSelector};
use brouter_provider::sent_controls;
use brouter_provider_models::{ModelId, RouteableModel};
use brouter_router::RouterError;
use brouter_router_models::{
    ModelReasoning, PromptFeatures, ReasoningLevel, RoutingDecision, RoutingOptions,
    ScoredCandidate, SelectedRequestControls,
};

use crate::judge::{Judgement, judge};
use crate::{AppState, RuntimeRoutingState};

/// What decides a route besides the request itself.
pub struct RouteInput {
    pub is_first_message: bool,
    pub options: RoutingOptions,
    /// Asks the judge even if its trigger does not fire.
    pub force_judge: bool,
    /// Session that pays for the judge.
    pub session_id: Option<String>,
    /// ID to record the judge attempts under; `None` records nothing.
    pub request_id: Option<String>,
}

/// A decided route. It keeps the runtime state it was decided from, so that a refresh
/// in the meantime does not change what its model IDs mean.
#[derive(Clone)]
pub struct Route {
    pub runtime: Arc<RuntimeRoutingState>,
    /// The decision; its request controls are those sent to the selected model.
    pub decision: RoutingDecision,
    /// Why the judge was asked or not.
    pub judge_trigger: serde_json::Value,
    pub control_sources: ControlSources,
    effects: Vec<DynamicPolicyEffect>,
    chosen_controls: SelectedRequestControls,
}

/// Where the request controls of a decision come from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub struct ControlSources {
    pub reasoning_effort: ControlSource,
    pub service_tier: ControlSource,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ControlSource {
    Request,
    Judge,
    ModelAttribute,
    DetectedReasoning,
    /// A low resource pool forbids what was chosen before.
    DynamicPolicy,
    /// The provider or its configuration replaced what was chosen.
    Provider,
    /// Nothing is sent, so the default of the provider applies.
    Default,
}

/// A request as it goes to one candidate.
pub struct AttemptRequest {
    pub request: ChatCompletionRequest,
    /// What the provider gets of the request controls, and the pools that this uses.
    pub controls: SelectedRequestControls,
}

/// Decides the route of a chat request.
///
/// The dynamic policy effects of `input.options` are replaced by the current ones.
pub async fn decide(
    state: &AppState,
    runtime: Arc<RuntimeRoutingState>,
    request: &ChatCompletionRequest,
    mut input: RouteInput,
) -> Result<Route, RouterError> {
    let effects = current_effects(state, &runtime);
    input.options.dynamic_policy_effects.clone_from(&effects);
    let mut decision = runtime.router.route_chat_with_options(
        request,
        input.is_first_message,
        input.options.clone(),
    )?;
    let Judgement {
        trigger,
        shown,
        reasoning,
    } = judge(state, &runtime, request, &decision, &input).await;
    if let Some(reasoning) = &reasoning {
        decision.selected_model = reasoning.chosen_model.clone();
    }
    decision.reasoning = reasoning;

    let mut chosen = select_controls(&runtime, &effects, request, &decision, &shown);
    // The judge chose from what it saw. Only the request or a policy may lead to a
    // variant beyond that.
    let is_judged = decision
        .reasoning
        .as_ref()
        .is_some_and(|reasoning| reasoning.error.is_none());
    let is_overruled = [chosen.sources.reasoning_effort, chosen.sources.service_tier]
        .iter()
        .any(|source| {
            matches!(
                source,
                ControlSource::Request | ControlSource::DynamicPolicy
            )
        });
    let candidates = if is_judged && !is_overruled {
        &[]
    } else {
        decision.candidates.as_slice()
    };
    if let Some(model) = find_model(&runtime, &decision.selected_model)
        && let Some(replacement) =
            matching_sibling(&runtime, model, &chosen.controls, &shown, candidates)
    {
        decision.selected_model = replacement;
        chosen
            .reasons
            .push("matched selected request controls".to_string());
    }
    promote_selected_candidate(&mut decision);
    decision.reasons.append(&mut chosen.reasons);

    let mut route = Route {
        runtime,
        decision,
        judge_trigger: trigger,
        control_sources: chosen.sources,
        effects,
        chosen_controls: chosen.controls,
    };
    if let Some(model) = route.model(&route.decision.selected_model) {
        let sent = route.attempt(state, request, model).controls;
        route.control_sources = ControlSources {
            reasoning_effort: sent_source(
                chosen.sources.reasoning_effort,
                route.chosen_controls.reasoning_effort.as_ref(),
                sent.reasoning_effort.as_ref(),
            ),
            service_tier: sent_source(
                chosen.sources.service_tier,
                route.chosen_controls.service_tier.as_ref(),
                sent.service_tier.as_ref(),
            ),
        };
        route.decision.request_controls = sent;
    }
    Ok(route)
}

impl Route {
    pub fn model(&self, id: &ModelId) -> Option<&RouteableModel> {
        find_model(&self.runtime, id)
    }

    /// Prepares the request for a candidate. The judge and the alignment of variants
    /// only count for the selected model; a fallback gets controls of its own.
    pub fn attempt(
        &self,
        state: &AppState,
        request: &ChatCompletionRequest,
        model: &RouteableModel,
    ) -> AttemptRequest {
        let controls = if model.id == self.decision.selected_model {
            self.chosen_controls.clone()
        } else {
            controls_for(
                &self.effects,
                request,
                &self.decision.features,
                model,
                (None, None),
            )
            .controls
        };
        let request = with_controls(request, &controls);
        let sent = sent_controls(&state.providers, model, &request);
        let mut controls = SelectedRequestControls {
            service_tier: sent.service_tier,
            reasoning_effort: sent.reasoning_effort,
            resource_pools: Vec::new(),
        };
        controls.resource_pools = resource_pool_ids(&self.runtime, model, &controls);
        AttemptRequest { request, controls }
    }
}

fn current_effects(state: &AppState, runtime: &RuntimeRoutingState) -> Vec<DynamicPolicyEffect> {
    let policy = &state.config.router.dynamic_policy;
    dynamic_policy_effects(
        &runtime.introspection_snapshots,
        DynamicPolicyConfig {
            low_remaining_ratio: policy.low_remaining_ratio,
            critical_remaining_ratio: policy.critical_remaining_ratio,
            low_remaining_penalty: policy.low_remaining_penalty,
            exclude_when_exhausted: policy.exclude_when_exhausted,
        },
        &policy.disable_attributes_when_low,
        now_millis(),
    )
}

fn find_model<'a>(runtime: &'a RuntimeRoutingState, id: &ModelId) -> Option<&'a RouteableModel> {
    runtime.router.models().iter().find(|model| &model.id == id)
}

struct ChosenControls {
    controls: SelectedRequestControls,
    sources: ControlSources,
    reasons: Vec<String>,
}

fn select_controls(
    runtime: &RuntimeRoutingState,
    effects: &[DynamicPolicyEffect],
    request: &ChatCompletionRequest,
    decision: &RoutingDecision,
    shown: &[ScoredCandidate],
) -> ChosenControls {
    let Some(model) = find_model(runtime, &decision.selected_model) else {
        return ChosenControls {
            controls: SelectedRequestControls::default(),
            sources: ControlSources {
                reasoning_effort: ControlSource::Default,
                service_tier: ControlSource::Default,
            },
            reasons: Vec::new(),
        };
    };
    let judged = decision
        .reasoning
        .as_ref()
        .map_or((None, None), |reasoning| {
            judged_controls(runtime, model, reasoning, shown)
        });
    controls_for(effects, request, &decision.features, model, judged)
}

/// Returns the service tier and reasoning effort of the judge as far as the chosen
/// model has them, itself or as a variant that the judge was shown.
fn judged_controls(
    runtime: &RuntimeRoutingState,
    model: &RouteableModel,
    reasoning: &ModelReasoning,
    shown: &[ScoredCandidate],
) -> (Option<String>, Option<String>) {
    let is_offered = |matches: &dyn Fn(&RouteableModel) -> bool| {
        matches(model)
            || shown
                .iter()
                .filter_map(|candidate| find_model(runtime, &candidate.model_id))
                .any(|sibling| is_sibling(sibling, model) && matches(sibling))
    };
    let service_tier = reasoning
        .service_tier
        .clone()
        .filter(|tier| is_offered(&|model| has_tier(model, tier)));
    let reasoning_effort = reasoning.reasoning_effort.clone().filter(|effort| {
        reasoning_effort_from_name(effort).is_some()
            && (!model.attributes.contains_key("reasoning_effort")
                || is_offered(&|model| model.attributes.get("reasoning_effort") == Some(effort)))
    });
    (service_tier, reasoning_effort)
}

/// Chooses the request controls for a model: those of the request, else those of the
/// judge, else those of the model, else the effort that the prompt seems to need.
fn controls_for(
    effects: &[DynamicPolicyEffect],
    request: &ChatCompletionRequest,
    features: &PromptFeatures,
    model: &RouteableModel,
    (judged_tier, judged_effort): (Option<String>, Option<String>),
) -> ChosenControls {
    let requested_tier = request
        .extra
        .get("service_tier")
        .and_then(serde_json::Value::as_str)
        .map(ToOwned::to_owned);
    let model_tier = model
        .attributes
        .get("service_tier")
        .or_else(|| model.attributes.get("latency_class"))
        .cloned();
    let (service_tier, tier_source) = if requested_tier.is_some() {
        (requested_tier, ControlSource::Request)
    } else if judged_tier.is_some() {
        (judged_tier, ControlSource::Judge)
    } else if model_tier.is_some() {
        (model_tier, ControlSource::ModelAttribute)
    } else {
        (None, ControlSource::Default)
    };
    let (effort, effort_source) = match (
        request.reasoning_effort,
        judged_effort,
        model.attributes.get("reasoning_effort"),
    ) {
        (Some(effort), ..) => (
            reasoning_effort_name(effort).to_string(),
            ControlSource::Request,
        ),
        (None, Some(effort), _) => (effort, ControlSource::Judge),
        (None, None, Some(effort)) => (effort.clone(), ControlSource::ModelAttribute),
        (None, None, None) => {
            let effort = match features.reasoning {
                ReasoningLevel::Low => "low",
                ReasoningLevel::Medium => "medium",
                ReasoningLevel::High => "high",
            };
            (effort.to_string(), ControlSource::DetectedReasoning)
        }
    };
    let mut chosen = ChosenControls {
        controls: SelectedRequestControls {
            service_tier,
            reasoning_effort: Some(effort),
            resource_pools: Vec::new(),
        },
        sources: ControlSources {
            reasoning_effort: effort_source,
            service_tier: tier_source,
        },
        reasons: Vec::new(),
    };
    for effect in effects {
        apply_effect(effect, model, &mut chosen);
    }
    chosen
}

/// Applies a dynamic policy effect to the controls. An effort that the client asked
/// for stays, as brouter never replaces it.
fn apply_effect(effect: &DynamicPolicyEffect, model: &RouteableModel, chosen: &mut ChosenControls) {
    let lower_effort = |chosen: &mut ChosenControls| {
        if chosen.sources.reasoning_effort == ControlSource::Request {
            return false;
        }
        chosen.controls.reasoning_effort = Some("medium".to_string());
        chosen.sources.reasoning_effort = ControlSource::DynamicPolicy;
        true
    };
    let lower_tier = |chosen: &mut ChosenControls| {
        chosen.controls.service_tier = Some("standard".to_string());
        chosen.sources.service_tier = ControlSource::DynamicPolicy;
    };
    match effect {
        DynamicPolicyEffect::Exclude { selector, .. }
            if selector_matches_controls(selector, model, &chosen.controls) =>
        {
            let is_priority = chosen.controls.service_tier.as_deref() == Some("priority");
            if is_priority {
                lower_tier(chosen);
            }
            let is_high = chosen.controls.reasoning_effort.as_deref() == Some("high");
            let lowered = (is_high && lower_effort(chosen)) || is_priority;
            if lowered {
                chosen
                    .reasons
                    .push("dynamic policy downgraded expensive request controls".to_string());
            }
        }
        DynamicPolicyEffect::DisableAttribute {
            selector,
            key,
            value,
            ..
        } if selector_matches_controls(selector, model, &chosen.controls) => {
            if key == "latency_class" && chosen.controls.service_tier.as_ref() == Some(value) {
                lower_tier(chosen);
                chosen.reasons.push(format!(
                    "dynamic policy disabled latency_class={value}; using standard"
                ));
            }
            if key == "reasoning_effort"
                && chosen.controls.reasoning_effort.as_ref() == Some(value)
                && lower_effort(chosen)
            {
                chosen.reasons.push(format!(
                    "dynamic policy disabled reasoning_effort={value}; using medium"
                ));
            }
        }
        _ => {}
    }
}

/// Finds the variant of a model that fits the chosen controls better than the model.
///
/// A variant with all controls is best. Else one without a reasoning effort of its own
/// will do, as it accepts any. What the judge was shown comes first.
fn matching_sibling(
    runtime: &RuntimeRoutingState,
    model: &RouteableModel,
    controls: &SelectedRequestControls,
    shown: &[ScoredCandidate],
    candidates: &[ScoredCandidate],
) -> Option<ModelId> {
    let siblings = || {
        shown
            .iter()
            .chain(candidates)
            .filter_map(|candidate| find_model(runtime, &candidate.model_id))
            .filter(|sibling| is_sibling(sibling, model))
    };
    let fits = |model: &RouteableModel, needs_effort: bool| {
        controls
            .service_tier
            .as_ref()
            .is_none_or(|tier| has_tier(model, tier))
            && match (
                &controls.reasoning_effort,
                model.attributes.get("reasoning_effort"),
            ) {
                (Some(effort), Some(own)) => own == effort,
                (Some(_), None) => !needs_effort,
                (None, _) => true,
            }
    };
    [true, false]
        .into_iter()
        .find_map(|needs_effort| {
            std::iter::once(model)
                .chain(siblings())
                .find(|sibling| fits(sibling, needs_effort))
        })
        .filter(|sibling| sibling.id != model.id)
        .map(|sibling| sibling.id.clone())
}

fn is_sibling(left: &RouteableModel, right: &RouteableModel) -> bool {
    left.provider == right.provider && left.upstream_model == right.upstream_model
}

fn has_tier(model: &RouteableModel, tier: &String) -> bool {
    model.attributes.get("service_tier") == Some(tier)
        || model.attributes.get("latency_class") == Some(tier)
}

fn promote_selected_candidate(decision: &mut RoutingDecision) {
    if let Some(index) = decision
        .candidates
        .iter()
        .position(|candidate| candidate.model_id == decision.selected_model)
    {
        let candidate = decision.candidates.remove(index);
        decision.candidates.insert(0, candidate);
    }
}

fn sent_source(
    source: ControlSource,
    chosen: Option<&String>,
    sent: Option<&String>,
) -> ControlSource {
    match sent {
        None => ControlSource::Default,
        Some(_) if sent == chosen => source,
        Some(_) => ControlSource::Provider,
    }
}

fn with_controls(
    request: &ChatCompletionRequest,
    controls: &SelectedRequestControls,
) -> ChatCompletionRequest {
    let mut request = request.clone();
    if request.reasoning_effort.is_none() {
        request.reasoning_effort = controls
            .reasoning_effort
            .as_deref()
            .and_then(reasoning_effort_from_name);
    }
    if let Some(service_tier) = &controls.service_tier {
        request.extra.insert(
            "service_tier".to_string(),
            serde_json::Value::String(service_tier.clone()),
        );
    }
    request
}

fn reasoning_effort_from_name(value: &str) -> Option<ReasoningEffort> {
    match value {
        "none" | "off" => Some(ReasoningEffort::None),
        "minimal" => Some(ReasoningEffort::Minimal),
        "low" => Some(ReasoningEffort::Low),
        "medium" => Some(ReasoningEffort::Medium),
        "high" => Some(ReasoningEffort::High),
        "max" | "xhigh" => Some(ReasoningEffort::Max),
        _ => None,
    }
}

const fn reasoning_effort_name(effort: ReasoningEffort) -> &'static str {
    match effort {
        ReasoningEffort::None => "none",
        ReasoningEffort::Minimal => "minimal",
        ReasoningEffort::Low => "low",
        ReasoningEffort::Medium => "medium",
        ReasoningEffort::High => "high",
        ReasoningEffort::Max => "max",
    }
}

/// Returns the IDs of the current resource pools that a request to a model uses.
fn resource_pool_ids(
    runtime: &RuntimeRoutingState,
    model: &RouteableModel,
    controls: &SelectedRequestControls,
) -> Vec<String> {
    let now_ms = now_millis();
    runtime
        .introspection_snapshots
        .iter()
        .filter_map(|snapshot| snapshot.account.as_ref())
        .flat_map(|account| &account.pools)
        .filter(|pool| !pool.is_expired(now_ms))
        .filter(|pool| selector_matches_controls(&pool.applies_to, model, controls))
        .map(|pool| pool.id.clone())
        .collect()
}

fn selector_matches_controls(
    selector: &ResourceSelector,
    model: &RouteableModel,
    controls: &SelectedRequestControls,
) -> bool {
    if !selector.providers.is_empty() && !selector.providers.contains(&model.provider) {
        return false;
    }
    if !selector.upstream_models.is_empty()
        && !selector.upstream_models.contains(&model.upstream_model)
    {
        return false;
    }
    if !selector.configured_models.is_empty() && !selector.configured_models.contains(&model.id) {
        return false;
    }
    if selector
        .capabilities
        .iter()
        .any(|capability| !model.has_capability(*capability))
    {
        return false;
    }
    selector.attributes.iter().all(|(key, value)| {
        if key == "reasoning_effort" {
            controls.reasoning_effort.as_ref() == Some(value)
        } else if key == "latency_class" || key == "service_tier" {
            model.attributes.get("latency_class") == Some(value)
                || controls.service_tier.as_ref() == Some(value)
                // OpenAI is sent `default` for the tier that brouter calls `standard`.
                || (value == "standard" && controls.service_tier.as_deref() == Some("default"))
        } else {
            model.attributes.get(key) == Some(value)
        }
    })
}

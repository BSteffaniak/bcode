//! Bounded, registry-discovered settled-turn observation. Applicability belongs to plugins.
use super::{
    CancellationHandle, RuntimeCommandContext, RuntimeWorkKind, RuntimeWorkSpec, RuntimeWorkStatus,
    ServerState, WorkId, finish_registered_runtime_work, process_cancel_turn_command,
    process_steering_message_command, resolve_session_plugin_application_request,
};
use bcode_plugin::{PluginInvocationScope, StreamingServiceInvocationEvent};
use bcode_plugin_sdk::settled_turn::{
    FollowUp, HostRequest, MAX_REVIEW_FINAL_RESPONSE_BYTES, MAX_REVIEW_INPUT_BYTES,
    MAX_REVIEW_INPUTS, MAX_REVIEW_NAMES, ObserverResponse, ReviewInput, ReviewRequest,
    ReviewResponse, SettledTurn, TurnReviewContext, contract,
};

/// The observer interface, `settled-turn-observer/v1`.
const INTERFACE_ID: &str = contract::INTERFACE_ID_STR;
use bcode_plugin_sdk::{ServiceBridgeRequest, ServiceBridgeResponse, ServiceCancellation};
use bcode_session_models::{ClientId, ModelTurnOutcome, SessionEvent, SessionEventKind, SessionId};
use bcode_tool::ToolInvocationServiceResolution;
use std::collections::BTreeSet;
use std::sync::atomic::Ordering;
use std::time::Duration;

/// Overall deadline for one observer review, including its optional judgement.
const REVIEW_DEADLINE: Duration = Duration::from_secs(45);
/// Bound on letting cancelled judgement provider work settle before the review gives up.
const JUDGEMENT_SETTLE_TIMEOUT: Duration = Duration::from_secs(3);

/// Normalize both canonical conversational admission representations without product policy.
#[must_use]
pub fn facts(
    trigger: &SessionEvent,
    outcome: ModelTurnOutcome,
    recovering: bool,
) -> Option<SettledTurn> {
    let (turn_id, admission) = match &trigger.kind {
        SessionEventKind::UserMessage { admission, .. } => {
            (super::execution_turn_id(trigger), admission)
        }
        SessionEventKind::SubmissionActivated {
            turn_id, admission, ..
        } => (turn_id.0.clone(), admission),
        _ => return None,
    };
    Some(SettledTurn {
        session_id: trigger.session_id,
        turn_id,
        trigger_sequence: trigger.sequence,
        outcome,
        priority: admission.priority,
        has_origin: admission.origin.is_some(),
        correlated: admission.execution.correlation.is_some(),
        continuity: if recovering {
            bcode_plugin_sdk::settled_turn::ExecutionContinuity::Recovery
        } else {
            bcode_plugin_sdk::settled_turn::ExecutionContinuity::Fresh
        },
        cancellation_requested: false,
    })
}

/// Dispatch only when the actual canonical settlement append succeeded.
/// Failure leaves observers uninvoked; normal cleanup is not user cancellation.
pub async fn dispatch_after_settlement(
    state: &ServerState,
    facts: SettledTurn,
    terminal_persisted: bool,
    parent: &WorkId,
    commands: &mut RuntimeCommandContext<'_>,
) {
    let context = state.xray.context(bcode_xray_models::XrayCorrelation {
        session_id: facts.session_id.to_string(),
        turn_id: Some(facts.turn_id.clone()),
        ..Default::default()
    });
    let context = Some(
        bcode_xray::CaptureContext::current()
            .filter(|current| {
                current.correlation().session_id == facts.session_id.to_string()
                    && current.correlation().turn_id.as_deref() == Some(facts.turn_id.as_str())
            })
            .unwrap_or(context),
    );
    crate::xray_turn::fact(
        context.as_ref(),
        "turn.settlement_append",
        if terminal_persisted {
            "persisted"
        } else {
            "not_persisted"
        },
    );
    if terminal_persisted {
        crate::xray_turn::scope(context, dispatch(state, facts, parent, commands)).await;
    }
}

/// Dispatch only facts whose terminal event was successfully persisted by the caller.
pub async fn dispatch(
    state: &ServerState,
    facts: SettledTurn,
    parent: &WorkId,
    commands: &mut RuntimeCommandContext<'_>,
) {
    let providers = state
        .plugins
        .registry()
        .service_registry()
        .providers_for(INTERFACE_ID)
        .cloned()
        .unwrap_or_default();
    for provider in providers {
        if !dispatch_one(state, &facts, parent, commands, &provider).await {
            break;
        }
    }
}

async fn dispatch_one(
    state: &ServerState,
    facts: &SettledTurn,
    parent: &WorkId,
    commands: &mut RuntimeCommandContext<'_>,
    provider: &str,
) -> bool {
    let boundary = crate::xray_turn::Boundary::new(
        bcode_xray::CaptureContext::current(),
        "turn.settled_observer",
    );
    let cancellation = ServiceCancellation::default();
    if facts.cancellation_requested {
        cancellation.cancel();
    }
    let work_id = WorkId::new(format!("observer:{}", uuid::Uuid::new_v4()));
    let Ok(ownership) = state
        .sessions
        .acquire_session_ownership(
            facts.session_id,
            bcode_session::SessionOwnershipKind::RuntimeWork,
        )
        .await
    else {
        boundary.finish("ownership_unavailable");
        return true;
    };
    let mut spec = RuntimeWorkSpec::new(
        work_id.clone(),
        RuntimeWorkKind::PluginInvocation,
        "Settled turn observer".into(),
        CancellationHandle::ServiceCall(cancellation.clone()),
    )
    .with_parent_work_id(Some(parent.clone()));
    spec.ownership = Some(ownership);
    let (_, admitted) = state.runtime_work.start(facts.session_id, spec).await;
    if !admitted {
        boundary.finish("runtime_admission_deferred");
        return true;
    }
    let persisted = state
        .sessions
        .append_runtime_work_started(
            facts.session_id,
            SessionEventKind::RuntimeWorkStarted {
                work_id: work_id.clone(),
                kind: RuntimeWorkKind::PluginInvocation,
                label: "Settled turn observer".into(),
                tool_call_id: None,
                plugin_id: Some(provider.to_owned()),
                service_interface: Some(INTERFACE_ID.into()),
                operation: Some(contract::OP_OBSERVE.as_str().into()),
                parent_work_id: Some(parent.clone()),
                started_at_ms: Some(super::current_unix_millis()),
                cancellable: true,
            },
        )
        .await;
    let Ok(event) = persisted else {
        state.runtime_work.finish(facts.session_id, &work_id).await;
        boundary.finish("runtime_registration_not_persisted");
        return true;
    };
    super::publish_session_event(state, &event).await;
    let callback = crate::xray_turn::Boundary::new(
        bcode_xray::CaptureContext::current(),
        "turn.settled_observer_callback",
    );
    let result = Box::pin(drive_observer(
        state,
        facts,
        commands,
        provider,
        &cancellation,
    ))
    .await;
    let callback_outcome = if cancellation.is_cancelled() {
        "cancellation_observed"
    } else if result.is_ok() {
        "ok"
    } else {
        "error"
    };
    callback.finish(callback_outcome);
    let status = if cancellation.is_cancelled() {
        RuntimeWorkStatus::Cancelled
    } else if result.is_ok() {
        RuntimeWorkStatus::Completed
    } else {
        RuntimeWorkStatus::Failed
    };
    // Failures carry their diagnostic; a review's bounded audit summary is kept otherwise.
    let diagnostic = result.clone().unwrap_or_else(Some);
    finish_registered_runtime_work(state, facts.session_id, work_id, status, diagnostic).await;
    boundary.finish(callback_outcome);
    !cancellation.is_cancelled()
}

/// Run one observer while servicing cancel and steering commands. Waiting follow-up input
/// preempts a review without cancelling the observer itself.
async fn drive_observer(
    state: &ServerState,
    facts: &SettledTurn,
    commands: &mut RuntimeCommandContext<'_>,
    provider: &str,
    cancellation: &ServiceCancellation,
) -> Result<Option<String>, String> {
    let preempt = ServiceCancellation::default();
    let operation = observe_with_preemption(state, provider, facts, cancellation, &preempt);
    tokio::pin!(operation);
    loop {
        if commands.queued_followups.load(Ordering::Acquire) > 0 {
            preempt.cancel();
        }
        tokio::select! {
            biased;
            Some(command) = commands.cancel_commands.recv() => {
                cancellation.cancel();
                process_cancel_turn_command(state, facts.session_id, commands.followup_commands,
                    commands.queued_followups, command).await;
            }
            result = &mut operation => break result,
            () = tokio::time::sleep(Duration::from_millis(50)) => {
                while let Ok(command) = commands.steering_commands.try_recv() {
                    process_steering_message_command(state, facts.session_id, command).await;
                }
            }
        }
    }
}

#[cfg(test)]
async fn observe(
    state: &ServerState,
    provider: &str,
    facts: &SettledTurn,
    cancellation: &ServiceCancellation,
) -> Result<Option<String>, String> {
    observe_with_preemption(
        state,
        provider,
        facts,
        cancellation,
        &ServiceCancellation::default(),
    )
    .await
}

async fn observe_with_preemption(
    state: &ServerState,
    provider: &str,
    facts: &SettledTurn,
    cancellation: &ServiceCancellation,
    preempt: &ServiceCancellation,
) -> Result<Option<String>, String> {
    let response: ObserverResponse = state
        .plugins
        .invoke_endpoint_scoped_cancellable::<contract::client::ObserveEndpoint>(
            provider,
            &contract::client::ObserveRequest {
                facts: facts.clone().into(),
            },
            PluginInvocationScope::session(facts.session_id.to_string()),
            Duration::from_secs(5),
            cancellation,
        )
        .await
        .map_err(|error| {
            bcode_model_provider_runtime::sanitize_provider_diagnostic(&format!(
                "settled observer unavailable: {error}"
            ))
        })?
        .into();
    if let ObserverResponse::Application { request } = response {
        if cancellation.is_cancelled() {
            return Err("settled observer cancelled".into());
        }
        if let Some(asked) = bcode_plugin_sdk::settled_turn::read_host_review_request(&request) {
            return Box::pin(review(
                state,
                provider,
                facts,
                asked?,
                cancellation,
                preempt,
            ))
            .await;
        }
        // Session authority comes from this host-created dispatch, never from the response.
        let result = resolve_session_plugin_application_request(
            state,
            Some(facts.session_id),
            ServiceBridgeRequest::InvokeService(request),
            cancellation,
            true,
        )
        .await?;
        if !matches!(
            result,
            bcode_plugin_sdk::ServiceBridgeResponse::Service(
                bcode_tool::ToolInvocationServiceResolution::Responded { .. }
            )
        ) {
            return Err("settled observer application unavailable".into());
        }
    }
    Ok(None)
}

/// Authorize one observer review of the dispatched turn: gather bounded context, invoke the
/// same observer's review, then apply its note and follow-up unless newer input or
/// cancellation arrived first. Policy (whether and what to follow up) stays plugin-owned.
async fn review(
    state: &ServerState,
    provider: &str,
    facts: &SettledTurn,
    asked: HostRequest,
    cancellation: &ServiceCancellation,
    preempt: &ServiceCancellation,
) -> Result<Option<String>, String> {
    let HostRequest::Review {
        session_id,
        turn_id,
        orchestration,
    } = asked;
    // Session authority comes from this host-created dispatch, never from the response.
    if session_id != facts.session_id || turn_id != facts.turn_id {
        return Err("settled review must target the dispatched turn".into());
    }
    let interrupted = || cancellation.is_cancelled() || preempt.is_cancelled();
    if interrupted() || input_waiting(state, session_id).await {
        return Ok(Some("review skipped: newer input or cancellation".into()));
    }
    let Some(mut gathered) = review_context(state, facts).await else {
        return Ok(Some("review skipped: turn context unavailable".into()));
    };
    if orchestration {
        gathered.context.orchestration =
            crate::outcome_ledger::review_summary(state, session_id).await;
    }
    if gathered.context.pending_input {
        return Ok(Some("review skipped: newer input".into()));
    }
    let request = ReviewRequest {
        facts: facts.clone(),
        context: gathered.context,
    };
    let Some(response) = Box::pin(invoke_review(
        state,
        provider,
        &request,
        cancellation,
        preempt,
    ))
    .await?
    else {
        return Ok(Some("review interrupted".into()));
    };
    if !response.is_bounded() {
        return Err("settled review response exceeds its bounds".into());
    }
    if interrupted() {
        return Ok(Some("review interrupted".into()));
    }
    if let Some(note) = response.note {
        super::session_operations::append_presentation_note(
            state,
            session_id,
            provider.to_owned(),
            note.note_id,
            note.text,
            bcode_command::CommandTextFormat::PlainText,
        )
        .await
        .map_err(|_| "settled review note was not recorded")?;
    }
    if let Some(follow_up) = response.follow_up {
        // The user acting first always wins over an automatic follow-up.
        if interrupted() || input_waiting(state, session_id).await {
            return Ok(Some(
                "follow-up dropped: newer input or cancellation".into(),
            ));
        }
        submit_follow_up(state, session_id, provider, follow_up, &gathered.trigger).await?;
    }
    Ok(response.summary)
}

async fn input_waiting(state: &ServerState, session_id: SessionId) -> bool {
    state
        .sessions
        .pending_submissions(session_id, None, 1)
        .await
        .map_or(true, |pending| !pending.is_empty())
}

/// The trigger input's routing, reused so a follow-up runs like the turn it follows.
pub struct TriggerInput {
    /// Client that submitted the input.
    pub client_id: ClientId,
    /// Execution options the input was admitted with.
    pub execution: bcode_session_models::TurnExecutionOptions,
    /// Submission that carried the input, when it was queued.
    pub submission_id: Option<bcode_session_models::SubmissionId>,
}

struct GatheredContext {
    context: TurnReviewContext,
    trigger: TriggerInput,
}

fn bounded_head(text: &str, limit: usize) -> (String, bool) {
    if text.len() <= limit {
        return (text.to_owned(), false);
    }
    (text[..text.floor_char_boundary(limit)].to_owned(), true)
}

fn bounded_tail(text: &str, limit: usize) -> (String, bool) {
    if text.len() <= limit {
        return (text.to_owned(), false);
    }
    (
        text[text.ceil_char_boundary(text.len() - limit)..].to_owned(),
        true,
    )
}

fn insert_bounded(names: &mut BTreeSet<String>, name: &str) {
    if names.len() < MAX_REVIEW_NAMES && name.len() <= 256 {
        names.insert(name.to_owned());
    }
}

/// Gather review context from the model-visible context, never by replaying full history.
async fn review_context(state: &ServerState, facts: &SettledTurn) -> Option<GatheredContext> {
    let events = state
        .sessions
        .model_context_events(facts.session_id)
        .await
        .ok()?;
    let has_parent = state
        .sessions
        .session_summary(facts.session_id)
        .await
        .ok()?
        .parent_id
        .is_some();
    summarize_context(&events, facts, has_parent)
}

fn summarize_context(
    events: &[SessionEvent],
    facts: &SettledTurn,
    has_parent: bool,
) -> Option<GatheredContext> {
    let mut inputs: Vec<ReviewInput> = Vec::new();
    let mut truncated = false;
    let mut trigger = None;
    let mut trigger_index = None;
    let mut final_parts: Vec<&str> = Vec::new();
    for event in events {
        match &event.kind {
            SessionEventKind::UserMessage {
                client_id,
                text,
                admission,
            }
            | SessionEventKind::SubmissionActivated {
                client_id,
                text,
                admission,
                ..
            } => {
                let (text, cut) = bounded_head(text, MAX_REVIEW_INPUT_BYTES);
                truncated |= cut;
                let mut skills = BTreeSet::new();
                for skill in &admission.execution.skill_contexts {
                    insert_bounded(&mut skills, &skill.skill_id.0);
                }
                inputs.push(ReviewInput {
                    sequence: event.sequence,
                    text,
                    origin: admission.origin.clone(),
                    tool_calls: 0,
                    tool_names: BTreeSet::new(),
                    skills,
                });
                if event.sequence == facts.trigger_sequence {
                    trigger_index = Some(inputs.len() - 1);
                    trigger = Some(TriggerInput {
                        client_id: *client_id,
                        execution: admission.execution.clone(),
                        submission_id: match &event.kind {
                            SessionEventKind::SubmissionActivated { submission_id, .. } => {
                                Some(submission_id.clone())
                            }
                            _ => None,
                        },
                    });
                    final_parts.clear();
                }
            }
            SessionEventKind::ToolCallRequested { tool_name, .. }
            | SessionEventKind::PositionedToolCallRequested { tool_name, .. } => {
                if let Some(input) = inputs.last_mut() {
                    input.tool_calls = input.tool_calls.saturating_add(1);
                    insert_bounded(&mut input.tool_names, tool_name);
                }
                final_parts.clear();
            }
            SessionEventKind::AssistantMessage { text }
            | SessionEventKind::AssistantResponseSegment { text, .. }
            | SessionEventKind::PositionedAssistantResponseSegment { text, .. }
                if trigger_index.is_some() && trigger_index == inputs.len().checked_sub(1) =>
            {
                final_parts.push(text);
            }
            _ => {}
        }
    }
    let trigger_index = trigger_index?;
    let pending_input = inputs.len() > trigger_index + 1;
    inputs.truncate(trigger_index + 1);
    if inputs.len() > MAX_REVIEW_INPUTS {
        inputs.drain(..inputs.len() - MAX_REVIEW_INPUTS);
        truncated = true;
    }
    let final_text = final_parts.join("\n");
    let final_response = (!final_text.trim().is_empty()).then(|| {
        let (tail, cut) = bounded_tail(&final_text, MAX_REVIEW_FINAL_RESPONSE_BYTES);
        truncated |= cut;
        tail
    });
    Some(GatheredContext {
        context: TurnReviewContext {
            inputs,
            final_response,
            has_parent,
            pending_input,
            truncated,
            orchestration: None,
        },
        trigger: trigger?,
    })
}

/// Invoke the observer's review with a bridge that offers only optional judgement.
/// `Ok(None)` means cancellation, preemption or the deadline ended the review.
async fn invoke_review(
    state: &ServerState,
    provider: &str,
    request: &ReviewRequest,
    cancellation: &ServiceCancellation,
    preempt: &ServiceCancellation,
) -> Result<Option<ReviewResponse>, String> {
    let session_id = request.facts.session_id;
    let config = state.session_config(session_id).await;
    let payload = bcode_plugin_sdk::settled_turn::review_payload(request)
        .map_err(|_| "settled review request encoding failed")?;
    let (bridge, mut calls) = super::server_plugin_bridge();
    let mut invocation = state
        .plugins
        .invoke_service_with_events_and_bridge_scoped(
            provider,
            INTERFACE_ID,
            contract::OP_REVIEW.as_str(),
            payload,
            PluginInvocationScope::session(session_id.to_string()),
            Some(bridge),
        )
        .await
        .map_err(|_| "settled review unavailable")?;
    let interrupted = || cancellation.is_cancelled() || preempt.is_cancelled();
    let deadline = tokio::time::sleep(REVIEW_DEADLINE);
    tokio::pin!(deadline);
    let mut bridge_open = true;
    loop {
        if interrupted() {
            invocation.cancel.cancel();
            return Ok(None);
        }
        tokio::select! {
            biased;
            () = &mut deadline => { invocation.cancel.cancel(); return Ok(None); }
            () = tokio::time::sleep(Duration::from_millis(50)) => {}
            call = calls.recv(), if bridge_open => {
                let Some(call) = call else {
                    bridge_open = false;
                    continue;
                };
                let Some(response) = answer_judgement_call(
                    state, &config, session_id, call.request, &call.cancellation, &mut deadline,
                    [cancellation, preempt],
                ).await else {
                    invocation.cancel.cancel();
                    return Ok(None);
                };
                let _ = call.response.send(response);
            }
            event = invocation.next_event() => {
                match event.map_err(|_| "settled review failed")? {
                    StreamingServiceInvocationEvent::Event(_) => {}
                    StreamingServiceInvocationEvent::Response(response) => {
                        drop(invocation);
                        let response = response.map_err(|_| "settled review failed")?;
                        if response.error.is_some()
                            || response.payload.len() > bcode_model::judgement::MAX_RESPONSE_BYTES
                        {
                            return Err("settled review failed".into());
                        }
                        return bcode_plugin_sdk::settled_turn::decode_review_response(
                            &response.payload,
                        )
                        .map(Some)
                        .map_err(|_| "invalid settled review response".into());
                    }
                }
            }
        }
    }
}

/// Answer one review bridge call; only optional judgement is offered. `None` means the review
/// deadline passed or the review was interrupted while judging.
///
/// The review is bound to `session_id` by the host-created dispatch, so this route alone can
/// serve [`OptionalRoute::SessionModel`](bcode_model::judgement::OptionalRoute::SessionModel)
/// with that session's own model. Interruption, the deadline or bridge-call cancellation
/// cancels in-flight judgement provider work and lets it settle briefly before returning.
pub async fn answer_judgement_call(
    state: &ServerState,
    config: &bcode_config::BcodeConfig,
    session_id: SessionId,
    request: ServiceBridgeRequest,
    cancellation: &ServiceCancellation,
    deadline: &mut std::pin::Pin<&mut tokio::time::Sleep>,
    interrupts: [&ServiceCancellation; 2],
) -> Option<Result<ServiceBridgeResponse, String>> {
    let interrupted = || interrupts.iter().any(|signal| signal.is_cancelled());
    let ServiceBridgeRequest::InvokeService(request) = request;
    if !bcode_model::judgement::is_optional_judge(
        request.route_id.as_deref(),
        &request.interface_id,
        &request.operation,
    ) {
        return Some(Err("review capability is unavailable".into()));
    }
    if cancellation.is_cancelled() {
        return Some(Ok(ServiceBridgeResponse::Service(
            ToolInvocationServiceResolution::Cancelled,
        )));
    }
    let Ok(input) = bcode_model::judgement::read_optional_judge_payload(request.payload) else {
        return Some(Ok(ServiceBridgeResponse::Service(
            ToolInvocationServiceResolution::Unsupported,
        )));
    };
    let judge_cancellation = ServiceCancellation::default();
    let session_route = input.route == bcode_model::judgement::OptionalRoute::SessionModel;
    // Erase the nested inference future type so the session runtime future stays provably Send.
    let mut judged: std::pin::Pin<
        Box<dyn std::future::Future<Output = bcode_model::judgement::OptionalResponse> + Send + '_>,
    > = if session_route {
        Box::pin(super::judgement_session_model::judge(
            state,
            config,
            session_id,
            input,
            judge_cancellation.clone(),
        ))
    } else {
        Box::pin(super::plugin_operations::judge_correlated_optional(
            state, config, input, None,
        ))
    };
    let stopped = loop {
        tokio::select! {
            biased;
            () = &mut *deadline => break None,
            result = &mut judged => {
                return Some(Ok(ServiceBridgeResponse::Service(
                    bcode_model::judgement::optional_response_payload(result)
                        .map_or(ToolInvocationServiceResolution::Unsupported, |payload| {
                            ToolInvocationServiceResolution::Responded { payload }
                        }),
                )));
            }
            () = tokio::time::sleep(Duration::from_millis(50)) => {
                if interrupted() {
                    break None;
                }
                if cancellation.is_cancelled() {
                    break Some(ToolInvocationServiceResolution::Cancelled);
                }
            }
        }
    };
    // Propagate cancellation into session-model provider work and let it settle instead of
    // dropping it. Dropping the dedicated-provider future cancels its transient work.
    judge_cancellation.cancel();
    if session_route {
        let _ = tokio::time::timeout(JUDGEMENT_SETTLE_TIMEOUT, &mut judged).await;
    }
    stopped.map(|resolution| Ok(ServiceBridgeResponse::Service(resolution)))
}

/// The accepted execution recipe of the turn `trigger` started, when it has a replayable one.
///
/// A trigger that is itself a host follow-up without a recipe repeats the settings of the turn
/// before it, and steering joined a turn another submission started, so both use the recipe of
/// the session's originating turn.
async fn inherited_descriptor(
    state: &ServerState,
    session_id: SessionId,
    trigger: &TriggerInput,
) -> Option<bcode_session_models::SubmissionExecutionDescriptor> {
    let submission_id = trigger.submission_id.clone()?;
    let record = state
        .sessions
        .submission(session_id, submission_id)
        .await
        .ok()
        .flatten()?;
    if let Some(descriptor) = record
        .effective_execution_descriptor()
        .filter(|descriptor| descriptor.version == 2)
    {
        return Some(descriptor.clone());
    }
    let steering = matches!(
        record.submission.target,
        bcode_session_models::SubmissionTarget::Steering { .. }
    );
    if !steering && !super::stalled_submissions::is_host_follow_up(&record) {
        return None;
    }
    Box::pin(super::stalled_submissions::origin(state, session_id))
        .await
        .ok()
        .flatten()
        .and_then(|origin| origin.descriptor)
}

/// Capture a recipe the way ordinary submission does when none can be inherited.
pub async fn captured_descriptor(
    state: &ServerState,
    session_id: SessionId,
    admission: &bcode_session_models::TurnAdmissionMetadata,
    runtime_context: Option<&super::ClientRuntimeContext>,
) -> Option<bcode_session_models::SubmissionExecutionDescriptor> {
    let mut selection = super::session_model_selection_with_runtime_context(
        state,
        session_id,
        runtime_context.cloned(),
    )
    .await;
    super::apply_turn_model_selection(&mut selection, &admission.execution);
    let config = super::submission_admission_config(state, runtime_context).ok()?;
    super::capture_submission_execution_descriptor(
        state,
        session_id,
        &selection,
        &config,
        &admission.execution,
        runtime_context.and_then(|context| context.config_launch.as_deref()),
    )
    .await
}

/// The execution context a follow-up to the settled turn runs with.
///
/// An account-bound session reuses the caller configuration its settled turn verified for the
/// account, so the follow-up neither depends on the triggering client still being connected
/// (it may have submitted hours earlier) nor picks up another client's route. Other sessions
/// use the triggering client's context while it is connected. A delegated child without one
/// uses the context its parent supplies to its delegated turns; other sessions run the
/// follow-up from its durable execution recipe when the actor discovers it.
pub async fn follow_up_runtime_context(
    state: &ServerState,
    session_id: SessionId,
    client_id: ClientId,
) -> Option<super::ClientRuntimeContext> {
    if let Some(context) =
        super::provider_accounts::authorized_account_runtime_context(state, session_id).await
    {
        return Some(context);
    }
    if let Some(context) = state.client_runtime_context(client_id).await {
        return Some(context);
    }
    // A delegated child without a client runs like its next delegated turn would.
    super::native_delegation::delegated_child_runtime(state, session_id).await
}

/// Admit one observer follow-up through ordinary submission, attributed to the observer.
async fn submit_follow_up(
    state: &ServerState,
    session_id: SessionId,
    provider: &str,
    follow_up: FollowUp,
    trigger: &TriggerInput,
) -> Result<(), String> {
    let origin = bcode_session_models::TurnOrigin {
        // Attribution is the dispatched observer's identity, never response-supplied.
        producer: provider.to_owned(),
        correlation_id: Some(follow_up.correlation_id),
        display_label: Some(follow_up.display_label),
    };
    let submission_id = bcode_session_models::SubmissionId(format!(
        "{}{}",
        super::stalled_submissions::FOLLOW_UP_PREFIX,
        uuid::Uuid::new_v4()
    ));
    accept_follow_up(
        state,
        session_id,
        submission_id,
        follow_up.text,
        origin,
        trigger,
        false,
    )
    .await
}

/// Admission for a follow-up attributed to `origin` that runs with the agent, tools, model and
/// interaction route of `execution`; permission mode is stamped afresh.
fn follow_up_admission(
    origin: bcode_session_models::TurnOrigin,
    execution: &bcode_session_models::TurnExecutionOptions,
) -> bcode_session_models::TurnAdmissionMetadata {
    let mut admission = bcode_session_models::TurnAdmissionMetadata {
        origin: Some(origin),
        ..bcode_session_models::TurnAdmissionMetadata::default()
    };
    // Same agent, tools and model as the turn it follows; permission mode is stamped afresh.
    admission.execution.allow_user_questions = execution.allow_user_questions;
    admission.execution.tools = execution.tools;
    admission
        .execution
        .tool_allowlist
        .clone_from(&execution.tool_allowlist);
    admission
        .execution
        .agent_profile
        .clone_from(&execution.agent_profile);
    admission
        .execution
        .provider_plugin_id
        .clone_from(&execution.provider_plugin_id);
    admission.execution.model_id.clone_from(&execution.model_id);
    admission
        .execution
        .reasoning
        .clone_from(&execution.reasoning);
    // A delegated child's follow-ups still surface their interactions in the parent's view.
    admission
        .execution
        .interaction_route
        .clone_from(&execution.interaction_route);
    admission
}

/// Start `session_id`'s runtime. The declared `Send` future breaks the inference cycle between
/// runtime creation and the runtime work that reaches this module.
fn start_runtime(
    state: &std::sync::Arc<ServerState>,
    session_id: SessionId,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = super::SessionRuntimeHandle> + Send + '_>> {
    Box::pin(super::live_submission_runtime(state, session_id))
}

/// Accept `text` as a follow-up turn of its own in `session_id`, attributed to `origin` and
/// running with the agent, tools and model of the `source` turn.
///
/// The submission identity makes acceptance idempotent: an identity that is already recorded
/// is not accepted again. `admission_locked` says the caller already holds the session's turn
/// admission lock.
pub async fn accept_follow_up(
    state: &ServerState,
    session_id: SessionId,
    submission_id: bcode_session_models::SubmissionId,
    text: String,
    origin: bcode_session_models::TurnOrigin,
    source: &TriggerInput,
    admission_locked: bool,
) -> Result<(), String> {
    Box::pin(accept_follow_up_submission(
        state,
        session_id,
        FollowUpSubmission {
            submission_id,
            text,
            admission: follow_up_admission(origin, &source.execution),
            redirected_from: None,
        },
        source,
        admission_locked,
    ))
    .await
}

/// A follow-up turn's identity, input and admission, before acceptance.
pub struct FollowUpSubmission {
    /// Idempotent submission identity.
    pub submission_id: bcode_session_models::SubmissionId,
    /// Model-visible input.
    pub text: String,
    /// Admission before preparation; permission mode is stamped afresh.
    pub admission: bcode_session_models::TurnAdmissionMetadata,
    /// Stranded steering this follow-up carries forward.
    pub redirected_from: Option<bcode_session_models::SubmissionId>,
}

/// Accept `follow_up` as a turn of its own in `session_id`, inheriting the execution recipe of
/// the `source` turn when it has one.
///
/// Idempotent by submission identity. `admission_locked` says the caller already holds the
/// session's turn admission lock.
///
/// # Errors
/// Returns a bounded reason when admission, ownership, acceptance or publication fails.
pub async fn accept_follow_up_submission(
    state: &ServerState,
    session_id: SessionId,
    follow_up: FollowUpSubmission,
    source: &TriggerInput,
    admission_locked: bool,
) -> Result<(), String> {
    let FollowUpSubmission {
        submission_id,
        text,
        mut admission,
        redirected_from,
    } = follow_up;
    super::prepare_submission_admission(state, session_id, &mut admission)
        .await
        .map_err(|_| "follow-up admission rejected")?;
    let ownership = state
        .sessions
        .acquire_session_ownership(
            session_id,
            bcode_session::SessionOwnershipKind::QueuedCommand,
        )
        .await
        .map_err(|_| "follow-up session ownership unavailable")?;
    let runtime_context = follow_up_runtime_context(state, session_id, source.client_id).await;
    let inherited = Box::pin(inherited_descriptor(state, session_id, source)).await;
    let execution_descriptor = if let Some(descriptor) = inherited {
        Some(descriptor)
    } else {
        captured_descriptor(state, session_id, &admission, runtime_context.as_ref()).await
    };
    let lock = if admission_locked {
        None
    } else {
        Some(super::turn_admission_lock(state, session_id).await)
    };
    let guard = match &lock {
        Some(lock) => Some(lock.lock().await),
        None => None,
    };
    let previous = state
        .sessions
        .submission(session_id, submission_id.clone())
        .await
        .map_err(|_| "follow-up acceptance could not be checked")?;
    if previous.is_some() {
        return Ok(());
    }
    let record = state
        .sessions
        .accept_submission(
            session_id,
            bcode_session_models::PromptSubmission {
                id: submission_id.clone(),
                client_id: source.client_id,
                text,
                admission,
                requested_placement: bcode_session_models::SubmissionPlacement::FollowUp,
                target: bcode_session_models::SubmissionTarget::OwnTurn {
                    turn_id: bcode_session_models::TurnId(format!(
                        "{session_id}-submission-{}",
                        submission_id.0
                    )),
                },
                execution_descriptor: execution_descriptor.map(Box::new),
                redirected_from,
                steering_refusal: None,
                work: None,
            },
        )
        .await
        .map_err(|_| "follow-up was not accepted")?;
    drop(guard);
    super::publish_submission_acceptance(state, session_id, &record.receipt)
        .await
        .map_err(|_| "follow-up acceptance was not published")?;
    if !matches!(
        record.status,
        bcode_session_models::SubmissionStatus::Pending
    ) {
        return Ok(());
    }
    // Durable acceptance decides execution; a live hint only avoids waiting for discovery. An
    // idle session without a runtime gets one, which discovers the pending input itself.
    let handle = state
        .session_runtimes
        .lock_for(session_id)
        .await
        .get(&session_id)
        .cloned();
    let handle = match handle {
        Some(handle) => Some(handle),
        None => match state.shared() {
            Some(shared) => Some(start_runtime(&shared, session_id).await),
            None => None,
        },
    };
    if let Some(handle) = handle
        && runtime_context.is_some()
    {
        super::wake_pending_submission(&handle, submission_id, runtime_context, ownership).await;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{INTERFACE_ID, ServiceCancellation, SettledTurn, dispatch, facts, observe};
    use bcode_plugin_sdk::settled_turn::{
        FollowUp, HostRequest, ObserverResponse, ReviewNote, ReviewRequest, ReviewResponse, bpdl,
        contract,
    };
    use bcode_session_models::{
        ClientId, ModelTurnOutcome, SessionEvent, SessionEventKind, SessionId,
        TurnAdmissionMetadata, TurnPriority,
    };
    use bmux_plugin_sdk::author::{self, Call, Declarations, Plugin};
    use std::future::Future;
    use std::{
        collections::BTreeSet,
        sync::atomic::{AtomicBool, AtomicUsize, Ordering},
        time::Duration,
    };
    const MANIFEST: &str = "id='test.observer'\nname='Observer'\nversion='0.0.1'\n[[services]]\ninterface_id='settled-turn-observer/v1'\nname='Observer'\n[runtime]\ntype='native'\nabi_version=5\nlibrary='unused.dylib'\n";
    const FAIL_MANIFEST: &str = "id='test.a-failing'\nname='Failing observer'\nversion='0.0.1'\n[[services]]\ninterface_id='settled-turn-observer/v1'\nname='Observer'\n[runtime]\ntype='native'\nabi_version=5\nlibrary='unused.dylib'\n";
    static OBSERVER_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    static FAILURES: AtomicUsize = AtomicUsize::new(0);
    #[derive(Default)]
    struct FailingObserver;
    impl Plugin for FailingObserver {
        fn declare(d: &mut Declarations<Self>) {
            d.provide::<dyn contract::v1::SettledTurnObserver>();
        }
    }
    impl contract::v1::SettledTurnObserver for FailingObserver {
        fn observe(
            &self,
            _cx: &Call,
            _facts: contract::SettledTurn,
        ) -> impl Future<Output = author::Result<contract::ObserverResponse>> + Send {
            FAILURES.fetch_add(1, Ordering::SeqCst);
            std::future::ready(Err(author::Error::service(
                "fixture_failure",
                "observer failed",
            )))
        }

        fn review(
            &self,
            _cx: &Call,
            _request: contract::ReviewRequest,
        ) -> impl Future<Output = author::Result<contract::ReviewResponse>> + Send {
            std::future::poll_fn(|_| panic!("an observe call"))
        }
    }
    static CALLS: AtomicUsize = AtomicUsize::new(0);
    static STARTED: AtomicBool = AtomicBool::new(false);
    static CANCELLED: AtomicBool = AtomicBool::new(false);
    #[derive(Default)]
    struct FakeObserver;
    impl Plugin for FakeObserver {
        fn declare(d: &mut Declarations<Self>) {
            d.provide::<dyn contract::v1::SettledTurnObserver>();
        }
    }
    impl contract::v1::SettledTurnObserver for FakeObserver {
        async fn observe(
            &self,
            cx: &Call,
            facts: contract::SettledTurn,
        ) -> author::Result<contract::ObserverResponse> {
            CALLS.fetch_add(1, Ordering::SeqCst);
            if facts.turn_id == "wait" {
                let cancelled = crate::fixture_plugin::cancelled(cx.cancellation());
                STARTED.store(true, Ordering::SeqCst);
                let settled = tokio::time::timeout(Duration::from_secs(3), cancelled).await;
                CANCELLED.store(settled.is_ok(), Ordering::SeqCst);
            }
            Ok(contract::ObserverResponse::NoAction)
        }

        fn review(
            &self,
            _cx: &Call,
            _request: contract::ReviewRequest,
        ) -> impl Future<Output = author::Result<contract::ReviewResponse>> + Send {
            std::future::poll_fn(|_| panic!("an observe call"))
        }
    }
    fn trigger() -> SessionEvent {
        SessionEvent {
            schema_version: bcode_session_models::CURRENT_SESSION_EVENT_SCHEMA_VERSION,
            session_id: SessionId::new(),
            sequence: 2,
            timestamp_ms: 0,
            provenance: None,
            kind: SessionEventKind::UserMessage {
                client_id: ClientId::new(),
                text: "private prompt".into(),
                admission: TurnAdmissionMetadata::default(),
            },
        }
    }
    #[test]
    fn normalization_preserves_outcome_and_provenance_without_content() {
        let mut trigger = trigger();
        let user = facts(&trigger, ModelTurnOutcome::Error, true).unwrap();
        assert_eq!(user.outcome, ModelTurnOutcome::Error);
        assert_eq!(
            user.continuity,
            bcode_plugin_sdk::settled_turn::ExecutionContinuity::Recovery
        );
        assert!(
            !serde_json::to_string(
                &bcode_plugin_sdk::settled_turn::contract::SettledTurn::from(user)
            )
            .unwrap()
            .contains("private prompt")
        );
        let turn_id = bcode_session_models::TurnId("activated".into());
        trigger.kind = SessionEventKind::SubmissionActivated {
            submission_id: bcode_session_models::SubmissionId::for_queued_turn(&turn_id),
            turn_id,
            client_id: ClientId::new(),
            text: "private prompt".into(),
            admission: TurnAdmissionMetadata::default(),
        };
        let activated = facts(&trigger, ModelTurnOutcome::Completed, false).unwrap();
        assert_eq!(activated.turn_id, "activated");
        assert_eq!(activated.priority, TurnPriority::Interactive);
    }
    async fn dispatch_fixture(state: &crate::ServerState, facts: SettledTurn, persisted: bool) {
        let (_followup, followups) = tokio::sync::mpsc::channel(1);
        let mut followups = crate::FollowupQueue::new(followups);
        let (_steering, mut steering) = tokio::sync::mpsc::channel(1);
        let (_cancel, mut cancels) = tokio::sync::mpsc::channel(1);
        let queued = crate::activity_changes::ActivityCounter::new(0);
        let current = std::sync::Arc::new(tokio::sync::Mutex::new(None));
        let mut commands = crate::RuntimeCommandContext::new(
            &mut followups,
            &mut steering,
            &mut cancels,
            &queued,
            current,
        );
        super::dispatch_after_settlement(
            state,
            facts,
            persisted,
            &bcode_session_models::WorkId::new("parent"),
            &mut commands,
        )
        .await;
    }

    #[tokio::test]
    async fn failed_actual_terminal_persistence_gates_dispatch_and_observer_failure_is_isolated() {
        let guard = OBSERVER_TEST_LOCK.lock().await;
        let sessions = bcode_session::SessionManager::default();
        let session = sessions
            .create_session(None, std::env::temp_dir())
            .await
            .unwrap();
        let mut state = crate::tests::test_server_state(sessions);
        state.plugins = crate::tests::load_test_plugins(
            &bcode_plugin::PluginSelection {
                mode: bcode_plugin::PluginSelectionMode::Explicit,
                enabled: BTreeSet::from(["test.a-failing".into(), "test.observer".into()]),
                disabled: BTreeSet::new(),
            },
            &[
                bcode_plugin::StaticBundledPlugin::from_definition(FAIL_MANIFEST, || {
                    fixture_definition!(
                        FailingObserver,
                        FAIL_MANIFEST,
                        [(contract::SERVICE_DESCRIPTOR, bpdl::SERVICE_PACKAGES)]
                    )
                }),
                bcode_plugin::StaticBundledPlugin::from_definition(MANIFEST, || {
                    fixture_definition!(
                        FakeObserver,
                        MANIFEST,
                        [(contract::SERVICE_DESCRIPTOR, bpdl::SERVICE_PACKAGES)]
                    )
                }),
            ],
        )
        .unwrap();
        let missing = trigger();
        let persisted = crate::append_model_turn_finished_event(
            &state,
            missing.session_id,
            "missing".into(),
            ModelTurnOutcome::Completed,
            None,
        )
        .await;
        assert!(
            !persisted,
            "actual canonical append must reject an unavailable session"
        );
        let failed_before = FAILURES.load(Ordering::SeqCst);
        dispatch_fixture(
            &state,
            facts(&missing, ModelTurnOutcome::Completed, false).unwrap(),
            persisted,
        )
        .await;
        assert_eq!(FAILURES.load(Ordering::SeqCst), failed_before);
        let mut existing = trigger();
        existing.session_id = session.id;
        let persisted = crate::append_model_turn_finished_event(
            &state,
            session.id,
            "completed".into(),
            ModelTurnOutcome::Completed,
            None,
        )
        .await;
        assert!(persisted);
        let mut observation = facts(&existing, ModelTurnOutcome::Completed, false).unwrap();
        observation.turn_id = "isolation".into();
        dispatch_fixture(&state, observation, persisted).await;
        assert_eq!(FAILURES.load(Ordering::SeqCst), failed_before + 1);
        let history = state
            .sessions
            .session_history_around(
                session.id,
                bcode_session_models::SessionHistoryAroundQuery {
                    sequence: 1,
                    before: 0,
                    after: 40,
                },
            )
            .await
            .unwrap();
        let statuses = history
            .events
            .iter()
            .filter_map(|event| match &event.kind {
                SessionEventKind::RuntimeWorkFinished { status, .. } => Some(*status),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert!(statuses.contains(&bcode_session_models::RuntimeWorkStatus::Failed));
        assert!(
            statuses.contains(&bcode_session_models::RuntimeWorkStatus::Completed),
            "later observer must run despite earlier failure"
        );
        drop(state);
        drop(guard);
    }

    async fn assert_missing_ownership_does_not_invoke(
        state: &crate::ServerState,
        facts: SettledTurn,
    ) {
        let (_followup, followups) = tokio::sync::mpsc::channel(1);
        let mut followups = crate::FollowupQueue::new(followups);
        let (_steering, mut steering) = tokio::sync::mpsc::channel(1);
        let (_cancel, mut cancels) = tokio::sync::mpsc::channel(1);
        let queued = crate::activity_changes::ActivityCounter::new(0);
        let current = std::sync::Arc::new(tokio::sync::Mutex::new(None));
        let mut commands = crate::RuntimeCommandContext::new(
            &mut followups,
            &mut steering,
            &mut cancels,
            &queued,
            current,
        );
        let before = CALLS.load(Ordering::SeqCst);
        Box::pin(dispatch(
            state,
            facts,
            &bcode_session_models::WorkId::new("parent"),
            &mut commands,
        ))
        .await;
        assert_eq!(
            CALLS.load(Ordering::SeqCst),
            before,
            "no observer may execute without canonical session ownership"
        );
    }

    #[tokio::test]
    async fn registry_observer_is_tool_free_and_receives_cancellation() {
        let guard = OBSERVER_TEST_LOCK.lock().await;
        let mut state = crate::tests::test_server_state(bcode_session::SessionManager::default());
        state.plugins = crate::tests::load_test_plugins(
            &bcode_plugin::PluginSelection {
                mode: bcode_plugin::PluginSelectionMode::Explicit,
                enabled: BTreeSet::from(["test.observer".into()]),
                disabled: BTreeSet::new(),
            },
            &[bcode_plugin::StaticBundledPlugin::from_definition(
                MANIFEST,
                || {
                    fixture_definition!(
                        FakeObserver,
                        MANIFEST,
                        [(contract::SERVICE_DESCRIPTOR, bpdl::SERVICE_PACKAGES)]
                    )
                },
            )],
        )
        .unwrap();
        assert!(
            state
                .plugins
                .registry()
                .service_registry()
                .providers_for(INTERFACE_ID)
                .unwrap()
                .contains("test.observer")
        );
        let mut facts = facts(&trigger(), ModelTurnOutcome::Completed, false).unwrap();
        Box::pin(assert_missing_ownership_does_not_invoke(
            &state,
            facts.clone(),
        ))
        .await;
        let cancellation = ServiceCancellation::default();
        observe(&state, "test.observer", &facts, &cancellation)
            .await
            .unwrap();
        facts.turn_id = "wait".into();
        let cancel = async {
            tokio::time::timeout(Duration::from_secs(3), async {
                while !STARTED.load(Ordering::SeqCst) {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .unwrap();
            cancellation.cancel();
        };
        let (result, ()) = tokio::join!(
            observe(&state, "test.observer", &facts, &cancellation),
            cancel
        );
        assert!(result.is_err());
        tokio::time::timeout(Duration::from_secs(3), async {
            while !CANCELLED.load(Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        drop(state);
        drop(guard);
    }
    const REVIEW_MANIFEST: &str = "id='test.reviewer'\nname='Reviewer'\nversion='0.0.1'\n[[services]]\ninterface_id='settled-turn-observer/v1'\nname='Reviewer'\n[runtime]\ntype='native'\nabi_version=5\nlibrary='unused.dylib'\n";
    static REVIEWS: AtomicUsize = AtomicUsize::new(0);
    /// Asks for review of every turn and follows up with a summary of the context it was given.
    #[derive(Default)]
    struct FakeReviewer;
    impl Plugin for FakeReviewer {
        fn declare(d: &mut Declarations<Self>) {
            d.provide::<dyn contract::v1::SettledTurnObserver>();
        }
    }
    impl contract::v1::SettledTurnObserver for FakeReviewer {
        fn observe(
            &self,
            _cx: &Call,
            facts: contract::SettledTurn,
        ) -> impl Future<Output = author::Result<contract::ObserverResponse>> + Send {
            let target = if facts.turn_id == "foreign" {
                "another-turn".to_owned()
            } else {
                facts.turn_id
            };
            std::future::ready(Ok(ObserverResponse::Application {
                request: bcode_plugin_sdk::settled_turn::host_review_request(
                    "review".into(),
                    "review".into(),
                    HostRequest::Review {
                        session_id: facts.session_id.into(),
                        turn_id: target,
                        orchestration: false,
                    },
                ),
            }
            .into()))
        }

        fn review(
            &self,
            _cx: &Call,
            review: contract::ReviewRequest,
        ) -> impl Future<Output = author::Result<contract::ReviewResponse>> + Send {
            REVIEWS.fetch_add(1, Ordering::SeqCst);
            let review = ReviewRequest::from(review);
            let trigger = review.context.inputs.last().unwrap();
            let text = format!(
                "inputs={} tools={} names={:?} final={}",
                review.context.inputs.len(),
                trigger.tool_calls,
                trigger.tool_names,
                review.context.final_response.unwrap_or_default()
            );
            std::future::ready(Ok(ReviewResponse {
                summary: Some("reviewed".into()),
                note: Some(ReviewNote {
                    note_id: "review-note".into(),
                    text: "reviewer decided".into(),
                }),
                follow_up: Some(FollowUp {
                    text,
                    correlation_id: "review:1".into(),
                    display_label: "Reviewer".into(),
                }),
            }
            .into()))
        }
    }

    fn reviewer_state(sessions: bcode_session::SessionManager) -> crate::ServerState {
        let mut state = crate::tests::test_server_state(sessions);
        state.plugins = crate::tests::load_test_plugins(
            &bcode_plugin::PluginSelection {
                mode: bcode_plugin::PluginSelectionMode::Explicit,
                enabled: BTreeSet::from(["test.reviewer".into()]),
                disabled: BTreeSet::new(),
            },
            &[bcode_plugin::StaticBundledPlugin::from_definition(
                REVIEW_MANIFEST,
                || {
                    fixture_definition!(
                        FakeReviewer,
                        REVIEW_MANIFEST,
                        [(contract::SERVICE_DESCRIPTOR, bpdl::SERVICE_PACKAGES)]
                    )
                },
            )],
        )
        .unwrap();
        state
    }

    /// Settle one activated turn with a tool call and a final answer; returns its facts.
    async fn settled_turn(state: &crate::ServerState, session_id: SessionId) -> SettledTurn {
        use bcode_session_models::{
            PromptSubmission, SubmissionId, SubmissionPlacement, SubmissionTarget, TurnId,
            TurnOutputPosition,
        };
        let turn_id = TurnId("reviewed".into());
        let submission_id = SubmissionId::for_queued_turn(&turn_id);
        state
            .sessions
            .accept_submission(
                session_id,
                PromptSubmission {
                    id: submission_id.clone(),
                    client_id: ClientId::new(),
                    text: "Coordinate every lane".into(),
                    admission: TurnAdmissionMetadata::default(),
                    requested_placement: SubmissionPlacement::FollowUp,
                    target: SubmissionTarget::OwnTurn {
                        turn_id: turn_id.clone(),
                    },
                    execution_descriptor: None,
                    redirected_from: None,
                    steering_refusal: None,
                    work: None,
                },
            )
            .await
            .unwrap();
        state
            .sessions
            .activate_submission(session_id, submission_id)
            .await
            .unwrap();
        for kind in [
            SessionEventKind::PositionedAssistantResponseSegment {
                turn_id: turn_id.0.clone(),
                output_position: TurnOutputPosition::new(0),
                segment_id: "plan".into(),
                segment_order: 0,
                text: "Delegating.".into(),
            },
            SessionEventKind::PositionedToolCallRequested {
                turn_id: turn_id.0.clone(),
                output_position: TurnOutputPosition::new(1),
                tool_call_id: "call-1".into(),
                producer_plugin_id: None,
                tool_name: "harness.delegate".into(),
                arguments_json: "{}".into(),
                working_directory: None,
            },
            SessionEventKind::PositionedAssistantResponseSegment {
                turn_id: turn_id.0.clone(),
                output_position: TurnOutputPosition::new(2),
                segment_id: "final".into(),
                segment_order: 1,
                text: "Remaining: lane two".into(),
            },
        ] {
            state.sessions.append_event(session_id, kind).await.unwrap();
        }
        let history = state
            .sessions
            .session_history_around(
                session_id,
                bcode_session_models::SessionHistoryAroundQuery {
                    sequence: 1,
                    before: 0,
                    after: 40,
                },
            )
            .await
            .unwrap();
        let trigger = history
            .events
            .iter()
            .find(|event| matches!(event.kind, SessionEventKind::SubmissionActivated { .. }))
            .unwrap();
        facts(trigger, ModelTurnOutcome::Completed, false).unwrap()
    }

    async fn pending_follow_ups(
        state: &crate::ServerState,
        session_id: SessionId,
    ) -> Vec<bcode_session_models::SubmissionRecord> {
        state
            .sessions
            .pending_submissions(session_id, None, 8)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn review_admits_an_attributed_follow_up_with_bounded_context_and_a_note() {
        let guard = OBSERVER_TEST_LOCK.lock().await;
        let sessions = bcode_session::SessionManager::default();
        let session = sessions
            .create_session(None, std::env::temp_dir())
            .await
            .unwrap();
        let state = reviewer_state(sessions);
        let facts = settled_turn(&state, session.id).await;
        let reviews = REVIEWS.load(Ordering::SeqCst);
        let summary = observe(
            &state,
            "test.reviewer",
            &facts,
            &ServiceCancellation::default(),
        )
        .await
        .unwrap();
        assert_eq!(summary.as_deref(), Some("reviewed"));
        assert_eq!(REVIEWS.load(Ordering::SeqCst), reviews + 1);
        let pending = pending_follow_ups(&state, session.id).await;
        assert_eq!(pending.len(), 1, "one follow-up is accepted");
        let submission = &pending[0].submission;
        assert_eq!(
            submission.text,
            "inputs=1 tools=1 names={\"harness.delegate\"} final=Remaining: lane two"
        );
        let origin = submission.admission.origin.as_ref().unwrap();
        assert_eq!(origin.producer, "test.reviewer", "host-attributed producer");
        assert_eq!(origin.correlation_id.as_deref(), Some("review:1"));
        assert_eq!(origin.display_label.as_deref(), Some("Reviewer"));
        let history = state
            .sessions
            .session_history_around(
                session.id,
                bcode_session_models::SessionHistoryAroundQuery {
                    sequence: 1,
                    before: 0,
                    after: 40,
                },
            )
            .await
            .unwrap();
        assert!(history.events.iter().any(|event| matches!(&event.kind,
            SessionEventKind::PluginStatusNote { plugin_id, text, .. }
                if plugin_id == "test.reviewer" && text == "reviewer decided")));

        // Waiting input preempts any further review or follow-up.
        let reviews = REVIEWS.load(Ordering::SeqCst);
        let summary = observe(
            &state,
            "test.reviewer",
            &facts,
            &ServiceCancellation::default(),
        )
        .await
        .unwrap();
        assert!(summary.unwrap().contains("newer input"));
        assert_eq!(REVIEWS.load(Ordering::SeqCst), reviews);
        assert_eq!(pending_follow_ups(&state, session.id).await.len(), 1);
        drop(state);
        drop(guard);
    }

    #[tokio::test]
    async fn review_rejects_other_turns_and_preemption_drops_the_follow_up() {
        let guard = OBSERVER_TEST_LOCK.lock().await;
        let sessions = bcode_session::SessionManager::default();
        let session = sessions
            .create_session(None, std::env::temp_dir())
            .await
            .unwrap();
        let state = reviewer_state(sessions);
        let mut facts = settled_turn(&state, session.id).await;
        let reviewed = facts.clone();
        facts.turn_id = "foreign".into();
        assert!(
            observe(
                &state,
                "test.reviewer",
                &facts,
                &ServiceCancellation::default()
            )
            .await
            .is_err()
        );
        let preempt = ServiceCancellation::default();
        preempt.cancel();
        let summary = super::observe_with_preemption(
            &state,
            "test.reviewer",
            &reviewed,
            &ServiceCancellation::default(),
            &preempt,
        )
        .await
        .unwrap();
        assert!(summary.unwrap().contains("newer input or cancellation"));
        assert_eq!(pending_follow_ups(&state, session.id).await.len(), 0);
        drop(state);
        drop(guard);
    }

    #[test]
    fn review_context_keeps_the_final_response_after_the_last_tool_call_and_flags_later_input() {
        let session_id = SessionId::new();
        let event = |sequence, kind| SessionEvent {
            schema_version: bcode_session_models::CURRENT_SESSION_EVENT_SCHEMA_VERSION,
            session_id,
            sequence,
            timestamp_ms: 0,
            provenance: None,
            kind,
        };
        let user = |text: &str| SessionEventKind::UserMessage {
            client_id: ClientId::new(),
            text: text.into(),
            admission: TurnAdmissionMetadata::default(),
        };
        let tool = |name: &str| SessionEventKind::ToolCallRequested {
            tool_call_id: name.into(),
            producer_plugin_id: None,
            tool_name: name.into(),
            arguments_json: "{}".into(),
            working_directory: None,
        };
        let say = |text: &str| SessionEventKind::AssistantMessage { text: text.into() };
        let long = "é".repeat(super::MAX_REVIEW_INPUT_BYTES);
        let events = vec![
            event(1, user("earlier objective")),
            event(2, tool("filesystem.read")),
            event(3, user(&long)),
            event(4, say("working")),
            event(5, tool("harness.delegate")),
            event(6, tool("harness.delegate")),
            event(7, say("final part one")),
            event(8, say("final part two")),
        ];
        let mut trigger = events[2].clone();
        trigger.sequence = 3;
        let facts = facts(&trigger, ModelTurnOutcome::Completed, false).unwrap();
        let gathered = super::summarize_context(&events, &facts, true).unwrap();
        let context = gathered.context;
        assert_eq!(context.inputs.len(), 2);
        assert_eq!(context.inputs[0].tool_calls, 1);
        assert_eq!(context.inputs[1].tool_calls, 2);
        assert_eq!(
            context.inputs[1].tool_names,
            BTreeSet::from(["harness.delegate".to_owned()])
        );
        assert!(context.inputs[1].text.len() <= super::MAX_REVIEW_INPUT_BYTES);
        assert!(context.truncated);
        assert_eq!(
            context.final_response.as_deref(),
            Some("final part one\nfinal part two")
        );
        assert!(context.has_parent);
        assert!(!context.pending_input);
        let mut later = events;
        later.push(event(9, user("why did you stop?")));
        let gathered = super::summarize_context(&later, &facts, false).unwrap();
        assert!(gathered.context.pending_input);
        assert_eq!(gathered.context.inputs.len(), 2);
    }

    #[tokio::test]
    async fn observer_application_cannot_target_another_session_or_impersonate_command() {
        let state = crate::tests::test_server_state(bcode_session::SessionManager::default());
        let authorized = SessionId::new();
        let other = SessionId::new();
        let request = |session_id| {
            bcode_plugin_sdk::ServiceBridgeRequest::InvokeService(
                bcode_tool::ToolInvocationServiceRequest {
                    invocation_id: "observer".into(),
                    request_id: "request".into(),
                    route_id: None,
                    interface_id: bcode_plugin_sdk::milestones::contract::INTERFACE_ID_STR.into(),
                    operation: bcode_plugin_sdk::milestones::contract::OP_EVALUATE_SETTLED
                        .as_str()
                        .into(),
                    payload: serde_json::json!({"request": {"session_id": session_id}}),
                },
            )
        };
        let cancellation = ServiceCancellation::default();
        assert!(
            crate::resolve_session_plugin_application_request(
                &state,
                Some(authorized),
                request(other),
                &cancellation,
                true
            )
            .await
            .is_err()
        );
        assert!(
            crate::resolve_command_plugin_bridge_request(
                &state,
                Some(authorized),
                request(authorized),
                &cancellation
            )
            .await
            .is_err()
        );
        drop(state);
    }
}

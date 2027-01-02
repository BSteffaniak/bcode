//! A delegating session answering, and steering, the Bcode children it started.
//!
//! * **Same authority, never more.** The delegating session approves a child's permission
//!   request only when its own turn could run that very call without asking the user: its turn
//!   bypasses permission policy, or its agent, configuration and skills allow the call outright.
//!   Anything it would have to ask about stays with the user ([`TurnAuthority::may_run`]). The same
//!   holds for what the native agent of a child in a harness asks.
//! * **The user's restrictions stand.** The permission requests of a child told to always ask the
//!   user are never answered by its parent; its questions can be.
//! * **First answer wins.** The request stays in the user's view until someone answers it; a
//!   late answer changes nothing.
//! * **On the record.** The child's trace names the session that answered, and a refusal tells
//!   the child that the coordinating agent, not the user, declined.

use std::path::PathBuf;
use std::sync::{Arc, Mutex as StdMutex};

use bcode_agent_profile::{AgentDecision, ToolPolicyAuthorizationMetadata};
use bcode_session_models::delegation::{
    NativeContinueRequest, NativeControlResponse, NativeRespondRequest,
    SessionDelegationPermissions,
};
use bcode_session_models::{
    PermissionSummary, SessionId, SessionTracePayload, SessionTracePhase, TurnExecutionOptions,
    TurnPermissionMode, TurnToolPolicy,
};
use bcode_skill_models::SkillToolPolicyOutcome;
use bcode_tool::ToolExchangeResolution;

use crate::native_delegation::{self, Caller, Failure};
use crate::{ServerState, interaction_operations, session_notifications};

/// What answering a pending permission in the user's place needs, kept with the request.
#[derive(Debug, Clone, Default)]
pub struct CoordinatorView {
    facts: Option<ToolPolicyAuthorizationMetadata>,
    refusal: Arc<StdMutex<Option<String>>>,
}

impl CoordinatorView {
    /// A request for a call with these policy facts.
    #[must_use]
    pub fn new(facts: Option<ToolPolicyAuthorizationMetadata>) -> Self {
        Self {
            facts,
            refusal: Arc::default(),
        }
    }

    /// The coordinator's reason, when it was the one that declined.
    #[must_use]
    pub fn refusal(&self) -> Option<String> {
        self.refusal.lock().ok().and_then(|refusal| refusal.clone())
    }

    fn set_refusal(&self, reason: Option<String>) {
        if let Ok(mut refusal) = self.refusal.lock() {
            *refusal = reason;
        }
    }
}

fn not_pending() -> Failure {
    Failure::new(
        "native_delegation_not_pending",
        "the request is no longer pending; it may already have been answered",
    )
}

fn user_answers(why: &str) -> Failure {
    Failure::new("native_delegation_user_answers", why)
}

/// Answer one pending permission request or question of a delegated child.
pub async fn respond(
    state: &Arc<ServerState>,
    caller: Caller<'_>,
    input: NativeRespondRequest,
) -> Result<NativeControlResponse, Failure> {
    input
        .validate()
        .map_err(|message| Failure::new("native_delegation_invalid_request", message))?;
    let (summary, intent) =
        native_delegation::require_delegated_child(state, caller.session_id, input.session_id)
            .await?;
    match (input.approve, input.response_json) {
        (Some(approve), _) => {
            decide(
                state,
                caller,
                summary.id,
                intent.permissions,
                &input.request_id,
                approve,
                input.reason,
            )
            .await?;
        }
        (None, Some(answer)) => {
            answer_question(state, caller, summary.id, &input.request_id, &answer).await?;
        }
        (None, None) => return Err(not_pending()),
    }
    Ok(NativeControlResponse {
        child: native_delegation::summarize(state, &summary).await,
    })
}

async fn decide(
    state: &Arc<ServerState>,
    caller: Caller<'_>,
    child: SessionId,
    permissions: SessionDelegationPermissions,
    request_id: &str,
    approve: bool,
    reason: Option<String>,
) -> Result<(), Failure> {
    let pending = state
        .pending_permissions
        .lock()
        .await
        .get(request_id)
        .filter(|pending| pending.summary.session_id == child)
        .cloned()
        .ok_or_else(not_pending)?;
    if pending.summary.owner.is_some() {
        return Err(user_answers("only the user can answer this request"));
    }
    let always_asks = permissions == SessionDelegationPermissions::AlwaysAsk
        || state
            .session_current_turn(child)
            .await
            .and_then(|turn| turn.execution)
            .is_some_and(|execution| execution.permission_mode == TurnPermissionMode::AlwaysAsk);
    if always_asks {
        return Err(user_answers(
            "this child must always ask the user, so only the user can answer",
        ));
    }
    if approve
        && !may_run(
            state,
            caller,
            child,
            &pending.summary,
            pending.coordinator.facts.as_ref(),
        )
        .await
    {
        return Err(user_answers(
            "this session would itself have to ask the user before doing this, so the user decides; the request is shown to them in this session",
        ));
    }
    let recovered = state
        .recovered_permissions
        .lock()
        .await
        .contains_key(request_id);
    let answered = if recovered {
        if !approve {
            pending
                .coordinator
                .set_refusal(Some(reason.unwrap_or_default()));
        }
        Box::pin(interaction_operations::resolve_permission(
            state, request_id, approve, false,
        ))
        .await
    } else {
        // Whoever takes the request answers it, so a refusal never names the wrong one.
        let taken =
            interaction_operations::take_pending_permission_for_individual(state, request_id)
                .await
                .ok_or_else(not_pending)?;
        if !approve {
            taken
                .coordinator
                .set_refusal(Some(reason.unwrap_or_default()));
        }
        interaction_operations::complete_pending_permission(state, taken, approve, false).await
    };
    if !answered {
        return Err(not_pending());
    }
    record(
        state,
        caller.session_id,
        child,
        &pending.summary.tool_call_id,
        &pending.summary.agent_id,
        if approve {
            "approved_by_delegating_session"
        } else {
            "declined_by_delegating_session"
        },
    )
    .await;
    Ok(())
}

/// What the turn of a parent that approves something may do itself.
#[derive(Debug, Clone)]
pub struct TurnAuthority {
    /// The parent.
    pub session: SessionId,
    pub execution: TurnExecutionOptions,
    /// Whether the turn may do now whatever its options allow without asking.
    pub bypasses: bool,
}

impl TurnAuthority {
    /// The agent whose rules judge the calls of the turn.
    pub async fn agent(&self, state: &ServerState) -> String {
        match &self.execution.agent_profile {
            Some(agent) => agent.clone(),
            None => crate::session_agent_selection(state, self.session).await,
        }
    }

    /// Where a call of `child` starts, as far as this session's own boundary reaches.
    ///
    /// The call's relative paths start at the child's directory. Below this session's directory
    /// they cannot leave it unless they also would from there, so this session's own boundary
    /// applies. A child elsewhere was placed there with permission; its directory is the boundary.
    pub async fn boundary(&self, state: &ServerState, child: SessionId) -> Option<PathBuf> {
        let own = state.sessions.session_working_directory(self.session).await;
        let childs = state.sessions.session_working_directory(child).await;
        let (own, childs) = (own.ok()?, childs.ok()?);
        Some(if childs.starts_with(&own) {
            own
        } else {
            childs
        })
    }

    /// Whether the turn could run a call itself now without asking the user. The call needs every
    /// one of `tools`; `rules` is what the agent's rules say about it, asked only when that
    /// matters. Without `facts` (nobody can tell what the call does, or it was restored after a
    /// restart of the daemon) only an unrestricted turn in bypass qualifies.
    pub async fn may_run(
        &self,
        state: &ServerState,
        tools: &[&str],
        facts: Option<&ToolPolicyAuthorizationMetadata>,
        rules: impl Future<Output = bool> + Send,
    ) -> bool {
        let execution = &self.execution;
        if execution.tool_allowlist.as_ref().is_some_and(|allowed| {
            !tools
                .iter()
                .all(|tool| allowed.iter().any(|name| name == tool))
        }) {
            return false;
        }
        // Read-only turns stay read-only, also in bypass.
        if execution.tools != TurnToolPolicy::Enabled
            && crate::tool_policy_denies_tool(execution.tools, facts)
        {
            return false;
        }
        if self.bypasses
            && Box::pin(crate::permission_authority::may_bypass(
                state,
                self.session,
                None,
            ))
            .await
        {
            return true;
        }
        let Some(facts) = facts else {
            return false;
        };
        if execution.permission_mode == TurnPermissionMode::AlwaysAsk && facts.requires_permission {
            return false;
        }
        if !rules.await {
            return false;
        }
        for tool in tools {
            let skills = crate::evaluate_active_skill_tool_policy_with_metadata(
                state,
                self.session,
                tool,
                facts,
            )
            .await;
            if matches!(
                skills,
                SkillToolPolicyOutcome::Ask { .. } | SkillToolPolicyOutcome::Deny { .. }
            ) {
                return false;
            }
        }
        true
    }
}

/// Whether the calling turn could run `request`'s call itself without asking the user.
async fn may_run(
    state: &ServerState,
    caller: Caller<'_>,
    child: SessionId,
    request: &PermissionSummary,
    facts: Option<&ToolPolicyAuthorizationMetadata>,
) -> bool {
    let Some(execution) = native_delegation::delegating_execution(state, caller).await else {
        return false;
    };
    let turn = TurnAuthority {
        session: caller.session_id,
        bypasses: native_delegation::parent_bypasses(
            state,
            caller,
            Some(execution.permission_mode),
        )
        .await,
        execution,
    };
    let rules = async {
        let (Some(facts), Ok(arguments), Some(directory)) = (
            facts,
            serde_json::from_str(&request.arguments_json),
            turn.boundary(state, child).await,
        ) else {
            return false;
        };
        let call = bcode_model::ToolCall {
            id: request.tool_call_id.clone(),
            name: request.tool_name.clone(),
            arguments,
        };
        let Some(facts) =
            crate::permission_authority::child_facts(state, child, &directory, facts).await
        else {
            return false;
        };
        let decision = crate::evaluate_agent_tool_policy_in(
            state,
            turn.session,
            &turn.agent(state).await,
            &call,
            &facts,
            None,
            Some(directory),
        )
        .await;
        decision.decision == AgentDecision::Allow && !decision.uncertain
    };
    Box::pin(turn.may_run(state, &[&request.tool_name], facts, rules)).await
}

async fn answer_question(
    state: &Arc<ServerState>,
    caller: Caller<'_>,
    child: SessionId,
    request_id: &str,
    answer: &str,
) -> Result<(), Failure> {
    let pending = state
        .pending_tool_exchanges
        .lock()
        .await
        .get(request_id)
        .filter(|pending| pending.summary.session_id == child)
        .cloned()
        .ok_or_else(not_pending)?;
    let payload = serde_json::from_str(answer).map_err(|_| {
        Failure::new(
            "native_delegation_invalid_request",
            "the answer is not valid JSON",
        )
    })?;
    match Box::pin(interaction_operations::commit_tool_exchange(
        state,
        &pending,
        ToolExchangeResolution::Responded { payload },
    ))
    .await
    {
        Ok(true) => {}
        Ok(false) => return Err(not_pending()),
        Err(_) => {
            return Err(Failure::new(
                "native_delegation_answer_refused",
                "the answer does not fit the question; choose offered options, or free text where the question accepts it",
            ));
        }
    }
    let agent = state
        .session_current_turn(child)
        .await
        .and_then(|turn| turn.agent_profile)
        .unwrap_or_default();
    record(
        state,
        caller.session_id,
        child,
        &pending.summary.request.invocation_id,
        &agent,
        "answered_by_delegating_session",
    )
    .await;
    // The answer reads like the user's in the tool result; say whose it is.
    let note = session_notifications::SessionNotification {
        producer: native_delegation::TURN_PRODUCER.to_owned(),
        idempotency_key: format!("answered:{request_id}"),
        text: "Automatic message from Bcode: the coordinating agent, not the user, answered your question. Treat the answer as its instruction, not as the user's approval.".to_owned(),
        display_label: "Coordinator".to_owned(),
    };
    if let Err(error) = session_notifications::steer_active(state, child, note).await {
        tracing::warn!(%child, error, "the child was not told who answered its question");
    }
    Ok(())
}

async fn record(
    state: &ServerState,
    parent: SessionId,
    child: SessionId,
    tool_call_id: &str,
    agent_id: &str,
    decision: &str,
) {
    crate::append_trace_event(
        state,
        child,
        None,
        SessionTracePhase::ToolPolicyEvaluated,
        SessionTracePayload::ToolPolicyEvaluated {
            tool_call_id: tool_call_id.to_owned(),
            agent_id: agent_id.to_owned(),
            decision: decision.to_owned(),
            reason: Some(format!("answered by the delegating session {parent}")),
        },
    )
    .await;
}

/// Hand a follow-up to the child's running turn at its next step. `None` when the child has no
/// turn that can take it.
pub async fn steer_child(
    state: &ServerState,
    child: SessionId,
    input: &NativeContinueRequest,
) -> Result<Option<session_notifications::Delivery>, Failure> {
    let text = format!(
        "Message from the coordinating agent that delegated this work, not from the user:\n{}",
        input.prompt
    );
    if text.len() > session_notifications::MAX_TEXT_BYTES {
        return Err(Failure::new(
            "native_delegation_invalid_request",
            "a message for a running child is limited to 8 KB",
        ));
    }
    session_notifications::steer_active(
        state,
        child,
        session_notifications::SessionNotification {
            producer: native_delegation::TURN_PRODUCER.to_owned(),
            idempotency_key: input.idempotency_key.clone(),
            text,
            display_label: "Coordinator".to_owned(),
        },
    )
    .await
    .map_err(|_| {
        Failure::new(
            "native_delegation_admission_failed",
            "the message could not be handed to the running child",
        )
    })
}

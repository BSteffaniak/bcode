//! A child must satisfy every delegating session, including the turn that chose its profile.

use super::{
    AgentDecision, EvaluateToolCallRequest, EvaluateToolCallResponse, ServerState, SessionId,
    SkillToolPolicyOutcome, ToolPolicyAuthorizationMetadata, TurnExecutionOptions,
    delegated_prompts::TurnAuthority,
};
use bcode_session_models::{SubmissionId, SubmissionTarget, TurnId, TurnPermissionMode};
use std::collections::BTreeSet;

fn denied(reason: &str) -> EvaluateToolCallResponse {
    EvaluateToolCallResponse {
        decision: AgentDecision::Deny,
        reason: Some(reason.into()),
        shell: None,
        uncertain: false,
        resources: Vec::new(),
        remember_options: Vec::new(),
        never_asks: false,
        would_ask: false,
        configuration_problem: None,
    }
}

// The active turn can be gone by the time the child runs. Look up only the exact
// submission, never scan the parent's history or substitute a later turn.
async fn execution(
    state: &ServerState,
    parent: SessionId,
    turn: Option<&str>,
) -> Option<TurnExecutionOptions> {
    let Some(id) = turn else {
        return Some(TurnExecutionOptions::default());
    };
    if let Some(active) = state.session_current_turn(parent).await
        && active.turn_id == id
    {
        return active.execution;
    }
    let turn_id = TurnId(id.to_owned());
    let key = id
        .strip_prefix(&format!("{parent}-submission-"))
        .map_or_else(
            || SubmissionId::for_queued_turn(&turn_id),
            |key| SubmissionId(key.to_owned()),
        );
    let record = state.sessions.submission(parent, key).await.ok()??;
    (record.submission.target == SubmissionTarget::OwnTurn { turn_id })
        .then_some(record.submission.admission.execution)
}

async fn parents(state: &ServerState, mut child: SessionId) -> Option<Vec<TurnAuthority>> {
    let mut seen = BTreeSet::new();
    let mut chain = Vec::new();
    while let Some(parent) = state.sessions.session_summary(child).await.ok()?.parent_id {
        if !seen.insert(child) {
            return None;
        }
        let intent = super::native_delegation::delegation_intent(state, child)
            .await
            .ok()?;
        let turn = intent
            .as_ref()
            .and_then(|(_, intent)| intent.delegating_turn_id.as_deref());
        let mut execution = execution(state, parent, turn).await?;
        // A summary-only actor may not have loaded the stored selection yet.
        let selected = state
            .sessions
            .current_runtime_selection(parent)
            .await
            .ok()?
            .agent_id;
        if execution.agent_profile.is_none() {
            execution.agent_profile = Some(selected.clone().unwrap_or_else(|| "build".to_owned()));
        }
        let bypasses = crate::permission_mode::current(state, parent) == TurnPermissionMode::Bypass
            && turn.is_none_or(|_| execution.permission_mode == TurnPermissionMode::Bypass)
            && intent.as_ref().is_none_or(|(_, intent)| {
                intent.permissions
                    == bcode_session_models::delegation::SessionDelegationPermissions::Inherit
            });
        // A parent may have switched to a more restrictive agent since delegation.
        // Keep the original ceiling as well when that switch went the other way.
        if selected.is_some() && selected != execution.agent_profile {
            chain.push(TurnAuthority {
                session: parent,
                execution: TurnExecutionOptions {
                    agent_profile: selected,
                    ..Default::default()
                },
                bypasses,
            });
        }
        chain.push(TurnAuthority {
            session: parent,
            execution,
            bypasses,
        });
        child = parent;
    }
    Some(chain)
}

/// An explicit bypass in a child cannot confer authority on its ancestors.
/// Native approvals without Bcode facts require an unrestricted structural policy.
pub async fn may_bypass(
    state: &ServerState,
    session: SessionId,
    call: Option<(&str, &ToolPolicyAuthorizationMetadata)>,
) -> bool {
    let Some(chain) = parents(state, session).await else {
        return false;
    };
    chain.iter().all(|parent| {
        let options = &parent.execution;
        parent.bypasses
            && match call {
                Some((tool, facts)) => permits(options, tool, facts),
                None => {
                    options.tools == bcode_session_models::TurnToolPolicy::Enabled
                        && options.tool_allowlist.is_none()
                        && options.allow_user_questions
                }
            }
    })
}

fn permits(
    options: &TurnExecutionOptions,
    tool: &str,
    facts: &ToolPolicyAuthorizationMetadata,
) -> bool {
    options
        .tool_allowlist
        .as_ref()
        .is_none_or(|tools| tools.iter().any(|name| name == tool))
        && !super::tool_policy_denies_tool(options.tools, Some(facts))
        && !super::user_question_policy_denies_tool(options.allow_user_questions, facts)
}

pub struct Ceiling {
    pub request: EvaluateToolCallRequest,
    ask: bool,
}

pub async fn ceilings(
    state: &ServerState,
    request: &EvaluateToolCallRequest,
    facts: &ToolPolicyAuthorizationMetadata,
    tool: &str,
) -> Option<Vec<Ceiling>> {
    let mut result = Vec::new();
    for parent in parents(state, request.session_id).await? {
        let options = &parent.execution;
        if !permits(options, tool, facts) {
            return None;
        }
        let agent = parent.agent(state).await;
        super::ensure_agent_profile_available(state, &agent)
            .await
            .ok()?;
        let profile = state.client_tools.agent_profile(&agent);
        if profile
            .as_ref()
            .is_some_and(|profile| !profile.tools.iter().any(|name| name == tool))
        {
            return None;
        }
        let skills = super::evaluate_active_skill_tool_policy_with_metadata(
            state,
            parent.session,
            tool,
            facts,
        )
        .await;
        if matches!(skills, SkillToolPolicyOutcome::Deny { .. }) {
            return None;
        }
        let mut check = request.clone();
        check.session_id = parent.session;
        check.client_profile = profile.as_ref().map(|profile| profile.id.clone());
        check.agent_id = profile.map_or(agent, |profile| profile.base_agent);
        check.claimed = false;
        check.policy_profile = None;
        check.cwd = Some(
            parent
                .boundary(state, request.session_id)
                .await?
                .display()
                .to_string(),
        );
        let config = state.session_config(parent.session).await;
        check.effective_config_toml = Some(Box::new(
            bcode_config::encode_effective_config(&config).ok()?,
        ));
        let ask = matches!(skills, SkillToolPolicyOutcome::Ask { .. })
            || (options.permission_mode == TurnPermissionMode::AlwaysAsk
                && facts.requires_permission);
        result.push(Ceiling {
            request: check,
            ask,
        });
    }
    Some(result)
}

pub async fn restrict(
    state: &ServerState,
    request: &EvaluateToolCallRequest,
    facts: &ToolPolicyAuthorizationMetadata,
    tool: &str,
    mut answer: EvaluateToolCallResponse,
) -> EvaluateToolCallResponse {
    let Some(checks) = ceilings(state, request, facts, tool).await else {
        return denied("permission denied by the parent session's limits or unavailable policy");
    };
    for check in checks {
        // Match ordinary turns when the agent plugin is disabled. A question can
        // run without permission once the structural and skill checks have passed.
        if !facts.requires_permission && !check.ask && !super::has_permission_rules(state) {
            continue;
        }
        let Ok(response) = super::call_agent_profile::<
            bcode_agent_profile::contract::client::EvaluateToolCallEndpoint,
        >(
            state,
            bcode_agent_profile::wire::evaluate_tool_call_request(check.request),
        )
        .await
        else {
            return denied("parent permission policy unavailable");
        };
        let parent = EvaluateToolCallResponse::from(response);
        if parent.decision == AgentDecision::Deny {
            return denied(
                parent
                    .reason
                    .as_deref()
                    .unwrap_or("permission denied by parent policy"),
            );
        }
        answer.never_asks |= parent.never_asks;
        if check.ask || parent.decision == AgentDecision::Ask {
            if answer.never_asks {
                return denied("parent permission requires approval but nobody can answer");
            }
            if answer.decision == AgentDecision::Allow {
                answer.decision = AgentDecision::Ask;
                answer.reason = Some("the parent session requires permission".into());
            }
            // A child's pre-approval or remembered rule cannot answer a parent's question.
            answer.uncertain |= answer.decision == AgentDecision::Ask;
            answer.remember_options.clear();
        }
    }
    answer
}

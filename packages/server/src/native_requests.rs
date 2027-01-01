//! What native agents ask their user, beside what Bcode's own tools ask.
//!
//! A native agent (Claude Code, Codex, Antigravity, `OpenCode`) asks through its harness. Its
//! unanswered requests are listed with Bcode's own pending permissions and questions and are
//! answered under the ids given here, so the inbox and the command line show and settle everything
//! that an agent waits for. Nothing is kept here: the native activity tracker knows what waits, the canonical
//! session records it, and an answer goes through the ordinary managed `Respond` admission.

use std::sync::Arc;

use bcode_harness_models::{HarnessInteraction, HarnessInteractionKind, HarnessResponseValue};
use bcode_session_models::{
    ClientId, NativeRequestIdentity, PendingToolExchangeSummary, PermissionSummary, SessionId,
    ToolExchangeRequest, ToolExchangeResolution, ToolExchangeResponsePolicy,
};

use crate::ServerState;
use crate::harness::ManagedHarnessError;
use crate::harness_dispatch::ManagedCaller;
use crate::interaction_operations::ResolveToolExchangeError;

/// Schema of a native agent's question or request for assistance in the pending exchanges.
const REQUEST_SCHEMA: &str = "bcode.harness.request";

/// A native agent's request that waits for its user.
struct Waiting {
    session_id: SessionId,
    interaction: Arc<HarnessInteraction>,
}

impl Waiting {
    /// The daemon-wide id of the request. Native ids are unique only within their session.
    fn id(&self) -> String {
        use sha2::{Digest as _, Sha256};
        let mut hash = Sha256::new();
        hash.update(self.session_id.to_string().as_bytes());
        hash.update(self.interaction.generation.to_be_bytes());
        hash.update(self.interaction.request_id.as_bytes());
        format!("native-{}", hex::encode(&hash.finalize()[..8]))
    }

    fn identity(&self) -> NativeRequestIdentity {
        NativeRequestIdentity {
            generation: self.interaction.generation,
            request_id: self.interaction.request_id.clone(),
        }
    }
}

/// Every native request that waits, approvals or the rest, in id order.
fn waiting(state: &ServerState, approvals: bool) -> Vec<(String, Waiting)> {
    let mut waiting: Vec<_> = state
        .managed_sessions
        .get()
        .into_iter()
        .flat_map(|backend| backend.native_requests())
        .filter(|(_, interaction)| {
            (interaction.kind == HarnessInteractionKind::Approval) == approvals
        })
        .map(|(session_id, interaction)| {
            let waiting = Waiting {
                session_id,
                interaction,
            };
            (waiting.id(), waiting)
        })
        .collect();
    waiting.sort_by(|(left, _), (right, _)| left.cmp(right));
    waiting
}

/// How many approvals and other requests the session's native agent waits for.
pub fn waiting_counts(state: &ServerState, session_id: SessionId) -> (usize, usize) {
    let count = |approvals| {
        waiting(state, approvals)
            .iter()
            .filter(|(_, waiting)| waiting.session_id == session_id)
            .count()
    };
    (
        count(true),
        count(false) + state.follow_ups.count(session_id),
    )
}

/// What to tell the user about requests of the session that an answer was given to, but not for
/// certain received by the native agent.
pub fn lost_answers(state: &ServerState, session_id: SessionId) -> Vec<String> {
    let Some(backend) = state.managed_sessions.get() else {
        return Vec::new();
    };
    backend
        .lost_answers(session_id)
        .iter()
        .map(|interaction| {
            let asked = interaction.tool_name.as_deref().unwrap_or("something");
            format!(
                "{session_id}: the native agent asked for {asked}, and the answer did not reach \
                 it for certain; it cannot be answered again, so if the agent still waits, \
                 interrupt its turn"
            )
        })
        .collect()
}

/// The input of the native tool that `approval` asks for, as one line of JSON. An input that is
/// not JSON, such as a shortened one, is given as text; without one the prompt is all there is.
fn arguments(approval: &HarnessInteraction) -> String {
    let Some(input) = &approval.input_preview else {
        return serde_json::json!({ "description": approval.prompt }).to_string();
    };
    serde_json::from_str::<serde_json::Value>(input)
        .unwrap_or_else(|_| serde_json::json!({ "input": input }))
        .to_string()
}

/// The approvals that native agents wait for, as pending permissions.
pub async fn permissions(state: &ServerState) -> Vec<PermissionSummary> {
    let mut permissions = Vec::new();
    for (permission_id, waiting) in waiting(state, true) {
        let agent_id = state
            .sessions
            .current_runtime_selection(waiting.session_id)
            .await
            .ok()
            .and_then(|selection| selection.agent_id)
            .unwrap_or_else(|| "build".to_owned());
        let native_request = Some(waiting.identity());
        let arguments_json = arguments(&waiting.interaction);
        let interaction = Arc::unwrap_or_clone(waiting.interaction);
        let shown = |text: String| (!text.trim().is_empty()).then_some(text);
        permissions.push(PermissionSummary {
            permission_id,
            interaction_route: None,
            session_id: waiting.session_id,
            tool_call_id: String::new(),
            tool_name: interaction
                .tool_name
                .unwrap_or_else(|| "native agent".to_owned()),
            arguments_json,
            batch: None,
            agent_id,
            policy_source: None,
            policy_reason: shown(interaction.prompt),
            can_remember_policy: false,
            resources: Vec::new(),
            remember_options: Vec::new(),
            owner: None,
            native_request,
        });
    }
    permissions
}

/// The questions and requests for assistance that native agents wait for, as pending exchanges.
pub fn exchanges(state: &ServerState) -> Vec<PendingToolExchangeSummary> {
    waiting(state, false)
        .into_iter()
        .map(|(exchange_id, waiting)| {
            let native_request = Some(waiting.identity());
            let interaction = Arc::unwrap_or_clone(waiting.interaction);
            let choices = interaction
                .choices
                .iter()
                .map(|choice| {
                    serde_json::json!({
                        "id": choice.choice_id,
                        "label": choice.label,
                        "description": choice.description,
                    })
                })
                .collect::<Vec<_>>();
            PendingToolExchangeSummary {
                interaction_route: None,
                session_id: waiting.session_id,
                request: ToolExchangeRequest {
                    invocation_id: interaction.request_id,
                    exchange_id,
                    producer_id: interaction
                        .tool_name
                        .unwrap_or_else(|| "native agent".to_owned()),
                    schema: REQUEST_SCHEMA.to_owned(),
                    schema_version: 1,
                    payload: serde_json::json!({
                        "question": interaction.prompt,
                        "choices": choices,
                    }),
                    response_policy: ToolExchangeResponsePolicy::Required,
                },
                background: false,
                native_request,
            }
        })
        .collect()
}

/// Answer the waiting native approval `permission_id` as `client`.
///
/// Returns `None` when no native approval with that id waits, so the id belongs to something else
/// or was answered already.
///
/// # Errors
///
/// * When the daemon does not own the native session, or the answer was not delivered for certain.
pub async fn resolve_permission(
    state: &Arc<ServerState>,
    client: ClientId,
    permission_id: &str,
    approved: bool,
) -> Option<Result<(), ManagedHarnessError>> {
    let (_, waiting) = waiting(state, true)
        .into_iter()
        .find(|(id, _)| id == permission_id)?;
    let value = HarnessResponseValue::Approval {
        approved,
        reason: None,
    };
    match answer(state, client, &waiting, value).await {
        Ok(true) => Some(Ok(())),
        Ok(false) => None,
        Err(error) => Some(Err(error)),
    }
}

/// Whether `permission_id` is a native approval that waits.
pub fn is_permission(state: &ServerState, permission_id: &str) -> bool {
    waiting(state, true)
        .iter()
        .any(|(id, _)| id == permission_id)
}

/// Answer the waiting native question or request for assistance `exchange_id` as `client`.
///
/// Returns `None` when no such native request waits.
///
/// # Errors
///
/// * When the response does not answer the request, or was not delivered for certain.
pub async fn resolve_exchange(
    state: &Arc<ServerState>,
    client: ClientId,
    exchange_id: &str,
    resolution: &ToolExchangeResolution,
) -> Option<Result<(), ResolveToolExchangeError>> {
    if let Some(result) =
        crate::harness_dispatch::follow_up::answer(state, client, exchange_id, resolution).await
    {
        return Some(result);
    }
    let (_, waiting) = waiting(state, false)
        .into_iter()
        .find(|(id, _)| id == exchange_id)?;
    let Some(value) = response_value(&waiting.interaction, resolution) else {
        return Some(Err(ResolveToolExchangeError::InvalidResolution));
    };
    match answer(state, client, &waiting, value).await {
        Ok(true) => Some(Ok(())),
        Ok(false) => None,
        Err(ManagedHarnessError::Invalid) => Some(Err(ResolveToolExchangeError::InvalidResolution)),
        Err(_) => Some(Err(ResolveToolExchangeError::NotCommitted)),
    }
}

/// What a person's response says to the native agent: the id of a `choice`, free `text`, or both.
fn response_value(
    interaction: &HarnessInteraction,
    resolution: &ToolExchangeResolution,
) -> Option<HarnessResponseValue> {
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Answer {
        #[serde(default)]
        choice: Option<String>,
        #[serde(default)]
        text: Option<String>,
    }
    let payload = match resolution {
        ToolExchangeResolution::Responded { payload } => payload,
        ToolExchangeResolution::Cancelled => return Some(HarnessResponseValue::Cancel),
        _ => return None,
    };
    let answer: Answer = serde_json::from_value(payload.clone()).ok()?;
    let text = answer.text.filter(|text| !text.trim().is_empty());
    if interaction.kind == HarnessInteractionKind::Assistance {
        return text
            .filter(|_| answer.choice.is_none())
            .map(|text| HarnessResponseValue::Assistance { text });
    }
    let choice = match answer.choice {
        Some(id) => Some(
            interaction
                .choices
                .iter()
                .find(|choice| choice.choice_id == id)?,
        ),
        None => None,
    };
    let text = text.or_else(|| choice.map(|choice| choice.label.clone()))?;
    Some(HarnessResponseValue::Answer {
        choice_id: choice.map(|choice| choice.choice_id.clone()),
        text,
    })
}

/// Whether the answer was given; `false` when somebody else gave one first.
async fn answer(
    state: &Arc<ServerState>,
    client: ClientId,
    waiting: &Waiting,
    value: HarnessResponseValue,
) -> Result<bool, ManagedHarnessError> {
    let backend = state
        .managed_sessions
        .get()
        .ok_or(ManagedHarnessError::Unavailable)?;
    let caller = ManagedCaller::Decision {
        client,
        session_id: waiting.session_id,
    };
    let answered = backend
        .answer_native_request(&caller, waiting.session_id, &waiting.interaction, value)
        .await;
    state
        .activity_changes
        .for_session(waiting.session_id)
        .notify();
    answered
}

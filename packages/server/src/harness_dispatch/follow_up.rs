//! A released transport cannot take a callback. Retain just the prompt, and offer
//! a separate, explicitly requested user turn on the verified successor thread.

use super::{ManagedCaller, ManagedSessionAdmission, ManagedSessionCall};
use crate::{ServerState, interaction_operations::ResolveToolExchangeError as Error};
use bcode_harness_models::{
    HARNESS_SCHEMA_VERSION, HarnessDeliveryState, HarnessInteractionKind, HarnessPlacement,
    HarnessRequest, HarnessRequestKind, HarnessServiceResponseKind, HarnessSubmission,
};
use bcode_session_models::external_harness::ExternalHarnessTransportRelease;
use bcode_session_models::{
    ClientId, PendingToolExchangeSummary, SessionId, ToolExchangeRequest, ToolExchangeResolution,
    ToolExchangeResponsePolicy,
};
use std::{collections::BTreeMap, sync::Arc};

#[derive(Clone)]
struct Question {
    session: SessionId,
    generation: u64,
    prompt: String,
}

#[derive(Default)]
pub struct Questions(std::sync::Mutex<BTreeMap<String, Question>>);

impl Questions {
    fn lock(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, Question>> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(crate) fn list(&self) -> Vec<PendingToolExchangeSummary> {
        self.lock()
            .iter()
            .map(|(id, question)| question.summary(id))
            .collect()
    }

    pub(super) fn restore(&self, session: SessionId, generation: u64, prompts: Vec<String>) {
        let mut questions = self.lock();
        questions.retain(|_, question| question.session != session);
        for prompt in prompts {
            questions.insert(
                format!("follow-up-{}", uuid::Uuid::new_v4()),
                Question {
                    session,
                    generation,
                    prompt,
                },
            );
        }
        drop(questions);
    }

    pub(super) fn take(&self, session: SessionId, generation: u64) -> Vec<String> {
        let mut questions = self.lock();
        questions
            .extract_if(.., |_, q| {
                q.session == session && q.generation == generation
            })
            .map(|(_, question)| question.prompt)
            .collect()
    }
}

impl Question {
    fn summary(&self, id: &str) -> PendingToolExchangeSummary {
        PendingToolExchangeSummary {
            interaction_route: None,
            session_id: self.session,
            request: ToolExchangeRequest {
                invocation_id: id.to_owned(),
                exchange_id: id.to_owned(),
                producer_id: "managed-session".into(),
                schema: "bcode.harness.follow-up".into(),
                schema_version: 1,
                payload: serde_json::json!({
                    "question": self.prompt,
                    "instructions": "The original process ended. Respond with {\"next_turn\":\"your answer\"} to send a new user message to this resumed conversation."
                }),
                response_policy: ToolExchangeResponsePolicy::Optional,
            },
            background: false,
            native_request: None,
        }
    }
}

pub(super) async fn capture(state: &ServerState) -> BTreeMap<(SessionId, u64), Vec<String>> {
    let mut prompts = BTreeMap::<(SessionId, u64), Vec<String>>::new();
    if let Some(backend) = state.managed_sessions.get() {
        for (session, interaction) in backend.native_requests() {
            if interaction.kind == HarnessInteractionKind::Question {
                let mut prompt = interaction.prompt.clone();
                for choice in &interaction.choices {
                    prompt.push_str("\n- ");
                    prompt.push_str(&choice.label);
                }
                prompts
                    .entry((session, interaction.generation))
                    .or_default()
                    .push(prompt);
            }
        }
    }
    // Serialize with raw and controller completion. Only withdraw a still-open
    // exchange whose producer explicitly permits this form of handoff.
    let mut controllers = state.interaction_controllers.lock().await;
    let mut pending = state.pending_tool_exchanges.lock().await;
    pending.retain(|id, entry| {
        let session = entry.summary.session_id;
        let request = &entry.summary.request;
        if !entry.durable
            && !entry.summary.background
            && let Some(prompt) = request
                .payload
                .get(ToolExchangeRequest::FOLLOW_UP_FIELD)
                .and_then(serde_json::Value::as_str)
            && !prompt.trim().is_empty()
            && prompt.len() <= ExternalHarnessTransportRelease::MAX_QUESTION_BYTES
            && let Some(generation) =
                state
                    .bridged_calls
                    .suspend(session, &request.invocation_id, id)
        {
            controllers.remove_exchange(id);
            prompts
                .entry((session, generation))
                .or_default()
                .push(prompt.to_owned());
            return false;
        }
        true
    });
    prompts
}

pub async fn answer(
    state: &Arc<ServerState>,
    client: ClientId,
    id: &str,
    resolution: &ToolExchangeResolution,
) -> Option<Result<(), Error>> {
    let question = state.follow_ups.lock().get(id)?.clone();
    Some(Box::pin(submit(state, client, id, question, resolution)).await)
}

fn submission_call(
    id: &str,
    session: SessionId,
    generation: u64,
    text: String,
    canonical: bcode_session_models::external_harness::ExternalHarnessState,
) -> Result<ManagedSessionCall, Error> {
    let submission = HarnessSubmission {
        submission_id: id.to_owned(),
        attempt_id: uuid::Uuid::new_v4().to_string(),
        session_id: session.to_string(),
        generation,
        text,
        placement: HarnessPlacement::NextTurn,
    };
    let call = ManagedSessionCall {
        session_id: Some(session.into()),
        parent_session_id: None,
        assistance_destination_session_id: None,
        harness: HarnessRequest {
            schema_version: HARNESS_SCHEMA_VERSION,
            request_id: id.to_owned(),
            instance: canonical.instance,
            kind: HarnessRequestKind::Submit {
                target: canonical.target.ok_or(Error::NotCommitted)?,
                submission,
            },
        },
    };
    call.harness
        .validate()
        .map_err(|_| Error::InvalidResolution)?;
    Ok(call)
}

async fn submit(
    state: &Arc<ServerState>,
    client: ClientId,
    id: &str,
    question: Question,
    resolution: &ToolExchangeResolution,
) -> Result<(), Error> {
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Answer {
        next_turn: String,
    }
    let session = question.session;
    let caller = ManagedCaller::Client(client);
    let admission = crate::harness::CanonicalManagedAdmission::new(
        crate::harness::CanonicalHarnessStore::new(state),
    );
    admission
        .authorize_recovery_request(&caller, session)
        .await
        .map_err(|_| Error::NotCommitted)?;
    let canonical = state
        .sessions
        .session_external_harness_state(session)
        .await
        .map_err(|_| Error::NotCommitted)?
        .ok_or(Error::NotCommitted)?;
    if canonical.owner.generation != question.generation {
        return Err(Error::NotCommitted);
    }
    let ToolExchangeResolution::Responded { payload } = resolution else {
        let (owner, _, _hold) = admission
            .ownership_guard(&caller, session, &canonical.instance.instance_id)
            .await
            .map_err(|_| Error::NotCommitted)?;
        if owner.generation == question.generation
            && matches!(resolution, ToolExchangeResolution::Cancelled)
            && state.follow_ups.lock().remove(id).is_some()
        {
            state.activity_changes.for_session(session).notify();
            return Ok(());
        }
        return Err(Error::InvalidResolution);
    };
    let answer: Answer =
        serde_json::from_value(payload.clone()).map_err(|_| Error::InvalidResolution)?;
    if answer.next_turn.trim().is_empty() {
        return Err(Error::InvalidResolution);
    }
    let watch = bcode_plugin_sdk::managed_session::ManagedSessionPollRequest {
        session_id: session.into(),
        instance_id: canonical.instance.instance_id.clone(),
        generation: question.generation,
        limit: super::DELEGATED_WATCH_PAGE_LIMIT,
    };
    let call = submission_call(
        id,
        session,
        question.generation,
        answer.next_turn,
        canonical,
    )?;
    admission
        .existing(&caller, &call)
        .await
        .map_err(|_| Error::NotCommitted)?;
    drop(admission);
    let backend = state.managed_sessions.get().ok_or(Error::NotCommitted)?;
    // Consume before dispatch, including across a concurrent shutdown. A lost
    // receipt gives no permission to send another message.
    state
        .follow_ups
        .lock()
        .remove(id)
        .ok_or(Error::FollowUpUnconfirmed)?;
    state.activity_changes.for_session(session).notify();
    let result = backend
        .execute(&caller, call)
        .await
        .map_err(|_| Error::FollowUpUnconfirmed)?;
    match result.kind {
        HarnessServiceResponseKind::Receipt { response }
            if matches!(
                response.state,
                HarnessDeliveryState::Accepted | HarnessDeliveryState::NativeAccepted
            ) =>
        {
            // The answering CLI may disconnect immediately. Drain the accepted
            // turn as for an attached client. A failed watch cannot undo delivery.
            if let Err(error) = backend.watch_observations(&caller, &watch).await {
                tracing::warn!(category = %error, "managed follow-up watch unavailable");
            }
            Ok(())
        }
        _ => Err(Error::FollowUpUnconfirmed),
    }
}

impl std::fmt::Debug for Questions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Questions").finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use crate::{interaction_operations, native_delegation};

    #[tokio::test]
    async fn a_reminder_is_listed_without_making_a_child_wait() {
        let sessions = bcode_session::SessionManager::default();
        let session = sessions
            .create_session(None, crate::tests::test_working_directory())
            .await
            .unwrap();
        let state = crate::tests::test_server_state(sessions);
        let before = native_delegation::summarize(&state, &session).await;
        state
            .follow_ups
            .restore(session.id, 2, vec!["Which direction?".into()]);
        let listed = interaction_operations::list_pending_tool_exchanges(&state).await;
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].session_id, session.id);
        assert_eq!(
            interaction_operations::waiting_counts(&state, session.id).await,
            (0, 0)
        );
        let after = native_delegation::summarize(&state, &session).await;
        drop(state);
        assert_eq!(after.status, before.status);
        assert_eq!(after.pending, before.pending);
    }
}

//! Messages of Bcode to a session whose agent works in a harness.
//!
//! A turn of Bcode's own agent is started by the daemon. An agent of a harness takes its input only
//! from a client that is attached to it, and may have been let go of meanwhile. A message of the
//! host therefore waits in the session's queue of native input, where it survives the daemon and is
//! sent once and in order like a user's message, and the host sees to it that somebody sends it: a
//! client that is attached, or else a process that the program provides
//! ([`crate::SessionContinuer::supply`]), which also brings the agent back.
//!
//! It is no word of the user. It says so in its first line, answers and approves nothing, and does
//! not start work that somebody stopped: see [`holds_back`].

use crate::ServerState;
use crate::harness_dispatch::{ManagedCaller, ManagedSessionBackend};
use crate::session_notifications::{Delivery, SUBMISSION_PREFIX};
use crate::usage_limits::{Continued, SessionContinuer};
use bcode_harness_models::HarnessTerminalDisposition;
use bcode_session_models::{ClientId, SessionActivityState, SessionId, SubmissionId};
use bcode_session_view::external_projection::original_submission_id;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::Duration;

/// Pauses between attempts to have the agent of a session supplied.
#[cfg(not(test))]
const PAUSES: [Duration; 6] = [
    Duration::from_secs(1),
    Duration::from_secs(5),
    Duration::from_secs(30),
    Duration::from_mins(2),
    Duration::from_mins(10),
    Duration::from_mins(30),
];
#[cfg(test)]
const PAUSES: [Duration; 2] = [Duration::from_millis(1); 2];

/// Sessions whose agents are being given what the host queued for them.
#[derive(Default)]
pub struct HarnessWakes {
    continuer: OnceLock<Arc<dyn SessionContinuer>>,
    /// Whether something was queued since the task of a session looked.
    live: Mutex<BTreeMap<SessionId, bool>>,
    /// Sessions whose agents work, without a client that sends what is queued when they are done.
    later: Mutex<BTreeSet<SessionId>>,
}

impl std::fmt::Debug for HarnessWakes {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("HarnessWakes")
            .field("live", &self.live)
            .field("later", &self.later)
            .finish_non_exhaustive()
    }
}

impl HarnessWakes {
    /// Use `continuer` to have agents supplied that no client is attached to.
    pub fn configure(&self, continuer: Option<Arc<dyn SessionContinuer>>) {
        if let Some(continuer) = continuer {
            let _ = self.continuer.set(continuer);
        }
    }

    fn live(&self) -> std::sync::MutexGuard<'_, BTreeMap<SessionId, bool>> {
        self.live.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn later(&self) -> std::sync::MutexGuard<'_, BTreeSet<SessionId>> {
        self.later.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The sessions being woken: work that keeps the daemon.
    pub fn sessions(&self) -> Vec<SessionId> {
        self.live().keys().copied().collect()
    }

    /// Begin to wake `session`. `false` when that is under way; it then looks again.
    fn begin(&self, session: SessionId) -> bool {
        self.live().insert(session, true).is_none()
    }

    /// From now on only what is queued later asks for another look.
    fn looks(&self, session: SessionId) {
        if let Some(new) = self.live().get_mut(&session) {
            *new = false;
        }
    }

    /// End the wake of `session` unless something was queued meanwhile. Whether it ended.
    fn ends(&self, session: SessionId) -> bool {
        let mut live = self.live();
        let ends = !live.get(&session).copied().unwrap_or(false);
        if ends {
            live.remove(&session);
        }
        ends
    }
}

/// What an agent reads before every message of the host, whose input looks like the user's to it.
const FRAME: &str = "(Automatic message from Bcode, not from the user. It approves nothing.)";

/// Whether the queued input `submission_id` is a message of the host.
pub fn is_host_message(submission_id: &str) -> bool {
    submission_id.starts_with(SUBMISSION_PREFIX)
}

/// Why a message of the host has to wait, although the agent of `session`, which is in `states`,
/// may take one.
pub async fn holds_back(
    state: &ServerState,
    session: SessionId,
    states: &[SessionActivityState],
) -> Option<&'static str> {
    if states.iter().any(|state| {
        matches!(
            state,
            SessionActivityState::PermissionWait | SessionActivityState::InputWait
        )
    }) {
        return Some("it waits for an answer");
    }
    if state.usage_limits.stops(session) {
        return Some("a usage limit stopped it");
    }
    match state.sessions.external_harness_last_turn(session).await {
        Ok(last)
            if last.over == Some(true)
                && last.ended.as_ref().is_some_and(|end| {
                    end.disposition == HarnessTerminalDisposition::Interrupted
                }) =>
        {
            Some("somebody stopped it")
        }
        Ok(_) => None,
        Err(_) => Some("its last turn could not be read"),
    }
}

/// Whether `session` has an agent of a harness, which takes no turns of Bcode's own.
pub async fn is_harnessed(state: &ServerState, session: SessionId) -> bool {
    matches!(
        state.sessions.session_external_harness_state(session).await,
        Ok(Some(native)) if native.target.is_some()
    )
}

/// Queue `text` once, as submission `id`, for the agent of `target` and see to it that the agent
/// gets it: at once when it is idle, otherwise after its present turn.
///
/// # Errors
/// Returns a bounded reason when the message could not be queued.
pub async fn deliver(
    state: &ServerState,
    target: SessionId,
    id: &SubmissionId,
    text: &str,
) -> Result<Delivery, String> {
    let backend = state
        .managed_sessions
        .get()
        .ok_or("no harness is available")?;
    let waits = backend
        .queue_input(target, &id.0, &format!("{FRAME}\n{text}"))
        .await
        .map_err(|error| format!("the notification could not be queued: {error}"))?;
    if !waits {
        return Ok(Delivery::AlreadyDelivered);
    }
    wake(state, target);
    Ok(Delivery::FollowUp)
}

/// Stop holding the message `id` for the agent of `target`. Whether it was held.
///
/// # Errors
/// Returns a bounded reason when the queue could not be read or changed.
pub async fn withdraw(
    state: &ServerState,
    target: SessionId,
    id: &SubmissionId,
) -> Result<bool, String> {
    let backend = (state.managed_sessions.get()).ok_or("no harness is available")?;
    let failed = "the queued notification could not be withdrawn";
    let held = (state.sessions)
        .native_input_queue(target, bcode_session::NativeInputQueueChange::List)
        .await
        .map_err(|_| failed)?;
    let mut withdrawn = false;
    for input in held {
        if original_submission_id(&input.submission_id) == id.0 {
            withdrawn |= backend
                .withdraw_queued_input(target, &input.submission_id)
                .await
                .map_err(|_| failed)?;
        }
    }
    Ok(withdrawn)
}

/// Whether the message `id` is still held for the agent of `target`.
///
/// # Errors
/// Returns a bounded reason when the queue could not be read.
pub async fn is_queued(
    state: &ServerState,
    target: SessionId,
    id: &SubmissionId,
) -> Result<bool, String> {
    let list = bcode_session::NativeInputQueueChange::List;
    let held = state.sessions.native_input_queue(target, list).await;
    let held = held.map_err(|_| "the queue of the session could not be read")?;
    Ok((held.iter()).any(|input| original_submission_id(&input.submission_id) == id.0))
}

/// See to it, in the background, that the agent of `session` gets what is queued for it.
pub fn wake(state: &ServerState, session: SessionId) {
    let Some(shared) = state.shared() else {
        return;
    };
    if !shared.harness_wakes.begin(session) {
        return;
    }
    tokio::spawn(async move {
        loop {
            shared.harness_wakes.looks(session);
            supply(&shared, session).await;
            if shared.harness_wakes.ends(session) {
                return;
            }
        }
    });
}

/// The last page of the agent of `session` is recorded: what waited for the end of its work, or for
/// an answer or the user, can be sent.
pub fn after_page(state: &ServerState, session: SessionId) {
    let rests = |backend: &Arc<dyn ManagedSessionBackend>| !backend.native_session_busy(session);
    if state.managed_sessions.get().is_some_and(rests)
        && state.harness_wakes.later().remove(&session)
    {
        wake(state, session);
    }
}

async fn supply(state: &Arc<ServerState>, session: SessionId) {
    let mut shutdown = state.subscribe_shutdown();
    let mut pauses = PAUSES.into_iter();
    let mut told = false;
    while let Err(reason) = advance(state, session).await {
        tracing::warn!(%session, reason, "the agent did not get what is queued for it");
        if !std::mem::replace(&mut told, true) {
            let text = format!(
                "Bcode has a message for this agent, which it could not give it yet: {reason}. The message stays queued, and Bcode tries again a few times. A message from you brings the agent back too."
            );
            crate::append_system_event(state, session, text).await;
        }
        let Some(pause) = pauses.next() else {
            return;
        };
        tokio::select! {
            _ = shutdown.recv() => return,
            () = tokio::time::sleep(pause) => {}
        }
    }
}

/// Have somebody send what is queued. `Ok` when nothing waits, or it is sent as soon as the agent
/// takes it and nothing holds it back.
async fn advance(state: &ServerState, session: SessionId) -> Result<(), String> {
    let backend = state
        .managed_sessions
        .get()
        .ok_or("no harness is available")?
        .as_ref();
    if !waiting(state, session).await? {
        return Ok(());
    }
    // Marked before the look, so that an end meanwhile is seen here or by `after_page`.
    state.harness_wakes.later().insert(session);
    if backend.native_session_busy(session) {
        return Ok(());
    }
    let states = backend.native_session_states(session);
    if let Some(reason) = holds_back(state, session, &states).await {
        tracing::debug!(%session, reason, "a message for the agent waits");
        return Ok(());
    }
    // As long as this is held no other daemon has the session, so only this one supplies it.
    let _ownership = state
        .sessions
        .acquire_session_ownership(session, bcode_session::SessionOwnershipKind::QueuedCommand)
        .await
        .map_err(|_| "another running Bcode has this session")?;
    if send(state, backend, session).await? {
        return Ok(());
    }
    let continuer = state
        .harness_wakes
        .continuer
        .get()
        .ok_or("nobody is attached to the session, and this Bcode cannot do that itself")?;
    let directory = state
        .sessions
        .session_summary_non_owning(session)
        .await
        .map_err(|error| error.to_string())?
        .working_directory;
    match continuer.supply(session, directory).await {
        Continued::Delivered => {}
        Continued::Uncertain(reason) | Continued::Failed(reason) => return Err(reason),
    }
    if send(state, backend, session).await? {
        Ok(())
    } else {
        Err("the agent did not take it".into())
    }
}

/// Send what is queued through an attached client. Whether nothing waits after that, or the watch
/// of that client sends it when the agent's present work ends.
async fn send(
    state: &ServerState,
    backend: &dyn ManagedSessionBackend,
    session: SessionId,
) -> Result<bool, String> {
    // The preferred client is not connected, so only an attached one is found.
    let Some(client) = state
        .managed_ingestion_caller(session, ClientId::new(), &BTreeSet::new())
        .await
    else {
        return Ok(false);
    };
    backend
        .release_queued_input(&ManagedCaller::Client(client), session)
        .await
        .map_err(|error| error.to_string())?;
    Ok(backend.native_session_busy(session) || !waiting(state, session).await?)
}

/// Whether a message of the host is queued for the agent of `session`.
async fn waiting(state: &ServerState, session: SessionId) -> Result<bool, String> {
    (state.sessions)
        .native_input_queue(session, bcode_session::NativeInputQueueChange::List)
        .await
        .map(|held| (held.iter()).any(|input| is_host_message(&input.submission_id)))
        .map_err(|error| error.to_string())
}

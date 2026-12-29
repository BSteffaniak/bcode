//! Which sessions have an agent that is starting or resuming right now.
//!
//! Canonical history says only that a session has no agent yet. Whether one is on its way is known
//! to the daemon that opens it, and to no other: with the daemon the start ends too.

use bcode_session_models::SessionId;
use std::collections::BTreeMap;
use std::sync::{Mutex, MutexGuard, PoisonError};

#[derive(Debug, Default)]
struct Openings {
    now: BTreeMap<SessionId, usize>,
    /// How many began since the daemon started.
    begun: u64,
}

/// The agents that are being opened by this daemon.
#[derive(Debug, Default)]
pub struct OpeningAgents(Mutex<Openings>);

impl OpeningAgents {
    fn openings(&self) -> MutexGuard<'_, Openings> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The agent of `session` is being opened until the returned value is dropped.
    #[must_use]
    pub fn begin(&self, session: SessionId) -> Opening<'_> {
        let mut openings = self.openings();
        openings.begun += 1;
        *openings.now.entry(session).or_default() += 1;
        drop(openings);
        Opening {
            agents: self,
            session,
        }
    }

    /// Look before reading whether `session` has an agent; see [`Look::saw_opening`].
    #[must_use]
    pub fn look(&self, session: SessionId) -> Look<'_> {
        let openings = self.openings();
        Look {
            agents: self,
            was_opening: openings.now.contains_key(&session),
            begun: openings.begun,
        }
    }
}

/// One agent that is being opened.
#[derive(Debug)]
pub struct Opening<'a> {
    agents: &'a OpeningAgents,
    session: SessionId,
}

impl Drop for Opening<'_> {
    fn drop(&mut self) {
        let mut openings = self.agents.openings();
        if let Some(count) = openings.now.get_mut(&self.session) {
            *count -= 1;
            if *count == 0 {
                openings.now.remove(&self.session);
            }
        }
    }
}

/// A look at the openings before canonical history is read.
#[derive(Debug)]
pub struct Look<'a> {
    agents: &'a OpeningAgents,
    was_opening: bool,
    begun: u64,
}

impl Look<'_> {
    /// Whether an agent may have been on its way at any time since the look. What was read
    /// meanwhile then does not say that the session has none.
    #[must_use]
    pub fn saw_opening(&self) -> bool {
        self.was_opening || self.agents.openings().begun != self.begun
    }
}

/// What is known of the external agent of a session that has no binding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExternalAgentState {
    /// It is being started or resumed.
    Starting,
    /// It is gone, and nobody has chosen a model to go on with yet.
    Gone,
    /// Anything else: there is none, it is there, or a model was chosen after it.
    Other,
}

/// Find out whether a message to `session_id` would silently change who answers.
///
/// # Errors
/// Returns storage errors.
pub async fn external_agent_state(
    state: &crate::ServerState,
    session_id: SessionId,
) -> Result<ExternalAgentState, bcode_session::SessionError> {
    let look = state.opening_agents.look(session_id);
    let external = state
        .sessions
        .session_external_harness_state(session_id)
        .await?;
    if external.is_none_or(|external| external.target.is_some()) {
        return Ok(ExternalAgentState::Other);
    }
    if look.saw_opening() {
        return Ok(ExternalAgentState::Starting);
    }
    let selection = state.sessions.current_runtime_selection(session_id).await?;
    Ok(if selection.model_selection_source.is_sticky() {
        ExternalAgentState::Other
    } else {
        ExternalAgentState::Gone
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_opening_is_seen_until_the_last_one_ended() {
        let agents = OpeningAgents::default();
        let (session, other) = (SessionId::new(), SessionId::new());
        assert!(!agents.look(session).saw_opening());
        let first = agents.begin(session);
        let second = agents.begin(session);
        assert!(agents.look(session).saw_opening());
        assert!(!agents.look(other).saw_opening());
        drop(first);
        assert!(agents.look(session).saw_opening());
        drop(second);
        assert!(!agents.look(session).saw_opening());
    }

    #[test]
    fn an_opening_that_ended_or_began_during_the_read_counts() {
        let agents = OpeningAgents::default();
        let session = SessionId::new();
        let opening = agents.begin(session);
        let look = agents.look(session);
        drop(opening);
        assert!(look.saw_opening(), "it ended after the look");
        let look = agents.look(session);
        drop(agents.begin(session));
        assert!(look.saw_opening(), "it came and went after the look");
    }
}

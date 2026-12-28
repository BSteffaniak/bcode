//! What matters now of the agents that a machine told of. The commands and the control panel both go
//! by this.
use std::cmp::Reverse;

use bcode_machine_models::{AgentState, AgentStatus};
use bcode_machines_ui_models::{Relevance, Turn, relevance};

/// How the last turn of an agent stands.
pub const fn turn(state: &AgentState) -> Turn {
    match state {
        AgentState::NeedsAnswer { .. } => Turn::Waits,
        AgentState::Silent { .. } => Turn::Silent,
        AgentState::Working | AgentState::UsageLimit { goes_on: true, .. } => Turn::Works,
        AgentState::Failed { .. }
        | AgentState::UsageLimit { goes_on: false, .. }
        | AgentState::Interrupted
        | AgentState::Finished
        | AgentState::Ended
        | AgentState::Unknown => Turn::Ended,
        AgentState::Idle => Turn::None,
    }
}

/// The agents of one machine with how much each matters now, the most first, and the newest first
/// among those that matter as much.
pub fn by_relevance(agents: &[AgentStatus]) -> Vec<(Relevance, &AgentStatus)> {
    let mut agents: Vec<_> = agents.iter().collect();
    agents.sort_by_key(|agent| Reverse(agent.last_activity_ms));
    let turns: Vec<_> = agents
        .iter()
        .map(|agent| (turn(&agent.state), agent.parent_id.is_some()))
        .collect();
    let mut agents: Vec<_> = relevance(&turns).into_iter().zip(agents).collect();
    agents.sort_by_key(|(relevance, _)| *relevance);
    agents
}

#[cfg(test)]
mod tests {
    use super::*;
    use bcode_session_models::SessionId;

    fn agent(state: AgentState, at: u64) -> AgentStatus {
        AgentStatus {
            session_id: SessionId::new(),
            parent_id: None,
            title: None,
            directory: None,
            state,
            last_activity_ms: at,
            last_text: None,
            harness: None,
            model: None,
            queued_messages: 0,
        }
    }

    fn begun(state: AgentState, at: u64) -> AgentStatus {
        AgentStatus {
            parent_id: Some(SessionId::new()),
            ..agent(state, at)
        }
    }

    /// When each of them did something last, with how much it matters, in their order.
    fn told(agents: &[AgentStatus]) -> Vec<(u64, Relevance)> {
        by_relevance(agents)
            .into_iter()
            .map(|(relevance, agent)| (agent.last_activity_ms, relevance))
            .collect()
    }

    const fn failed() -> AgentState {
        AgentState::Failed { reason: None }
    }

    const fn asks() -> AgentState {
        AgentState::NeedsAnswer { asks: Vec::new() }
    }

    const fn limited(goes_on: bool) -> AgentState {
        AgentState::UsageLimit {
            reason: None,
            until_ms: None,
            goes_on,
        }
    }

    #[test]
    fn an_agent_that_ended_is_history_once_a_newer_one_followed() {
        use AgentState::{Finished, Interrupted, Unknown, Working};
        use Relevance::{Ended, Past, Works};
        // Whatever order they are told in.
        let ended = [
            agent(failed(), 1),
            agent(Finished, 3),
            agent(Interrupted, 2),
        ];
        assert_eq!(told(&ended), [(3, Ended), (2, Past), (1, Past)]);
        for old in [failed(), Finished, Interrupted, limited(false), Unknown] {
            let works = [agent(Working, 9), agent(old, 1)];
            assert_eq!(told(&works), [(9, Works), (1, Past)]);
        }
        // It ended after the other one was heard of, so it is still news.
        let news = [agent(failed(), 9), agent(Working, 8)];
        assert_eq!(told(&news), [(8, Works), (9, Ended)]);
    }

    #[test]
    fn whoever_waits_is_never_history() {
        use Relevance::{Ended, Past, Silent, Waits, Works};
        let silent = AgentState::Silent { since_ms: 2 };
        let agents = [
            agent(AgentState::Finished, 9),
            agent(limited(true), 8),
            agent(AgentState::Working, 7),
            agent(failed(), 6),
            agent(silent, 2),
            begun(asks(), 1),
        ];
        assert_eq!(
            told(&agents),
            [
                (1, Waits),
                (2, Silent),
                (8, Works),
                (7, Works),
                (9, Ended),
                (6, Past)
            ]
        );
    }

    #[test]
    fn one_that_was_never_used_puts_nothing_behind_it() {
        use Relevance::{Ended, Past, Unused};
        let agents = [
            agent(AgentState::Idle, 9),
            agent(AgentState::Idle, 8),
            agent(failed(), 7),
        ];
        assert_eq!(told(&agents), [(7, Ended), (9, Unused), (8, Past)]);
    }

    #[test]
    fn agents_that_others_began_count_while_nobody_else_works() {
        use Relevance::{Ended, Past, Works};
        let helpers = |of: AgentState| {
            [
                begun(AgentState::Working, 9),
                begun(AgentState::Working, 8),
                begun(failed(), 7),
                agent(of, 6),
            ]
        };
        assert_eq!(
            told(&helpers(AgentState::Finished)),
            [(9, Works), (6, Ended), (8, Past), (7, Past)]
        );
        assert_eq!(
            told(&helpers(AgentState::Working)),
            [(6, Works), (9, Past), (8, Past), (7, Past)]
        );
    }
}

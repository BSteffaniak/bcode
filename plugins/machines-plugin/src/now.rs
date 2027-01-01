//! What matters now of the agents that a machine told of. The commands and the control panel both go
//! by this.
use std::cmp::Reverse;

use bcode_machine_models::{AgentState, AgentStatus};
use bcode_machines_ui_models::Relevance;

/// How long an agent that ended is shown, in milliseconds, when nobody can tell whether another one
/// began after it.
const ENDED_SHOWN: u64 = 24 * 60 * 60 * 1000;

/// Whether its turn is over, however it ended. One of which nobody can tell is taken for that too.
const fn has_ended(state: &AgentState) -> bool {
    match state {
        AgentState::Failed { .. }
        | AgentState::UsageLimit { goes_on: false, .. }
        | AgentState::Interrupted
        | AgentState::Finished
        | AgentState::Ended
        | AgentState::Unknown => true,
        AgentState::NeedsAnswer { .. }
        | AgentState::Silent { .. }
        | AgentState::Working
        | AgentState::UsageLimit { goes_on: true, .. }
        | AgentState::Idle => false,
    }
}

/// Whether another agent began after this one had ended, so that it is history. Those that went on
/// beside it say nothing about it.
fn is_followed(ended: &AgentStatus, others: &[&AgentStatus], now_ms: u64) -> bool {
    let is_old = now_ms.saturating_sub(ended.last_activity_ms) >= ENDED_SHOWN;
    others
        .iter()
        // One that was never asked anything has not taken over.
        .filter(|other| other.parent_id.is_none() && other.state != AgentState::Idle)
        .any(|other| {
            let went_on = other.last_activity_ms > ended.last_activity_ms;
            (other.created_at_ms).map_or(is_old && went_on, |began| began > ended.last_activity_ms)
        })
}

/// The agents of one machine with how much each matters now, the most first, and the newest first
/// among those that matter as much. `now_ms` is by the machine's clock.
pub fn by_relevance(agents: &[AgentStatus], now_ms: u64) -> Vec<(Relevance, &AgentStatus)> {
    let mut agents: Vec<_> = agents.iter().collect();
    agents.sort_by_key(|agent| Reverse(agent.last_activity_ms));
    let is_busy = |agent: &AgentStatus| agent.state.is_busy() && !waits(agent);
    // An agent that ended while those that it began go on has not left the machine without work.
    let mut stands_in = !(agents.iter()).any(|agent| agent.parent_id.is_none() && is_busy(agent));
    let newest = (agents.iter())
        .find(|agent| agent.parent_id.is_none())
        .map(|agent| agent.session_id);
    let mut weighed: Vec<_> = (agents.iter())
        .map(|agent| {
            let counts =
                agent.parent_id.is_none() || is_busy(agent) && std::mem::take(&mut stands_in);
            let relevance = match &agent.state {
                AgentState::NeedsAnswer { .. } => Relevance::Waits,
                // Whoever began it looks after it.
                _ if !counts => Relevance::Past,
                AgentState::Silent { .. } => Relevance::Silent,
                AgentState::Idle if newest == Some(agent.session_id) => Relevance::Unused,
                AgentState::Idle => Relevance::Past,
                state if !has_ended(state) => Relevance::Works,
                _ if is_followed(agent, &agents, now_ms) => Relevance::Past,
                _ => Relevance::Ended,
            };
            (relevance, *agent)
        })
        .collect();
    weighed.sort_by_key(|(relevance, _)| *relevance);
    weighed
}

/// Whether it asked something.
const fn waits(agent: &AgentStatus) -> bool {
    matches!(agent.state, AgentState::NeedsAnswer { .. })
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
            // Each begins right before it does its only thing.
            created_at_ms: Some(at),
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

    /// It began at that time.
    fn since(began: u64, agent: AgentStatus) -> AgentStatus {
        AgentStatus {
            created_at_ms: Some(began),
            ..agent
        }
    }

    /// When each of them did something last, with how much it matters, in their order.
    fn told(agents: &[AgentStatus]) -> Vec<(u64, Relevance)> {
        told_at(10, agents)
    }

    fn told_at(now: u64, agents: &[AgentStatus]) -> Vec<(u64, Relevance)> {
        by_relevance(agents, now)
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
    }

    #[test]
    fn what_ended_beside_another_one_is_no_history() {
        use Relevance::{Ended, Past, Works};
        for end in [failed(), limited(false), AgentState::Finished] {
            // Both began at 1, and the other one went on for longer.
            let both = [
                since(1, agent(AgentState::Working, 9)),
                since(1, agent(end, 4)),
            ];
            assert_eq!(told_at(u64::MAX, &both), [(9, Works), (4, Ended)]);
        }
        // A third one began after that. What another agent began does not count.
        let third = |of: fn(AgentState, u64) -> AgentStatus| {
            [
                since(1, agent(AgentState::Working, 9)),
                since(5, of(AgentState::Working, 8)),
                since(1, agent(failed(), 4)),
            ]
        };
        assert_eq!(told(&third(agent)), [(9, Works), (8, Works), (4, Past)]);
        assert_eq!(told(&third(begun)), [(9, Works), (4, Ended), (8, Past)]);
    }

    #[test]
    fn where_nobody_tells_when_agents_began_what_ended_is_shown_for_a_day() {
        use Relevance::{Ended, Past, Works};
        let unknown = |agent| AgentStatus {
            created_at_ms: None,
            ..agent
        };
        let agents = [
            unknown(agent(AgentState::Working, 9)),
            unknown(agent(failed(), 4)),
        ];
        assert_eq!(told_at(ENDED_SHOWN, &agents), [(9, Works), (4, Ended)]);
        assert_eq!(told_at(ENDED_SHOWN + 4, &agents), [(9, Works), (4, Past)]);
        // The newest stays.
        assert_eq!(told_at(u64::MAX, &agents[1..]), [(4, Ended)]);
    }

    #[test]
    fn whoever_waits_is_never_history() {
        use Relevance::{Ended, Past, Silent, Waits, Works};
        let silent = AgentState::Silent {
            since_ms: 2,
            tool: None,
        };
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

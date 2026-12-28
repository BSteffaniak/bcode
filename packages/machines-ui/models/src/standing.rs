//! How urgently something needs somebody.
use serde::{Deserialize, Serialize};

use crate::{AgentStatus, Doing, Life, MachineStatus, Reach};

/// The state of a machine or an agent, the most urgent first.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Standing {
    /// An agent waits for an answer.
    NeedsAnswer,
    /// The machine or the last turn of an agent failed.
    Failed,
    /// The machine runs, but does not answer.
    Unreachable,
    /// An agent does not go on because the use of its model is limited.
    Limited,
    /// An agent should work, but nothing comes from it.
    Silent,
    /// The machine cannot tell what an agent does.
    Unknown,
    /// Somebody ended the last turn of an agent.
    Interrupted,
    /// An agent is done with its turn.
    Finished,
    /// An agent works.
    Working,
    /// The machine starts or stops.
    Changing,
    /// The machine runs and has no agent.
    Idle,
    /// The machine sleeps until it is used.
    Asleep,
    /// The machine is off.
    Stopped,
}

impl Standing {
    /// Every state, the most urgent first.
    pub const ALL: [Self; 13] = [
        Self::NeedsAnswer,
        Self::Failed,
        Self::Unreachable,
        Self::Limited,
        Self::Silent,
        Self::Unknown,
        Self::Interrupted,
        Self::Finished,
        Self::Working,
        Self::Changing,
        Self::Idle,
        Self::Asleep,
        Self::Stopped,
    ];

    /// The state of an agent on a machine that answers.
    #[must_use]
    pub const fn of_agent(agent: &AgentStatus) -> Self {
        match agent.doing {
            Doing::NeedsAnswer => Self::NeedsAnswer,
            Doing::Failed => Self::Failed,
            Doing::Limited => Self::Limited,
            Doing::Silent => Self::Silent,
            Doing::Unknown => Self::Unknown,
            Doing::Interrupted => Self::Interrupted,
            Doing::Working => Self::Working,
            Doing::Finished => Self::Finished,
            Doing::Idle => Self::Idle,
        }
    }

    /// The state of a machine: its own when that keeps its agents from working, otherwise that
    /// of the agent that matters most now.
    #[must_use]
    pub fn of_machine(machine: &MachineStatus) -> Self {
        match (machine.life, &machine.reach) {
            (Life::Failed, _) => Self::Failed,
            (Life::Asleep, _) => Self::Asleep,
            (Life::Stopped, _) => Self::Stopped,
            (Life::Starting | Life::Stopping, _) => Self::Changing,
            (Life::Running, Reach::Unreachable(_)) => Self::Unreachable,
            (Life::Running, _) if !machine.asks.is_empty() => Self::NeedsAnswer,
            (Life::Running, _) => machine.leading_agent().map_or(Self::Idle, Self::of_agent),
        }
    }

    /// Whether somebody should look at it.
    #[must_use]
    pub const fn needs_somebody(self) -> bool {
        !matches!(
            self,
            Self::Working | Self::Changing | Self::Idle | Self::Asleep | Self::Stopped
        )
    }

    /// In words, short enough for a table.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::NeedsAnswer => "needs you",
            Self::Failed => "failed",
            Self::Unreachable => "no contact",
            Self::Limited => "limited",
            Self::Silent => "silent",
            Self::Unknown => "unknown",
            Self::Interrupted => "ended",
            Self::Finished => "finished",
            Self::Working => "working",
            Self::Changing => "changing",
            Self::Idle => "idle",
            Self::Asleep => "asleep",
            Self::Stopped => "stopped",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Ask, AskKind, MachineUse, Relevance};

    fn agent(doing: Doing, relevance: Relevance) -> AgentStatus {
        AgentStatus {
            doing,
            relevance,
            ..AgentStatus::default()
        }
    }

    #[test]
    fn a_machine_stands_as_the_agent_that_matters_most_while_it_can() {
        let mut machine = MachineStatus::default();
        assert_eq!(machine.standing(), Standing::Idle);
        machine.agents = vec![
            agent(Doing::Failed, Relevance::Past),
            agent(Doing::Finished, Relevance::Ended),
            agent(Doing::Working, Relevance::Works),
        ];
        assert_eq!(machine.standing(), Standing::Working);
        // It works, and somebody should look at what is done.
        assert_eq!(machine.needs(), Some(Standing::Finished));
        machine.agents.push(agent(Doing::Failed, Relevance::Ended));
        assert_eq!(machine.needs(), Some(Standing::Failed));
        assert_eq!(machine.standing(), Standing::Working);
        assert_eq!(machine.used(), MachineUse::Works);
        assert_eq!(machine.present_agents().count(), 3);
        machine.reach = Reach::Unreachable("no route".to_owned());
        assert_eq!(machine.standing(), Standing::Unreachable);
        assert!(machine.needs_somebody());
        // It worked when it was heard of last.
        assert_eq!(machine.used(), MachineUse::Unknown);
        machine.life = Life::Stopped;
        assert_eq!(machine.standing(), Standing::Stopped);
        assert_eq!(machine.used(), MachineUse::Off);
    }

    #[test]
    fn what_is_asked_about_a_machine_that_runs_needs_somebody() {
        let mut machine = MachineStatus {
            asks: vec![Ask {
                id: "size".to_owned(),
                kind: AskKind::Other {
                    text: "more memory?".to_owned(),
                },
            }],
            ..MachineStatus::default()
        };
        assert_eq!(machine.standing(), Standing::NeedsAnswer);
        machine.agents = vec![agent(Doing::Working, Relevance::Works)];
        assert_eq!(machine.needs(), Some(Standing::NeedsAnswer));
        // Nothing is held up by it there.
        machine.life = Life::Stopped;
        assert_eq!(machine.standing(), Standing::Stopped);
        assert!(!machine.needs_somebody());
    }

    #[test]
    fn only_what_is_not_history_needs_somebody() {
        for (doing, relevance, needs) in [
            (Doing::NeedsAnswer, Relevance::Waits, true),
            (Doing::Failed, Relevance::Ended, true),
            (Doing::Finished, Relevance::Ended, true),
            (Doing::Failed, Relevance::Past, false),
            // It goes on by itself, or somebody has to go on with it.
            (Doing::Limited, Relevance::Works, false),
            (Doing::Limited, Relevance::Ended, true),
            (Doing::Idle, Relevance::Unused, false),
        ] {
            let machine = MachineStatus {
                agents: vec![agent(doing, relevance)],
                ..MachineStatus::default()
            };
            assert_eq!(machine.needs_somebody(), needs, "{doing:?} {relevance:?}");
        }
    }

    #[test]
    fn one_that_was_not_heard_of_yet_is_not_without_work() {
        let mut machine = MachineStatus::default();
        assert_eq!(machine.used(), MachineUse::Unknown);
        machine.reach = Reach::Reached;
        assert_eq!(machine.used(), MachineUse::WithoutWork);
        machine.agents_unknown = true;
        assert_eq!(machine.used(), MachineUse::Unknown);
        machine.agents_unknown = false;
        machine.agents = vec![
            agent(Doing::Finished, Relevance::Ended),
            agent(Doing::Unknown, Relevance::Past),
        ];
        assert_eq!(machine.used(), MachineUse::Unknown, "that one may work");
        machine.agents.push(agent(Doing::Working, Relevance::Works));
        assert_eq!(machine.used(), MachineUse::Works);
        machine.agents.clear();
        machine.life = Life::Starting;
        assert_eq!(machine.used(), MachineUse::WithoutWork);
    }

    #[test]
    fn those_that_need_somebody_come_first() {
        let mut sorted = Standing::ALL;
        sorted.sort();
        assert_eq!(sorted, Standing::ALL);
        let first_other = Standing::ALL
            .iter()
            .position(|standing| !standing.needs_somebody());
        let last_needing = Standing::ALL
            .iter()
            .rposition(|standing| standing.needs_somebody());
        assert!(last_needing < first_other);
    }
}

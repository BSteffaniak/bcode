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
    /// of its most urgent agent.
    #[must_use]
    pub fn of_machine(machine: &MachineStatus) -> Self {
        match (machine.life, &machine.reach) {
            (Life::Failed, _) => Self::Failed,
            (Life::Asleep, _) => Self::Asleep,
            (Life::Stopped, _) => Self::Stopped,
            (Life::Starting | Life::Stopping, _) => Self::Changing,
            (Life::Running, Reach::Unreachable(_)) => Self::Unreachable,
            (Life::Running, _) => machine
                .agents
                .iter()
                .map(Self::of_agent)
                .min()
                .unwrap_or(Self::Idle),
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

    #[test]
    fn a_machine_stands_as_its_most_urgent_agent_while_it_can() {
        let agent = |doing| AgentStatus {
            doing,
            ..AgentStatus::default()
        };
        let mut machine = MachineStatus::default();
        assert_eq!(machine.standing(), Standing::Idle);
        machine.agents = vec![agent(Doing::Working), agent(Doing::NeedsAnswer)];
        assert_eq!(machine.standing(), Standing::NeedsAnswer);
        assert_eq!(
            machine.leading_agent().map(|agent| agent.doing),
            Some(Doing::NeedsAnswer)
        );
        machine.reach = Reach::Unreachable("no route".to_owned());
        assert_eq!(machine.standing(), Standing::Unreachable);
        machine.life = Life::Stopped;
        assert_eq!(machine.standing(), Standing::Stopped);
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

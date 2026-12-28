//! In which words it is told what matters now of the agents of a machine, and whether it is used.
use serde::{Deserialize, Serialize};

/// How much an agent matters now, the most first.
#[derive(
    Clone, Copy, Debug, Default, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize,
)]
#[serde(rename_all = "snake_case")]
pub enum Relevance {
    /// It waits for somebody, however long already.
    Waits,
    /// It works, but has given no sign of it for long, so that somebody should look.
    Silent,
    /// It works.
    Works,
    /// Its turn is over, and no agent that began later followed it.
    #[default]
    Ended,
    /// It is the newest, and was never asked to do anything.
    Unused,
    /// It is history: an agent that began later followed it, or whoever began it looks after it.
    Past,
}

/// Whether a machine is used.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MachineUse {
    /// An agent works on it.
    Works,
    /// It is on, and no agent works.
    WithoutWork,
    /// It is not on.
    Off,
    /// It is on, and nobody can tell whether an agent works.
    Unknown,
}

impl MachineUse {
    /// All of them, in the order in which they are counted.
    pub const ALL: [Self; 4] = [Self::Works, Self::WithoutWork, Self::Off, Self::Unknown];

    /// Of a machine that is on, or not, with these agents. `tells_all` is whether it
    /// told of every agent, and what each does.
    #[must_use]
    pub fn of(is_on: bool, agents: impl IntoIterator<Item = Relevance>, tells_all: bool) -> Self {
        if !is_on {
            Self::Off
        } else if (agents.into_iter())
            .any(|agent| matches!(agent, Relevance::Works | Relevance::Silent))
        {
            Self::Works
        } else if tells_all {
            Self::WithoutWork
        } else {
            Self::Unknown
        }
    }

    /// In words, after a number of machines.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Works => "working",
            Self::WithoutWork => "on without work",
            Self::Off => "off",
            Self::Unknown => "not known",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn work_is_told_apart_from_being_on() {
        let of = |is_on, agents: &[Relevance], tells_all| {
            MachineUse::of(is_on, agents.iter().copied(), tells_all)
        };
        let both = [Relevance::Waits, Relevance::Works];
        assert_eq!(of(true, &both, false), MachineUse::Works);
        assert_eq!(of(true, &both[..1], true), MachineUse::WithoutWork);
        assert_eq!(of(true, &[Relevance::Silent], true), MachineUse::Works);
        assert_eq!(of(true, &[], false), MachineUse::Unknown);
        assert_eq!(of(false, &both, true), MachineUse::Off);
    }
}

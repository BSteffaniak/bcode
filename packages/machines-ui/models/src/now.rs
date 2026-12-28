//! What matters now of the agents of a machine. The panel goes by this, and commands can too, as it
//! knows no contract.
use serde::{Deserialize, Serialize};

/// How the last turn of an agent stands, as far as that decides what matters.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Turn {
    /// It goes on once somebody does something.
    Waits,
    /// It should go on by itself, but has given no sign of it for long.
    Silent,
    /// It goes on by itself.
    Works,
    /// It is over, however it ended. One of which nobody can tell is taken for that too: it matters
    /// for as long as no newer one followed.
    Ended,
    /// There was none.
    None,
}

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
    /// Its turn is over, and no newer agent followed it.
    #[default]
    Ended,
    /// It is the newest, and was never asked to do anything.
    Unused,
    /// It is history: a newer agent followed it, or whoever began it looks after it.
    Past,
}

/// How much each of these agents of one machine matters now. They come newest first, each with
/// whether another agent began it.
#[must_use]
pub fn relevance(newest_first: &[(Turn, bool)]) -> Vec<Relevance> {
    let mut of_people = newest_first.iter().filter(|(_, begun)| !begun);
    // An agent that ended while those that it began go on has not left the machine without work.
    let mut stands_in = !of_people.any(|(turn, _)| matches!(turn, Turn::Works | Turn::Silent));
    let mut is_newest = true;
    let mut followed = false;
    let relevances = newest_first
        .iter()
        .map(|(turn, begun)| match (turn, begun) {
            (Turn::Waits, false) => {
                is_newest = false;
                followed = true;
                Relevance::Waits
            }
            (Turn::Silent, false) => {
                is_newest = false;
                followed = true;
                Relevance::Silent
            }
            (Turn::Works, false) => {
                is_newest = false;
                followed = true;
                Relevance::Works
            }
            (Turn::Ended, false) => {
                is_newest = false;
                if std::mem::replace(&mut followed, true) {
                    Relevance::Past
                } else {
                    Relevance::Ended
                }
            }
            (Turn::None, false) => {
                if std::mem::take(&mut is_newest) {
                    Relevance::Unused
                } else {
                    Relevance::Past
                }
            }
            (Turn::Waits, true) => Relevance::Waits,
            (Turn::Works, true) if std::mem::take(&mut stands_in) => Relevance::Works,
            (Turn::Silent, true) if std::mem::take(&mut stands_in) => Relevance::Silent,
            (_, true) => Relevance::Past,
        });
    relevances.collect()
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

    /// Of a machine that is on, or not, with these agents. `tells_all` is whether there is no agent
    /// that it did not tell of.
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

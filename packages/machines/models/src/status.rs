//! What machines and the agents on them do now: the output of `bcode machine status --json`.
//!
//! # Compatibility
//!
//! [`MachinesStatus`] and [`MachineLook`] carry [`MACHINE_STATUS_VERSION`]. Fields may be added
//! with defaults within a version. Removing or changing the meaning of a field, or adding a variant
//! to an enum, needs a new version. Whoever reads one refuses a version it does not know.
//!
//! All times are milliseconds since the UNIX epoch, except those of [`Machine`], which are the
//! provider contract's seconds.

use crate::{Machine, MachineAllowance};
use bcode_session_models::SessionId;
use serde::{Deserialize, Serialize};

/// Version of [`MachinesStatus`], [`MachineLook`] and the types they contain.
pub const MACHINE_STATUS_VERSION: u32 = 1;

/// Several machines, as one question for their state found them.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MachinesStatus {
    /// [`MACHINE_STATUS_VERSION`].
    pub version: u32,
    /// When the question was answered.
    pub observed_at_ms: u64,
    /// The machines that were asked for, those that need somebody first.
    pub machines: Vec<MachineStatus>,
    /// What is left at the providers that can tell.
    #[serde(default)]
    pub allowances: Vec<ProviderAllowance>,
    /// Why machines may be missing, one line for each reason. Empty when all are there.
    #[serde(default)]
    pub problems: Vec<String>,
}

/// One machine.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MachineStatus {
    /// Short name of its provider.
    pub provider: String,
    /// Kind of machine, from the configuration, when this computer knows it.
    #[serde(default)]
    pub profile: Option<String>,
    /// What the provider says now, with the time at which it stops.
    pub machine: Machine,
    /// The last look at what is on it. It may be old: see [`MachineLook::observed_at_ms`]. Absent
    /// when nobody has looked yet.
    #[serde(default)]
    pub look: Option<MachineLook>,
    /// Why there is no newer look. Absent when [`Self::look`] is of now.
    #[serde(default)]
    pub problem: Option<String>,
}

/// What was found on a machine at one time.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MachineLook {
    /// [`MACHINE_STATUS_VERSION`].
    pub version: u32,
    /// When it was found.
    pub observed_at_ms: u64,
    /// Disk, memory and load.
    #[serde(default)]
    pub resources: MachineResources,
    /// The Git checkouts in the home directory.
    #[serde(default)]
    pub checkouts: Vec<CheckoutStatus>,
    /// The sessions, most recently used first: the newest ones, and every one that needs an answer.
    #[serde(default)]
    pub agents: Vec<AgentStatus>,
    /// Whether agents may work there that it did not tell of. A machine without Bcode has none.
    #[serde(default)]
    pub agents_unknown: bool,
    /// What could not be found out, one line for each. Empty when the look is whole.
    #[serde(default)]
    pub problems: Vec<String>,
}

/// Disk, memory and load of a machine. What it could not tell is absent.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MachineResources {
    /// Size of the disk with the home directory.
    #[serde(default)]
    pub disk_total_bytes: Option<u64>,
    /// What is free of it.
    #[serde(default)]
    pub disk_free_bytes: Option<u64>,
    /// Size of the memory.
    #[serde(default)]
    pub memory_total_bytes: Option<u64>,
    /// What programs can still get of it.
    #[serde(default)]
    pub memory_free_bytes: Option<u64>,
    /// Programs that ran or wanted to run during the last minute, on average, in hundredths.
    #[serde(default)]
    pub load_hundredths: Option<u64>,
    /// Its processors.
    #[serde(default)]
    pub processors: Option<u32>,
}

/// One Git checkout.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckoutStatus {
    /// Where it is in the home directory.
    pub directory: String,
    /// The branch, unless none is checked out.
    #[serde(default)]
    pub branch: Option<String>,
    /// Files with changes that are not committed, new ones included.
    pub uncommitted_files: u64,
    /// Commits that no remote has, on any branch.
    pub unpushed_commits: u64,
    /// Stashes.
    #[serde(default)]
    pub stashes: u64,
    /// The open pull request of the branch, when the machine can tell.
    #[serde(default)]
    pub pull_request: Option<PullRequestStatus>,
}

/// A pull request.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PullRequestStatus {
    /// Its number.
    pub number: u64,
    /// Its page.
    pub url: String,
}

/// One session, with the agent that works in it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentStatus {
    /// The session.
    pub session_id: SessionId,
    /// The session that began it, if one did.
    #[serde(default)]
    pub parent_id: Option<SessionId>,
    /// Its title.
    #[serde(default)]
    pub title: Option<String>,
    /// The directory it works in.
    #[serde(default)]
    pub directory: Option<String>,
    /// What it does.
    pub state: AgentState,
    /// When it last did something, by the machine's clock.
    pub last_activity_ms: u64,
    /// The beginning of what the agent said last.
    #[serde(default)]
    pub last_text: Option<String>,
    /// The harness it runs in. Absent for Bcode's own agent.
    #[serde(default)]
    pub harness: Option<String>,
    /// Its model.
    #[serde(default)]
    pub model: Option<String>,
    /// Messages that wait for its turn to end.
    #[serde(default)]
    pub queued_messages: u32,
}

/// What an agent does.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum AgentState {
    /// It asked something and goes on when that is answered.
    NeedsAnswer {
        /// What it asked. Empty when the machine only knows that it waits.
        asks: Vec<AgentAsk>,
    },
    /// Its last turn ended with an error.
    Failed {
        /// What went wrong, when it is known.
        reason: Option<String>,
    },
    /// Its last turn ended, or waits, because the use of its model is limited.
    UsageLimit {
        /// What the limit is, when it is known.
        reason: Option<String>,
        /// When the limit ends, when it is known.
        until_ms: Option<u64>,
    },
    /// It works, but has given no sign of it for long.
    Silent {
        /// Since when.
        since_ms: u64,
    },
    /// It works.
    Working,
    /// Somebody ended its last turn.
    Interrupted,
    /// Its last turn is done.
    Finished,
    /// It was never asked to do anything.
    Idle,
    /// The machine cannot tell.
    Unknown,
}

impl AgentState {
    /// How urgently it needs somebody, the most urgent first. The order in which agents are shown.
    #[must_use]
    pub const fn urgency(&self) -> u8 {
        match self {
            Self::NeedsAnswer { .. } => 0,
            Self::Failed { .. } => 1,
            Self::UsageLimit { .. } => 2,
            Self::Silent { .. } => 3,
            Self::Unknown => 4,
            Self::Interrupted => 5,
            Self::Finished => 6,
            Self::Working => 7,
            Self::Idle => 8,
        }
    }

    /// Whether it does not go on without somebody although it is not done.
    #[must_use]
    pub const fn needs_somebody(&self) -> bool {
        matches!(
            self,
            Self::NeedsAnswer { .. }
                | Self::Failed { .. }
                | Self::UsageLimit { .. }
                | Self::Silent { .. }
        )
    }

    /// Whether it is in the middle of a turn.
    #[must_use]
    pub const fn is_busy(&self) -> bool {
        matches!(
            self,
            Self::Working | Self::Silent { .. } | Self::NeedsAnswer { .. }
        )
    }
}

/// Something that an agent asked.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentAsk {
    /// What `bcode machine answer` and, on the machine, `bcode permission` or `bcode interaction`
    /// name it by.
    pub id: String,
    /// What kind of answer it needs.
    pub kind: AgentAskKind,
    /// The question, or what it wants to do, in one line.
    pub text: String,
}

/// What kind of answer an agent needs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentAskKind {
    /// Yes or no, to something it wants to do.
    Permission,
    /// An answer to a question.
    Question,
}

/// What is left at one provider.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ProviderAllowance {
    /// Short name of the provider.
    pub provider: String,
    /// What it told.
    pub allowance: MachineAllowance,
}

impl MachineAllowance {
    /// How many hours what is left lasts at the present rate. Absent when nothing is used now, or
    /// when that is not known.
    #[must_use]
    pub fn hours_left(&self) -> Option<f64> {
        self.used_per_hour
            .filter(|used| *used > 0.0)
            .map(|used| (self.left / used).max(0.0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn those_that_need_somebody_come_first() {
        let needing = [
            AgentState::NeedsAnswer { asks: Vec::new() },
            AgentState::Failed { reason: None },
            AgentState::UsageLimit {
                reason: None,
                until_ms: None,
            },
            AgentState::Silent { since_ms: 0 },
        ];
        let others = [
            AgentState::Unknown,
            AgentState::Interrupted,
            AgentState::Finished,
            AgentState::Working,
            AgentState::Idle,
        ];
        assert!(needing.iter().all(AgentState::needs_somebody));
        assert!(!others.iter().any(AgentState::needs_somebody));
        let urgency: Vec<_> = needing
            .iter()
            .chain(&others)
            .map(AgentState::urgency)
            .collect();
        assert!(urgency.is_sorted());
    }

    #[test]
    fn what_is_left_lasts_as_long_as_the_present_rate_lets_it() {
        let mut allowance = MachineAllowance {
            left: 30.0,
            unit: "hours".to_owned(),
            used_per_hour: Some(12.0),
            renews_at: None,
        };
        assert_eq!(allowance.hours_left(), Some(2.5));
        for unknown in [None, Some(0.0)] {
            allowance.used_per_hour = unknown;
            assert_eq!(allowance.hours_left(), None);
        }
    }
}

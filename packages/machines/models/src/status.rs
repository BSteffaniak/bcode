//! What machines and the agents on them do now: the output of `bcode machine status --json`, and of
//! `wait` and `answer` with `--json`.
//!
//! # Compatibility
//!
//! [`MachinesStatus`], [`MachineLook`], [`MachinesWaited`] and [`MachinesAsks`] carry
//! [`MACHINE_STATUS_VERSION`]. Fields may be added
//! with defaults within a version. Removing or changing the meaning of a field, or adding a variant
//! to an enum, needs a new version. Whoever reads one refuses a version it does not know.
//!
//! All times are milliseconds since the UNIX epoch, except those of [`Machine`], which are the
//! provider contract's seconds.

use crate::{Machine, MachineAllowance, runs::Run};
use bcode_session_models::SessionId;
use serde::{Deserialize, Serialize};

/// Version of [`MachinesStatus`], [`MachineLook`], [`MachinesWaited`], [`MachinesAsks`] and the types
/// they contain.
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
    /// The commands that this computer runs on these machines or that wait for one, the latest first. Of all
    /// machines when none was named.
    #[serde(default)]
    pub runs: Vec<Run>,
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
    /// Whether it sleeps rather than being off: it is kept, costs little, and wakes when it is used.
    /// [`Machine::state`] is `stopped` then. Nobody looks at it, which would wake it.
    #[serde(default)]
    pub asleep: bool,
    /// UNIX-seconds time until which the disk of a stopped machine is kept at least, when the
    /// provider deletes it some day.
    #[serde(default)]
    pub kept_until: Option<u64>,
    /// What it has too little of, memory or disk, with how much there really is, and what is done or
    /// can be done about that, in one sentence. Also while it gets another size.
    #[serde(default)]
    pub short: Option<String>,
    /// Which commands keep it from being stopped while nobody uses it, and for how long, in one
    /// sentence.
    #[serde(default)]
    pub kept_on: Option<String>,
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
    /// Whether there may be more checkouts, with work that is nowhere else.
    #[serde(default)]
    pub checkouts_unknown: bool,
    /// The sessions, most recently used first: the newest ones, and every one that needs an answer.
    #[serde(default)]
    pub agents: Vec<AgentStatus>,
    /// Whether agents may work there that it did not tell of, or told of in a way that is not
    /// understood here. A machine without Bcode has none.
    #[serde(default)]
    pub agents_unknown: bool,
    /// For how many seconds each command of `bcode machine run` has run that still does.
    #[serde(default)]
    pub commands: Vec<u64>,
    /// Layers still running when this machine was checked.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub running_layers: Vec<String>,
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
    /// Whether Git could not tell all of it, as when it took too long. What is counted here is then
    /// the least there is.
    #[serde(default)]
    pub unread: bool,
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
    /// When it began, by the machine's clock. Absent when its Bcode does not tell.
    #[serde(default)]
    pub created_at_ms: Option<u64>,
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
    /// The use of its model is limited.
    UsageLimit {
        /// What the limit is, when it is known.
        reason: Option<String>,
        /// When the limit ends, when it is known.
        until_ms: Option<u64>,
        /// Whether it goes on by itself then. Otherwise its turn is over, and somebody has to go on
        /// with it.
        #[serde(default)]
        goes_on: bool,
    },
    /// It works, but has given no sign of it for long.
    Silent {
        /// A tool whose start has not been confirmed, when known.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tool: Option<String>,
        /// Since when.
        since_ms: u64,
    },
    /// It works.
    Working,
    /// Somebody ended its last turn.
    Interrupted,
    /// Its last turn is done.
    Finished,
    /// It does nothing, and the machine cannot tell how its last turn ended.
    Ended,
    /// It was never asked to do anything.
    Idle,
    /// The machine cannot tell. It may be working.
    Unknown,
}

impl AgentState {
    /// How urgently it needs somebody, the most urgent first. The order in which agents are shown.
    #[must_use]
    pub const fn urgency(&self) -> u8 {
        match self {
            Self::NeedsAnswer { .. } => 0,
            Self::Failed { .. } => 1,
            Self::UsageLimit { goes_on: false, .. } => 2,
            Self::Silent { .. } => 3,
            Self::Unknown => 4,
            Self::Interrupted => 5,
            Self::Finished => 6,
            Self::Ended => 7,
            Self::Working | Self::UsageLimit { goes_on: true, .. } => 8,
            Self::Idle => 9,
        }
    }

    /// Whether it does not go on without somebody although it is not done.
    #[must_use]
    pub const fn needs_somebody(&self) -> bool {
        matches!(
            self,
            Self::NeedsAnswer { .. }
                | Self::Failed { .. }
                | Self::UsageLimit { goes_on: false, .. }
                | Self::Silent { .. }
        )
    }

    /// Whether it is in the middle of a turn, which stopping its machine would end.
    #[must_use]
    pub const fn is_busy(&self) -> bool {
        matches!(
            self,
            Self::Working
                | Self::Silent { .. }
                | Self::NeedsAnswer { .. }
                | Self::UsageLimit { goes_on: true, .. }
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

/// What waiting for agents came to: the output of `bcode machine wait --json`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MachinesWaited {
    /// [`MACHINE_STATUS_VERSION`].
    pub version: u32,
    /// When waiting ended.
    pub observed_at_ms: u64,
    /// Why it ended.
    pub outcome: WaitOutcome,
    /// What happened, the most urgent first. When nothing works, the newest agent of each machine as
    /// it is.
    #[serde(default)]
    pub events: Vec<MachineEvent>,
    /// What could not be found out, one line for each. Empty when nothing is missing.
    #[serde(default)]
    pub problems: Vec<String>,
}

/// Why waiting for agents ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WaitOutcome {
    /// Something happened: see [`MachinesWaited::events`].
    Happened,
    /// No agent works, so that there is nothing to wait for.
    NothingWorks,
    /// No agent is known to work, and of some machines nobody can tell.
    Unknown,
    /// The time is up.
    TimeIsUp,
}

/// Something that happened to an agent or to its machine.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MachineEvent {
    /// Name of the machine.
    pub machine: String,
    /// Short name of its provider.
    pub provider: String,
    /// What the agent does now. Absent when the machine itself ended while its agent worked.
    #[serde(default)]
    pub agent: Option<AgentStatus>,
    /// What happened to the machine, when that is what happened.
    #[serde(default)]
    pub problem: Option<String>,
}

/// What agents ask, and Bcode of their machines: the output of `bcode machine answer --json`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MachinesAsks {
    /// [`MACHINE_STATUS_VERSION`].
    pub version: u32,
    /// When the question was answered.
    pub observed_at_ms: u64,
    /// All that is asked.
    pub asks: Vec<MachineAsk>,
    /// Why more may be asked, one line for each reason. Empty when all of it is here.
    #[serde(default)]
    pub problems: Vec<String>,
}

/// Something that is asked, with where.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MachineAsk {
    /// Name of the machine.
    pub machine: String,
    /// Short name of its provider.
    pub provider: String,
    /// The session whose agent asked. Absent when Bcode asks about the machine itself, as for another
    /// size.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<SessionId>,
    /// What is asked. Absent when only the agent's own window can show and answer it: open the
    /// session there.
    #[serde(default)]
    pub ask: Option<AgentAsk>,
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
                goes_on: false,
            },
            AgentState::Silent {
                since_ms: 0,
                tool: None,
            },
        ];
        let others = [
            AgentState::Unknown,
            AgentState::Interrupted,
            AgentState::Finished,
            AgentState::Ended,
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
        let mut limited = AgentState::UsageLimit {
            reason: None,
            until_ms: None,
            goes_on: true,
        };
        assert!(limited.is_busy() && !limited.needs_somebody());
        assert_eq!(limited.urgency(), AgentState::Working.urgency());
        // As it was written before anybody could tell.
        limited = serde_json::from_str(r#"{"state":"usage_limit"}"#).expect("state");
        assert!(!limited.is_busy() && limited.needs_somebody());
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

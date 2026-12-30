//! One snapshot of the machines, their agents and the providers.
use serde::{Deserialize, Serialize};

use crate::{Abilities, Ability, MachineUse, Relevance, Standing};

/// Which machine is meant.
#[derive(Clone, Debug, Default, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
pub struct MachineKey {
    /// Identifier of its provider.
    pub provider: String,
    /// The provider's identifier of it.
    pub id: String,
}

/// Which session on which machine is meant.
#[derive(Clone, Debug, Default, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
pub struct SessionKey {
    /// The machine.
    pub machine: MachineKey,
    /// Its session.
    pub session: String,
}

/// Every machine and provider, as last seen.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub struct Fleet {
    /// The machines, in no particular order.
    pub machines: Vec<MachineStatus>,
    /// The enabled providers.
    pub providers: Vec<ProviderStatus>,
    /// When this was looked up.
    pub observed_at: u64,
}

impl Fleet {
    /// The provider with this identifier.
    #[must_use]
    pub fn provider(&self, id: &str) -> Option<&ProviderStatus> {
        self.providers.iter().find(|provider| provider.id == id)
    }

    /// Why the provider of a machine cannot do this with it, if it cannot.
    #[must_use]
    pub fn refusal(&self, machine: &MachineKey, ability: Ability) -> Option<&str> {
        self.provider(&machine.provider)?.abilities.refusal(ability)
    }

    /// The machine of this key.
    #[must_use]
    pub fn machine(&self, key: &MachineKey) -> Option<&MachineStatus> {
        self.machines.iter().find(|machine| machine.key == *key)
    }
}

/// Whether a provider can be used.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case", tag = "state", content = "reason")]
pub enum ProviderState {
    /// It answers.
    Ready,
    /// The user never set it up. The text tells how.
    NotSetUp(String),
    /// It is set up and fails.
    Failing(String),
}

/// One provider of machines.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct ProviderStatus {
    /// Identifier, as in [`MachineKey::provider`].
    pub id: String,
    /// How it is called.
    pub name: String,
    /// Whether it can be used.
    pub state: ProviderState,
    /// It cannot be used only because nobody is signed in, and a sign-in is offered.
    #[serde(default)]
    pub lacks_sign_in: bool,
    /// Its machines are computers that the user already had, so it creates none.
    pub existing: bool,
    /// What is left there, where it tells that.
    pub allowance: Option<Allowance>,
    /// What it can do.
    #[serde(default)]
    pub abilities: Abilities,
}

/// What can still be used at a provider.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub struct Allowance {
    /// How much is left.
    pub left: f64,
    /// What it is counted in, such as `hours` or `USD`.
    pub unit: String,
    /// How much of it is used in an hour now, when that is known.
    #[serde(default)]
    pub per_hour: Option<f64>,
    /// Hours that this lasts when everything goes on as now. Nothing when nothing is used now, or
    /// when that is not known.
    pub lasts: Option<f64>,
    /// When it is filled up again.
    pub renews_at: Option<u64>,
}

/// Where a machine is in its life.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Life {
    /// It is being made or started.
    Starting,
    /// It runs.
    #[default]
    Running,
    /// It is being stopped.
    Stopping,
    /// It costs little and wakes when it is used. Looking at it does not wake it.
    Asleep,
    /// It is off. Its disk is kept.
    Stopped,
    /// The provider says it failed.
    Failed,
}

impl Life {
    /// Whether nothing runs there and the disk is kept.
    #[must_use]
    pub const fn is_off(self) -> bool {
        matches!(self, Self::Asleep | Self::Stopped)
    }
}

/// What a machine that is off waits for, after which it starts by itself.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum OffUntil {
    /// The usage limit that its agents wait for is reset.
    LimitReset,
    /// Somebody uses it. It was stopped as nobody did.
    Used,
}

/// Whether the machine itself answered.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case", tag = "state", content = "reason")]
pub enum Reach {
    /// It was not asked yet, or cannot be asked because it does not run.
    #[default]
    Unasked,
    /// It answered.
    Reached,
    /// It did not answer. What is shown of it is what was known before.
    Unreachable(String),
}

/// One machine.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct MachineStatus {
    /// Which one it is.
    pub key: MachineKey,
    /// Its name.
    pub name: String,
    /// Where it is in its life.
    pub life: Life,
    /// What the provider says about that.
    pub detail: Option<String>,
    /// When it stops by itself.
    pub stops_at: Option<u64>,
    /// Until when its disk is kept while it is off, where that ends.
    #[serde(default)]
    pub kept_until: Option<u64>,
    /// Why it is still there although nobody needs it, if so.
    #[serde(default)]
    pub needless: Option<String>,
    /// What it waits for while it is off, when it starts by itself after that.
    #[serde(default)]
    pub off_until: Option<OffUntil>,
    /// The provider's name for its size.
    pub size: Option<String>,
    /// What it is part of at its provider.
    pub project: Option<String>,
    /// The repository it was made for.
    pub repository: Option<String>,
    /// Kind of machine.
    pub profile: Option<String>,
    /// What it is made of.
    pub layers: Vec<String>,
    /// The user already had it, so that deleting it only takes it off the list.
    pub existing: bool,
    /// Whether it answered.
    pub reach: Reach,
    /// When it was last looked at, if it is not looked at again so that it can fall asleep.
    #[serde(default)]
    pub left_alone_since: Option<u64>,
    /// Why its provider wants it left alone while nobody asks for it, if so.
    #[serde(default)]
    pub left_alone: Option<String>,
    /// What is asked about the machine itself, also while it is off or has no agent. Its answer names no
    /// session.
    #[serde(default)]
    pub asks: Vec<Ask>,
    /// Its agents, those that matter most now first.
    pub agents: Vec<AgentStatus>,
    /// Whether there may be others that it did not tell of, or that it cannot tell what they do.
    #[serde(default)]
    pub agents_unknown: bool,
    /// The commands that this computer runs there, or that wait for it, the latest first.
    #[serde(default)]
    pub commands: Vec<RemoteCommand>,
    /// Its Git checkouts.
    pub checkouts: Vec<Checkout>,
    /// Whether there may be others that could not be looked at.
    #[serde(default)]
    pub checkouts_unknown: bool,
    /// What it uses now.
    pub usage: Option<Usage>,
    /// What it used, oldest first.
    pub history: Vec<Sample>,
}

/// A command that this computer runs on a machine.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct RemoteCommand {
    /// What it is called in `bcode machine runs`.
    pub id: String,
    /// The beginning of its command line.
    pub line: String,
    /// How it is, in a word or two.
    pub state: String,
    /// Since when it runs, or waits.
    pub since: u64,
    /// The session here that began it, if not a person.
    pub session: Option<String>,
    /// What else there is to know, such as why it waits.
    pub detail: Option<String>,
}

impl MachineStatus {
    /// Its own state when that keeps its agents from working, and otherwise that of
    /// [`Self::leading_agent`].
    #[must_use]
    pub fn standing(&self) -> Standing {
        Standing::of_machine(self)
    }

    /// The agent that matters most now.
    #[must_use]
    pub fn leading_agent(&self) -> Option<&AgentStatus> {
        self.agents.iter().min_by_key(|agent| agent.relevance)
    }

    /// The agents that are not history.
    pub fn present_agents(&self) -> impl Iterator<Item = &AgentStatus> {
        self.agents.iter().filter(|agent| !agent.is_past())
    }

    /// Why somebody should look at it: the most urgent state of itself or of an agent that is not
    /// history, also while another agent works.
    #[must_use]
    pub fn needs(&self) -> Option<Standing> {
        match (self.life, &self.reach) {
            (Life::Running, Reach::Unasked | Reach::Reached) => (self.agents.iter())
                .filter(|agent| agent.needs_somebody())
                .map(Standing::of_agent)
                .chain((!self.asks.is_empty()).then_some(Standing::NeedsAnswer))
                .min(),
            _ => Some(self.standing()).filter(|standing| standing.needs_somebody()),
        }
    }

    /// Whether somebody should look at it.
    #[must_use]
    pub fn needs_somebody(&self) -> bool {
        self.needs().is_some()
    }

    /// Whether an agent works on it.
    #[must_use]
    pub fn used(&self) -> MachineUse {
        let answers = !matches!(self.reach, Reach::Unreachable(_));
        // Until it is asked, what was known of it before counts.
        let asked = self.reach != Reach::Unasked || !self.agents.is_empty();
        let tells_all =
            !self.agents_unknown && (self.agents.iter()).all(|agent| agent.doing != Doing::Unknown);
        MachineUse::of(
            !self.life.is_off() && self.life != Life::Failed,
            (self.agents.iter())
                .filter(|_| answers)
                .map(|agent| agent.relevance),
            self.life != Life::Running || answers && asked && tells_all,
        )
    }

    /// The agent of a session.
    #[must_use]
    pub fn agent(&self, session: &str) -> Option<&AgentStatus> {
        self.agents.iter().find(|agent| agent.id == session)
    }
}

/// What an agent does.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Doing {
    /// It asked something or needs a permission.
    NeedsAnswer,
    /// Its last turn failed.
    Failed,
    /// The use of its model is limited, so it does not go on.
    Limited,
    /// It should work, but nothing has come from it for a while.
    Silent,
    /// It works.
    Working,
    /// Somebody ended its last turn.
    Interrupted,
    /// Its turn is over.
    #[default]
    Finished,
    /// It was never asked to do anything.
    Idle,
    /// The machine cannot tell.
    Unknown,
}

impl Doing {
    /// Whether the agent is in the middle of a turn.
    #[must_use]
    pub const fn is_busy(self) -> bool {
        matches!(self, Self::Working | Self::Silent | Self::NeedsAnswer)
    }
}

/// One agent, which is one session on a machine.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct AgentStatus {
    /// Identifier of the session.
    pub id: String,
    /// Title of the session.
    pub title: String,
    /// Harness, unless it is Bcode's own agent.
    pub harness: Option<String>,
    /// Model.
    pub model: Option<String>,
    /// Where it works.
    pub directory: Option<String>,
    /// The branch checked out there.
    pub branch: Option<String>,
    /// What it does.
    pub doing: Doing,
    /// How much that matters now, beside the other agents of its machine.
    #[serde(default)]
    pub relevance: Relevance,
    /// The same in words, such as the tool it runs.
    pub activity: Option<String>,
    /// Since when it does this.
    pub since: Option<u64>,
    /// What it waits for, oldest first.
    pub asks: Vec<Ask>,
}

impl AgentStatus {
    /// Whether it is history, so that nobody has to look at it.
    #[must_use]
    pub const fn is_past(&self) -> bool {
        matches!(self.relevance, Relevance::Past)
    }

    /// Whether somebody should look at it.
    #[must_use]
    pub const fn needs_somebody(&self) -> bool {
        match self.relevance {
            Relevance::Waits | Relevance::Silent => true,
            Relevance::Ended => Standing::of_agent(self).needs_somebody(),
            Relevance::Works | Relevance::Unused | Relevance::Past => false,
        }
    }
}

/// Something an agent waits for.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Ask {
    /// Identifier of the request.
    pub id: String,
    /// What is asked.
    #[serde(flatten)]
    pub kind: AskKind,
}

/// What an agent asks.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum AskKind {
    /// It wants to use a tool.
    Permission {
        /// The tool.
        tool: String,
        /// What it would do with it.
        detail: String,
        /// Whether the answer can hold for later requests too.
        can_remember: bool,
    },
    /// It wants to know something.
    Questions {
        /// Its questions. All are answered together.
        questions: Vec<Question>,
    },
    /// Something that can only be answered in the session itself.
    Other {
        /// What it is.
        text: String,
    },
}

/// One question.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct Question {
    /// The question.
    pub text: String,
    /// Offered answers.
    pub options: Vec<Choice>,
    /// Whether several may be chosen.
    pub several: bool,
    /// Whether an answer in one's own words is taken.
    pub free: bool,
}

/// Something to choose, with what it means.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct Choice {
    /// What is sent when it is chosen.
    pub value: String,
    /// How it is shown.
    pub label: String,
    /// What it means.
    pub about: Option<String>,
}

impl Choice {
    /// A choice that is shown as it is sent.
    #[must_use]
    pub fn plain(value: impl Into<String>) -> Self {
        let value = value.into();
        Self {
            label: value.clone(),
            value,
            about: None,
        }
    }

    /// The same with what it means.
    #[must_use]
    pub fn about(mut self, about: impl Into<String>) -> Self {
        self.about = Some(about.into());
        self
    }
}

/// A Git checkout on a machine.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct Checkout {
    /// Where it is, from the home directory.
    pub path: String,
    /// Its branch.
    pub branch: Option<String>,
    /// Files with changes that are not committed.
    pub changed: u64,
    /// Commits that no remote has.
    pub unpushed: u64,
    /// Stashes.
    pub stashes: u64,
    /// Whether Git could not tell all of it, so that there may be more.
    #[serde(default)]
    pub unread: bool,
    /// Number of the open pull request of the branch.
    pub pull_request: Option<u64>,
}

impl Checkout {
    /// Whether everything in it is also somewhere else.
    #[must_use]
    pub const fn is_safe(&self) -> bool {
        self.changed == 0 && self.unpushed == 0 && self.stashes == 0 && !self.unread
    }
}

/// What a machine uses. Sizes are bytes.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct Usage {
    /// Used disk of the home directory.
    pub disk_used: u64,
    /// Size of that disk.
    pub disk_total: u64,
    /// Used memory.
    pub memory_used: u64,
    /// Memory.
    pub memory_total: u64,
    /// Load of the last minute as a percentage of its processors. May be more than 100.
    pub load: u32,
}

impl Usage {
    /// Percentage of the disk that is used.
    #[must_use]
    pub fn disk(&self) -> u8 {
        percent(self.disk_used, self.disk_total)
    }

    /// Percentage of the memory that is used.
    #[must_use]
    pub fn memory(&self) -> u8 {
        percent(self.memory_used, self.memory_total)
    }

    /// This as a point in time.
    #[must_use]
    pub fn sample(&self, at: u64) -> Sample {
        Sample {
            at,
            load: self.load,
            memory: self.memory(),
            disk: self.disk(),
        }
    }
}

fn percent(part: u64, whole: u64) -> u8 {
    if whole == 0 {
        return 0;
    }
    let share = u128::from(part) * 100 / u128::from(whole);
    u8::try_from(share.min(100)).unwrap_or(100)
}

/// What a machine used at one time, as percentages.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct Sample {
    /// When.
    pub at: u64,
    /// Load of its processors. May be more than 100.
    pub load: u32,
    /// Memory.
    pub memory: u8,
    /// Disk.
    pub disk: u8,
}

/// What can be chosen for new machines and tasks.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub struct Choices {
    /// Kinds of machines.
    pub profiles: Vec<Choice>,
    /// The kind that is used when none is named.
    pub usual_profile: Option<String>,
    /// The provider of new machines when none is named, by its identifier.
    #[serde(default)]
    pub usual_provider: Option<String>,
    /// The provider that was chosen last, where the settings name none.
    #[serde(default)]
    pub last_provider: Option<String>,
    /// What the settings say about new machines, for each kind at each provider.
    #[serde(default)]
    pub configured: Vec<Configured>,
    /// The project that the user is in, after which new machines are called.
    #[serde(default)]
    pub project: Option<String>,
    /// What can be added to a machine.
    pub layers: Vec<Choice>,
    /// Harnesses for tasks.
    pub harnesses: Vec<Choice>,
    /// Copies of disks that providers keep.
    #[serde(default)]
    pub snapshots: Vec<Snapshot>,
}

/// What the settings say about a new machine of one kind at one provider.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct Configured {
    /// Its kind, if it is of any.
    pub profile: Option<String>,
    /// The identifier of the provider.
    pub provider: String,
    /// Its size, unless that is the usual one of the provider.
    pub size: Option<String>,
    /// Hours until it stops by itself.
    pub hours: f64,
    /// Whether the provider has to be named, because the settings mean another one or none.
    pub named: bool,
}

/// A copy of a disk that a provider keeps.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct Snapshot {
    /// Who keeps it.
    pub provider: String,
    /// Its name there.
    pub name: String,
    /// Whether machines can be made from it now.
    pub ready: bool,
    /// Its age and size, or why it is not ready.
    pub about: String,
}

/// A credential that was made for machines. The secret itself is nowhere in here.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct Credential {
    /// The kind it is replaced by.
    pub kind: String,
    /// What tells it from every other one.
    pub fingerprint: String,
    /// What it is called, with its fingerprint.
    pub name: String,
    /// What became of it.
    pub state: String,
    /// Whose it is, when it was made and ends, and which machines have it.
    pub about: String,
    /// Whether it has ended for certain.
    pub ended: bool,
    /// Whether only the user can end it, on a page of its service.
    pub by_hand: bool,
    /// What stops working when it is revoked, one line each.
    pub loses: Vec<String>,
}

/// What a provider knows about the past of a machine.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct Notes {
    /// What it used up, one line each.
    pub used: Vec<String>,
    /// What was written down about it, oldest first.
    pub log: Vec<String>,
    /// What could not be found out, and why.
    pub problems: Vec<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percentages_stay_in_their_range() {
        let usage = Usage {
            disk_used: u64::MAX,
            disk_total: 1,
            memory_used: 1,
            memory_total: 0,
            load: 250,
        };
        let sample = usage.sample(7);
        assert_eq!((sample.disk, sample.memory, sample.load), (100, 0, 250));
    }
}

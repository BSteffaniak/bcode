//! Starts of machines: what is reserved for each, and what became of it.
//!
//! One file is the reservation and the record, so these cannot disagree. No service is asked while
//! the lock for all of them is held.
use super::{
    decide::WaitsFor,
    going::{SLEEPS, STOPS},
    limits::{Commitment, Costs, Later},
    size::Need,
    used::{Reading, Used},
};
use crate::{
    cli::Create,
    providers::{LIST_LIMIT, Provider, Providers, Tried},
    record::{Locked, Named, Record},
};
use bcode_machine_models::{LATE_SECONDS, Machine, MachineCreateRequest, Refused};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, fs::File, path::PathBuf, time::Duration};

const VERSION: u32 = 1;
/// How long nobody may create a machine after it was asked for, in seconds.
const CREATE_WITHIN: u64 = 300;
/// How long a service may take to show a machine in its list, in seconds since it was asked for.
const SHOWN_AFTER: u64 = CREATE_WITHIN + LATE_SECONDS;
/// How long clients go on looking for a machine that a failing service may show late, in seconds.
const LOOK_FOR: u64 = 24 * 60 * 60;
/// How long a start is remembered once it costs nothing more, in seconds. Longer than any period.
const REMEMBER: u64 = 90 * 24 * 60 * 60;

/// Two clocks: that of the calendar, which may be set, and one that never jumps.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct Clock {
    /// Absolute UNIX seconds.
    pub wall: u64,
    /// Seconds since this computer started, also those in which it slept.
    pub steady: u64,
}

impl Clock {
    pub fn now() -> Self {
        let steady = since_start();
        Self {
            wall: crate::cli::now(),
            // Tests look back also on a computer that was just started.
            steady: if cfg!(test) { steady + 86_400 } else { steady },
        }
    }

    /// The least time that has passed since, whatever happened to the calendar. The computer may
    /// have started again since, so that it can be more.
    const fn at_least_since(self, earlier: Self) -> u64 {
        match self.steady.checked_sub(earlier.steady) {
            Some(passed) => passed,
            None => self.steady,
        }
    }
}

/// Seconds since this computer started, also those in which it slept where the system counts them.
#[cfg(unix)]
fn since_start() -> u64 {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    let clock = rustix::time::ClockId::Boottime;
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    let clock = rustix::time::ClockId::Monotonic;
    u64::try_from(rustix::time::clock_gettime(clock).tv_sec).unwrap_or_default()
}

/// Seconds since this computer started, also those in which it slept.
#[cfg(windows)]
fn since_start() -> u64 {
    // SAFETY: it takes nothing and only reads a counter.
    let milliseconds = unsafe { windows_sys::Win32::System::SystemInformation::GetTickCount64() };
    milliseconds / 1000
}

/// How far a start is.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    /// Reserved, and the provider was not asked.
    #[default]
    Chosen,
    /// Written before the provider is asked.
    Asked,
    /// The machine is known.
    Made,
    /// Written before an agent is given the task, which is never sent a second time.
    Giving,
    Done,
    /// There is no machine.
    Refused,
    /// The user gave it up. One that was made is deleted.
    Cancelled,
    /// Nothing is reserved, and it begins by itself once there is a place.
    Waiting,
}

/// What a start waits for, and how it is in the queue.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default)]
pub struct Waits {
    /// The places that it could take, once what is against each has passed.
    pub at: Vec<WaitsFor>,
    /// How many came before it, among those that waited then.
    pub number: u64,
    /// Since when it waits, or 0 when that is since it was asked for.
    pub from: u64,
    /// When it had waited for too long. Nothing begins by itself after that.
    pub over: Option<u64>,
    /// When that was last seen, and how many seconds later services are asked again.
    pub looked: u64,
    pub pause: u64,
    /// When the user moved it to the front.
    pub first: Option<u64>,
    pub urgent: bool,
    /// Work moves on to it from a machine that ends, which is before everything else.
    pub is_for_work: bool,
    /// A command waits for it, and it is given up when that ends.
    pub is_attended: bool,
    /// Why it could not even be tried in the background.
    pub problem: Option<String>,
}

/// The first and the longest pause before services are asked for a place again, in seconds.
const PAUSES: (u64, u64) = (60, 15 * 60);
/// How long a start waits for a place until later ones leave the next one to it, in seconds.
const KEPT_AFTER: u64 = 60 * 60;

impl Waits {
    fn is_for_a_place(&self) -> bool {
        self.at.iter().any(|one| one.later == Later::Place)
    }

    /// Whether it may be possible now. `changed` is when the last machine of this computer ended, or
    /// its settings were changed.
    fn is_due(&self, changed: u64, now: u64) -> bool {
        let has_passed = |one: &WaitsFor| match one.later {
            Later::Place => false,
            Later::Period { until } | Later::Plan { until } => {
                (self.looked..now + 1).contains(&until)
            }
        };
        // Without either, nobody knows what it waits for.
        let asks = self.is_for_a_place() || self.problem.is_some() || self.at.is_empty();
        // The clock was set back when that is still to come.
        self.looked == 0
            || self.looked > now
            || self.looked <= changed && changed <= now
            || self.at.iter().any(has_passed)
            || asks && self.looked + self.pause <= now
    }

    /// It is still not possible.
    pub fn go_on(&mut self, at: Vec<WaitsFor>, problem: Option<String>, changed: u64, now: u64) {
        let is_same = self.looked > changed && self.pause > 0;
        self.pause = if is_same {
            (self.pause * 2).min(PAUSES.1)
        } else {
            PAUSES.0
        };
        self.at = at;
        self.problem = problem;
        self.looked = now;
    }
}

/// Who goes first: work that moves on, what the user moved to the front, then what is urgent, then as
/// they came.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct Order(u8, std::cmp::Reverse<u64>, u64, String);

impl Order {
    /// That of one that just begins.
    pub const fn new(urgent: bool) -> Self {
        let class = if urgent { 2 } else { 3 };
        Self(class, std::cmp::Reverse(0), u64::MAX, String::new())
    }
}

/// The tries to delete a machine that nobody needs.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default)]
pub struct Undeleted {
    /// How many failed while it was off, or was started only for that.
    pub tries: u32,
    /// Why the last one failed.
    pub why: String,
}

/// The machine whose work goes on where a start makes one.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default)]
pub struct Moves {
    pub provider: String,
    pub machine: String,
    /// What the user knows it as, and then the new one.
    pub name: String,
    /// Nobody gave it that name.
    pub is_unnamed: bool,
}

impl Moves {
    pub fn is_from(&self, provider: &str, id: &str) -> bool {
        self.provider == provider && self.machine == id
    }
}

/// How far the machine is that work moves on to.
#[derive(Clone, Debug)]
pub enum Next {
    /// Nobody asked for one.
    Unasked,
    /// It waits for a place, unless there is none at all, for this reason.
    Waits(Option<String>),
    Starting,
    /// Nobody knows whether it was made, for this reason, or not yet.
    Unclear(String),
    /// It could not be set up in the background, for this reason.
    NeedsUser(String),
    /// It is set up, and nothing else uses it.
    Ready(Box<Start>),
    /// The user gave it up, or it ended.
    Gone,
}

impl Next {
    /// Whether it is asked for and not there yet.
    pub const fn is_coming(&self) -> bool {
        matches!(
            self,
            Self::Waits(_) | Self::Starting | Self::Unclear(_) | Self::NeedsUser(_)
        )
    }
}

/// What a provider was asked for once.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default)]
pub struct Attempt {
    pub name: String,
    pub create_before: u64,
    pub project: Option<String>,
    /// When it was asked for.
    pub asked: Clock,
    /// How many seconds after that it is certain what became of it.
    pub certain_after: u64,
    /// A machine may still show up late, so somebody has to look.
    pub look_until: Option<u64>,
}

/// How a machine is set up once it is made, so that another process can go on with that.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(default)]
pub struct SetUp {
    /// What it is noted as. Without it, the machine is left as its provider made it.
    pub record: Option<Record>,
    /// Another place than the usual one was named.
    pub is_elsewhere: bool,
    /// Packed layers are unpacked first.
    pub unpacks: bool,
}

/// How often the background tries to finish a start before it is left to the user.
pub const MOST_TRIES: u32 = 2;
/// How long it waits after a failure of that, in seconds.
const TRY_AGAIN_AFTER: u64 = 60;

/// One start of a machine.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default)]
#[allow(clippy::struct_excessive_bools)] // Each is a fact of its own.
pub struct Start {
    pub version: u32,
    pub id: String,
    /// The machine's name.
    pub name: String,
    pub at: u64,
    pub state: State,
    /// When the provider was asked, and then when the machine was made.
    pub since: Clock,
    /// Another machine may have its name, as the provider lists none. What it reserved stays.
    pub name_is_free: bool,
    /// Why it is where it is.
    pub why: String,
    pub need: Need,
    /// What it is for, such as `github.com/me/web`.
    pub repository: Option<String>,
    /// Kind of machine.
    pub profile: Option<String>,
    /// How many tasks were given there.
    pub tasks: u32,
    /// What these used.
    pub used: Option<Used>,
    /// Targets that were left out, with the reason.
    pub removed: Vec<(String, String)>,
    pub commitment: Commitment,
    pub attempt: Option<Attempt>,
    /// Why nobody can find out whether its machine was made.
    pub unclear: Option<String>,
    /// The start that tries it once more, written before that is.
    pub again: Option<String>,
    /// The start that it tries again, after which nothing is tried by itself.
    pub again_for: Option<String>,
    /// The machine's identifier.
    pub machine: Option<String>,
    /// The provider's name for its size.
    pub size: Option<String>,
    /// It got a larger size than it was made with, so that it may be smaller again for a later task.
    pub grew: bool,
    /// Nobody gave it a name, so that later tasks may use it again.
    pub is_unnamed: bool,
    /// Who ends it, in the words of the contract: empty when its provider does not tell. Absent for
    /// one of an earlier version.
    pub ends: Option<String>,
    /// Until when it was last to run, which stays when it sleeps meanwhile.
    pub until: Option<u64>,
    /// The end after which it went on, as nobody can stop it without a loss, and the user knows.
    pub runs_past: Option<u64>,
    /// What was asked for, with the task. Kept until nothing is left to do.
    pub wanted: Option<Box<Create>>,
    pub set_up: Option<SetUp>,
    /// How often finishing it failed in the background, and when it did last.
    pub tries: u32,
    pub tried: u64,
    /// What the user has to know of it, and was not told yet.
    pub note: Option<String>,
    /// Why its machine is still there although no work moves on to it. It is shown with the machine
    /// until that has something to do.
    pub kept: Option<String>,
    /// UNIX-seconds time at which it was off and was started to find out whether anything is on it that
    /// would be lost, which nobody knows so far. That is done once.
    pub woken: Option<u64>,
    /// Nothing was on it that would be lost, but it could not be deleted.
    pub undeleted: Option<Undeleted>,
    /// Since when it has what another machine saved, in UNIX seconds, though it did not take over yet.
    pub copied: Option<u64>,
    /// The user gives it up while a process works on it.
    pub cancels: bool,
    /// Set for one that waits or did.
    pub waits: Option<Waits>,
    /// Whose work goes on there, until it does.
    pub moves: Option<Moves>,
}

impl Start {
    pub fn order(&self) -> Order {
        let waits = self.waits.as_ref();
        let first = waits.and_then(|waits| waits.first);
        let is = |of: fn(&Waits) -> bool| waits.is_some_and(of);
        let class = match first {
            _ if is(|waits| waits.is_for_work) => 0,
            Some(_) => 1,
            None if is(|waits| waits.urgent) => 2,
            None => 3,
        };
        let first = std::cmp::Reverse(first.unwrap_or_default());
        let number = waits.map_or(u64::MAX, |waits| waits.number);
        Order(class, first, number, self.id.clone())
    }

    fn is_attended(&self) -> bool {
        (self.waits.as_ref()).is_some_and(|waits| waits.is_attended)
    }

    /// A new one with an identifier that no other has.
    pub fn new(name: &str, at: u64) -> Self {
        let id = uuid::Uuid::new_v4().simple().to_string();
        Self {
            version: VERSION,
            // It is also the name of the attempt, which begins with a letter.
            id: format!("b{}", &id[..24]),
            name: name.to_owned(),
            at,
            ..Self::default()
        }
    }

    /// Note that the provider is about to be asked, which happens once. Without `is_attempt` nobody
    /// can find out later what became of it.
    pub fn ask(&mut self, clock: Clock, project: Option<String>, is_attempt: bool) {
        self.state = State::Asked;
        self.since = clock;
        self.unclear = None;
        // One that waited may have been asked for before, and that name is used up.
        let name = if self.waits.is_some() {
            Self::new("", 0).id
        } else {
            self.id.clone()
        };
        self.attempt = is_attempt.then(|| Attempt {
            name,
            create_before: clock.wall + CREATE_WITHIN,
            project,
            asked: clock,
            certain_after: CREATE_WITHIN + LATE_SECONDS,
            look_until: None,
        });
    }

    /// What it means that the provider says so. Returns whether that is certain.
    ///
    /// The time of this computer may have been set since, so that "nothing was made" counts only
    /// after the same time by the other clock.
    fn settle(&mut self, tried: &Tried, clock: Clock) -> bool {
        match tried {
            Tried::Made(machine) => {
                self.state = State::Made;
                self.since = clock;
                self.machine = Some(machine.id.clone());
                true
            }
            Tried::Refused(Refused::None, _) => {
                let Some(attempt) = &mut self.attempt else {
                    return false;
                };
                let is_certain = clock.at_least_since(attempt.asked) >= attempt.certain_after;
                if is_certain {
                    attempt.look_until = Some(clock.wall + LOOK_FOR);
                    self.state = State::Refused;
                }
                is_certain
            }
            Tried::Refused(..) => {
                self.state = State::Refused;
                true
            }
            Tried::Unclear(until, _) => {
                if let (Some(attempt), Some(until)) = (&mut self.attempt, until) {
                    // A provider may allow for more.
                    let margin = until.saturating_sub(attempt.create_before);
                    attempt.certain_after = attempt.certain_after.max(CREATE_WITHIN + margin);
                }
                false
            }
        }
    }

    /// Whether its machine may be there, or will be.
    pub fn may_exist(&self, now: u64) -> bool {
        let is_there = self.commitment.keeps_disk || self.commitment.is_awake(now);
        self.counts() && self.commitment.left().is_none() && is_there
    }

    /// Whether limits count what it reserved or its machine used.
    pub const fn counts(&self) -> bool {
        match self.state {
            State::Refused | State::Waiting => false,
            State::Cancelled => self.machine.is_some(),
            _ => true,
        }
    }

    /// Whether nothing else may be made of its name.
    pub fn has_name(&self, now: u64) -> bool {
        self.state == State::Waiting || self.may_exist(now)
    }

    /// Whether the background finishes it, now or later.
    fn is_left(&self) -> bool {
        self.state == State::Made
            && self.wanted.is_some()
            && self.tries < MOST_TRIES
            && !self.is_deleted()
    }

    /// Whether its machine was deleted before it was ready.
    pub const fn is_deleted(&self) -> bool {
        matches!(self.state, State::Made) && self.commitment.gone.is_some()
    }

    /// Whether nobody can ask what became of it.
    fn is_unclear(&self) -> bool {
        self.state == State::Asked && self.attempt.is_none()
    }

    /// Whether it still has something to do though it is unclear whether it has a machine.
    pub fn may_try_again(&self) -> bool {
        self.is_unclear() && self.wanted.is_some()
    }

    /// Whether that is tried by itself, once: a queued start has no user who does.
    pub fn tries_again(&self) -> bool {
        self.may_try_again()
            && self.again_for.is_none()
            && !self.is_given_up()
            && (self.waits.is_some() || self.moves.is_some())
    }

    /// Whether it waited for too long, so that the user has to begin it.
    pub fn is_over(&self) -> bool {
        let waits = self.waits.as_ref();
        self.state == State::Waiting && waits.is_some_and(|waits| waits.over.is_some())
    }

    /// Since when it waits.
    pub fn waits_since(&self) -> u64 {
        let from = self.waits.as_ref().map_or(0, |waits| waits.from);
        if from == 0 { self.at } else { from }
    }

    /// What the user has to know once it has waited for too long.
    pub fn told_over(&self) -> String {
        let name = &self.name;
        format!(
            "It waited for too long, so it does not begin by itself any more. `bcode machine queue \
             start {name}` begins it, and `bcode machine queue cancel {name}` drops it."
        )
    }

    /// Whether nobody wants it any more. Only for one that no process works on.
    fn is_given_up(&self) -> bool {
        self.cancels || self.is_attended()
    }

    /// Whether its provider's list must show the machine by now, if there is one.
    const fn is_shown(&self, clock: Clock) -> bool {
        clock.at_least_since(self.since) >= SHOWN_AFTER
    }

    fn next(&self) -> Next {
        match self.state {
            State::Waiting if self.is_over() => Next::NeedsUser(self.told_over()),
            State::Waiting => {
                let waits = self.waits.as_ref();
                Next::Waits(waits.and_then(|waits| waits.problem.clone()))
            }
            State::Made if self.is_deleted() => Next::Gone,
            State::Made if self.tries >= MOST_TRIES => {
                Next::NeedsUser(self.note.clone().unwrap_or_default())
            }
            State::Asked if self.cancels => Next::Gone,
            State::Asked => {
                let why = self.unclear.clone();
                Next::Unclear(why.unwrap_or_else(|| {
                    let provider = &self.commitment.provider;
                    format!("{provider} has not said yet whether it was made")
                }))
            }
            State::Chosen | State::Made | State::Giving => Next::Starting,
            State::Done if self.machine.is_some() && self.commitment.gone.is_none() => {
                Next::Ready(Box::new(self.clone()))
            }
            State::Done | State::Refused | State::Cancelled => Next::Gone,
        }
    }

    /// Whether the user means it.
    fn is_called(&self, name: &str) -> bool {
        self.id == name || Named::new(name).is(&self.commitment.provider, &self.name)
    }

    /// Whether nothing has to be remembered of it any more.
    fn is_past(&self, now: u64, remember: u64) -> bool {
        let costs = match self.state {
            // Somebody has to be told first.
            State::Done if self.note.is_some() => self.at,
            State::Refused => self.at,
            // Nobody will ever know. By then even a disk that is kept would have been noticed.
            State::Asked if self.attempt.is_none() => self.commitment.ends(),
            State::Done | State::Cancelled
                if self.commitment.left().is_some() || !self.commitment.keeps_disk =>
            {
                self.commitment.ends()
            }
            _ => return false,
        };
        costs.saturating_add(remember.max(REMEMBER)) < now
    }
}

/// A machine that its provider's list should have.
#[derive(Debug)]
pub struct Listed {
    pub id: String,
    /// It was missing the last time.
    pub is_missing: bool,
}

/// A machine that this computer stops at its time.
#[derive(Debug, Eq, PartialEq)]
pub struct Ending {
    pub at: u64,
    pub provider: String,
    pub machine: String,
}

/// For how many seconds after its time somebody still tries to stop a machine.
const KEPT_IN_MIND: u64 = 7 * 86_400;

/// All starts of this computer.
#[derive(Clone, Debug)]
pub struct Starts {
    directory: PathBuf,
}

/// What is in the files.
#[derive(Debug, Default)]
pub struct Ledger {
    pub starts: Vec<Start>,
    /// Those that cannot be read, as a later version wrote them. What they reserve is not known.
    pub unread: Vec<String>,
}

/// How a machine was to run before it goes on.
#[derive(Debug, Eq, PartialEq)]
pub struct Before {
    awake: Vec<(u64, u64)>,
    until: Option<u64>,
}

impl Ledger {
    /// What counts for limits.
    pub fn commitments(&self) -> Vec<Commitment> {
        Self::counting(self.starts.iter())
    }

    /// The same of some of them.
    pub fn counting<'s>(starts: impl Iterator<Item = &'s Start>) -> Vec<Commitment> {
        let clock = Clock::now();
        let counting = starts.filter(|start| start.counts());
        counting
            .map(|start| Commitment {
                // After that its provider tells of it, if it was made.
                is_open: start.state == State::Chosen
                    || start.state == State::Asked && !start.is_shown(clock),
                ..start.commitment.clone()
            })
            .collect()
    }

    /// What to say when another machine gets the name of a start that nobody can look for.
    pub fn may_turn_up(&self, name: &str, now: u64) -> Option<String> {
        let is_it = |start: &&Start| {
            start.state == State::Asked
                && start.name == name
                && start.name_is_free
                && start.may_exist(now)
        };
        self.starts.iter().find(is_it).map(|start| {
            format!(
                "{name}: an earlier command asked {0} for a machine of this name, which may still \
                 turn up and cost money. Look for it with `bcode machine list`.",
                start.commitment.provider
            )
        })
    }

    /// The machine that the work of this one moves on to.
    pub fn next_of(&self, provider: &str, id: &str) -> Next {
        let is_it = |start: &&Start| {
            let moves = start.moves.as_ref();
            moves.is_some_and(|moves| moves.is_from(provider, id))
        };
        let next = self.starts.iter().rev().find(is_it);
        next.map_or(Next::Unasked, Start::next)
    }

    /// The machine that a place is asked for because of, while it runs.
    pub fn runs(&self, provider: &str, id: &str, now: u64) -> Option<&Start> {
        self.of(provider, id)
            .filter(|start| start.commitment.gone.is_none() && start.commitment.is_awake(now))
    }

    /// The start that made this machine.
    pub fn of(&self, provider: &str, id: &str) -> Option<&Start> {
        self.starts.iter().rev().find(|start| {
            start.machine.as_deref() == Some(id) && start.commitment.provider == provider
        })
    }

    /// The same without one of them, as it will be when that has ended.
    pub fn without(&self, id: &str) -> Self {
        let mut starts = self.starts.clone();
        starts.retain(|start| start.id != id);
        Self {
            starts,
            unread: self.unread.clone(),
        }
    }

    /// Those that wait and begin by themselves, the first one first.
    pub fn queue(&self) -> Vec<&Start> {
        let waiting = self.starts.iter();
        let mut waiting: Vec<_> = waiting
            .filter(|start| start.state == State::Waiting && !start.is_over())
            .collect();
        waiting.sort_by_key(|start| start.order());
        waiting
    }

    /// The number of the next one that waits.
    pub fn next_number(&self) -> u64 {
        let numbers = self.queue().into_iter();
        let numbers = numbers.filter_map(|start| Some(start.waits.as_ref()?.number));
        numbers.max().map_or(0, |last| last + 1)
    }

    /// The places that are kept for starts before this one, which have waited for long, with their
    /// names.
    pub fn kept_from(&self, order: &Order, now: u64) -> BTreeMap<String, String> {
        let mut kept = BTreeMap::new();
        for start in self.queue().into_iter().rev() {
            // The end of the machine that its work is on does not wait.
            let is_for_work = start.waits.as_ref().is_some_and(|waits| waits.is_for_work);
            if start.order() >= *order || !is_for_work && start.at + KEPT_AFTER > now {
                continue;
            }
            for place in (start.waits.iter().flat_map(|waits| &waits.at))
                .filter(|one| one.later == Later::Place)
                .filter_map(|one| one.place.as_ref())
            {
                kept.insert(place.clone(), start.name.clone());
            }
        }
        kept
    }

    /// When the last machine of this computer ended, or its settings were changed.
    fn changed(&self, now: u64) -> u64 {
        let ends = self.starts.iter().filter(|start| start.counts());
        let ends = ends.map(|start| start.commitment.ends());
        let ends = ends.filter(|ends| *ends <= now).max();
        ends.unwrap_or_default()
            .max(super::told::settings_changed())
    }

    /// Those that wait and may be possible now, with the ones before them that wait for a place too:
    /// what is asked again for one may be good for these.
    pub fn due(&self, now: u64) -> Vec<&Start> {
        let changed = self.changed(now);
        let queue = self.queue();
        let of = |start: &Start, is: &dyn Fn(&Waits) -> bool| start.waits.as_ref().is_some_and(is);
        let is_due = |start: &&Start| of(start, &|waits| waits.is_due(changed, now));
        let Some(last) = queue.iter().rposition(is_due) else {
            return Vec::new();
        };
        let asks = queue[..=last]
            .iter()
            .any(|start| is_due(start) && of(start, &|waits| waits.is_for_a_place()));
        let mut due = queue[..=last].to_vec();
        due.retain(|start| is_due(start) || asks && of(start, &Waits::is_for_a_place));
        due
    }

    /// Nothing else is making a machine of this name.
    ///
    /// # Errors
    /// When something is, or nobody knows whether it did.
    pub fn is_unused(&self, name: &str, now: u64) -> Result<(), String> {
        let is_waiting = |start: &Start| start.state == State::Waiting && start.name == name;
        if self.starts.iter().any(is_waiting) {
            return Err(format!(
                "a machine called {name} waits in the queue already. `bcode machine queue` shows it, \
                 and `bcode machine queue cancel {name}` gives it up."
            ));
        }
        let is_open = |start: &&Start| {
            matches!(start.state, State::Chosen | State::Asked | State::Made)
                && start.name == name
                && !start.name_is_free
                && start.may_exist(now)
        };
        self.starts.iter().find(is_open).map_or(Ok(()), |start| {
            Err(format!(
                "a machine called {name} is being made on {} already, or nobody knows whether it \
                 was. Wait for it, or look for it with `bcode machine list`. `bcode machine queue \
                 release {name}` gives it up.",
                start.commitment.provider
            ))
        })
    }
}

/// Why there is no machine to use.
#[derive(Debug, Eq, PartialEq)]
pub enum Failure {
    /// There certainly is none, so that another place may be tried.
    Refused(String),
    /// The same, as the service has no place now.
    Full(String),
    /// There may be one, and nobody can find out.
    Unclear(String),
    /// Another place would not help, or there is a machine.
    Other(String),
}

impl From<String> for Failure {
    fn from(error: String) -> Self {
        Self::Other(error)
    }
}

impl Failure {
    /// What to tell about the start of this machine.
    pub fn about(self, name: &str) -> String {
        match self {
            Self::Refused(text) | Self::Full(text) | Self::Other(text) => text,
            Self::Unclear(text) => format!(
                "{text}\nNobody knows whether {name} was made: look for it with `bcode machine \
                 list`. Limits count it until `bcode machine queue release {name}`. Without that, \
                 its name can be used again after ten minutes, when its provider lists no such \
                 machine."
            ),
        }
    }
}

/// What a command ends with whose start was given up elsewhere.
pub const CANCELLED: &str = "it was cancelled";

/// A start that this process works on. Others leave it alone while it does.
#[derive(Debug)]
pub struct Held {
    starts: Starts,
    pub start: Start,
    /// The system releases it when the process ends.
    lock: Option<Locked>,
}

impl Held {
    pub fn save(&mut self) -> Result<(), String> {
        let _alone = self.starts.alone()?;
        if let Some(now) = self.starts.load(&self.start.id) {
            self.start.cancels |= now.cancels;
            if now.moves.is_none() {
                self.start.moves = None;
            }
            if let (Some(mine), Some(now)) = (&mut self.start.waits, &now.waits) {
                mine.first = now.first;
            }
            // Whatever was done with its machine meanwhile was noted there. Only how far the start is
            // is told by whoever works on it.
            if now.machine.is_some() {
                let mine = std::mem::take(&mut self.start);
                self.start = Start {
                    state: mine.state,
                    since: mine.since,
                    attempt: mine.attempt,
                    wanted: mine.wanted,
                    set_up: mine.set_up,
                    tries: mine.tries,
                    tried: mine.tried,
                    note: mine.note,
                    cancels: mine.cancels,
                    waits: mine.waits,
                    ..now
                };
            }
        }
        self.starts.write(&self.start)
    }

    pub fn turn(&mut self, state: State) -> Result<(), String> {
        self.start.state = state;
        self.save()
    }

    /// Nothing more is to be done, whether or not all went well: the user was told.
    pub fn finish(&mut self) -> Result<(), String> {
        let is_made = self.start.machine.is_some();
        let state = match self.start.state {
            State::Chosen | State::Waiting => State::Refused,
            State::Asked if !is_made => {
                // Whoever was told decides whether to try it again.
                return if self.start.is_unclear() {
                    self.give_up()
                } else {
                    Ok(())
                };
            }
            State::Refused | State::Done | State::Cancelled => return Ok(()),
            State::Asked | State::Made | State::Giving => State::Done,
        };
        self.start.wanted = None;
        self.start.set_up = None;
        self.turn(state)
    }

    /// Nothing is done any more for one of which nobody knows whether it has a machine. It goes on to
    /// count for limits.
    fn give_up(&mut self) -> Result<(), String> {
        self.start.wanted = None;
        self.start.set_up = None;
        self.save()
    }

    /// Leave what one was to do to a new one that waits, as nobody can find out whether it has a
    /// machine. Doing so twice changes nothing.
    ///
    /// # Errors
    /// When the user gave it up, or nothing can be written.
    pub fn try_again(&mut self) -> Result<String, String> {
        let id = (self.start.again).get_or_insert_with(|| Start::new("", 0).id);
        let id = id.clone();
        self.save()?;
        if self.start.cancels {
            return Err(CANCELLED.to_owned());
        }
        let alone = self.starts.alone()?;
        if self.starts.load(&id).is_none() {
            let old = &self.start;
            let before = old.waits.as_ref();
            let waits = Waits {
                number: before
                    .map_or_else(|| self.starts.read().next_number(), |waits| waits.number),
                first: before.and_then(|waits| waits.first),
                urgent: before.is_some_and(|waits| waits.urgent),
                is_for_work: before.is_some_and(|waits| waits.is_for_work),
                from: old.waits_since(),
                ..Waits::default()
            };
            self.starts.write(&Start {
                id: id.clone(),
                state: State::Waiting,
                again_for: Some(old.id.clone()),
                need: old.need.clone(),
                repository: old.repository.clone(),
                profile: old.profile.clone(),
                is_unnamed: old.is_unnamed,
                wanted: old.wanted.clone(),
                moves: old.moves.clone(),
                waits: Some(waits),
                ..Start::new(&old.name, old.at)
            })?;
        }
        drop(alone);
        self.start.moves = None;
        self.give_up()?;
        Ok(id)
    }

    /// Put one that was in the queue back into it, for it certainly has no machine.
    pub fn wait_again(&mut self) -> Result<(), String> {
        let start = &mut self.start;
        // Its service may still show a machine late, and then somebody deletes it.
        if let Some(attempt) = start.attempt.take_if(|it| it.look_until.is_some()) {
            let mut late = Start::new(&start.name, start.at);
            late.state = State::Refused;
            late.commitment = start.commitment.clone();
            late.attempt = Some(attempt);
            self.starts.write(&late)?;
        }
        start.attempt = None;
        start.commitment = Commitment::default();
        start.set_up = None;
        self.turn(State::Waiting)
    }

    /// The same for one that had a place and lost it with its process, so that it is looked at soon.
    fn begin_again(&mut self) -> Result<(), String> {
        self.start.waits.get_or_insert_default().looked = 0;
        self.wait_again()
    }

    /// Reserve for one that waits, or note again what it waits for, with what is reserved now. Nobody
    /// else can decide meanwhile.
    ///
    /// # Errors
    /// When it does not wait any more, or nothing can be written.
    pub fn decide<T>(
        &mut self,
        decide: impl FnOnce(&Ledger, &Start) -> (T, Option<Start>),
    ) -> Result<T, String> {
        let alone = self.starts.alone()?;
        let now = self.starts.load(&self.start.id);
        let now = now.filter(|now| now.state == self.start.state && !now.cancels);
        let now = now.ok_or(CANCELLED)?;
        // Others may have changed these since.
        self.start.moves = now.moves;
        if let (Some(mine), Some(now)) = (&mut self.start.waits, &now.waits) {
            mine.first = now.first;
        }
        let ledger = self.starts.read();
        let (decision, start) = decide(&ledger, &self.start);
        drop(ledger);
        if let Some(start) = start {
            self.start = start;
            self.starts.write(&self.start)?;
        }
        drop(alone);
        Ok(decision)
    }

    /// Whether the user gave it up since.
    pub fn is_cancelled(&self) -> bool {
        self.start.cancels || (self.starts.load(&self.start.id)).is_some_and(|now| now.cancels)
    }

    /// Note that the task is about to be given, which happens once.
    ///
    /// # Errors
    /// When the user gave the start up, or nothing can be written. It is as before then.
    pub fn gives(&mut self) -> Result<(), String> {
        let before = self.start.state;
        if let Err(error) = self.turn(State::Giving) {
            self.start.state = before;
            return Err(error);
        }
        if self.start.cancels {
            self.turn(before)?;
            return Err(CANCELLED.to_owned());
        }
        Ok(())
    }

    /// Leave no machine behind, as the user gave the start up.
    pub async fn clear_up(&mut self, provider: Option<&Provider<'_>>) -> Result<(), String> {
        if let (Some(provider), Some(id)) = (provider, &self.start.machine) {
            provider.delete(id).await?;
        }
        self.start.wanted = None;
        self.start.set_up = None;
        self.start.note = None;
        self.turn(State::Cancelled)
    }

    /// Have the provider make the machine, which it is asked for at most once.
    pub async fn make(
        &mut self,
        provider: &Provider<'_>,
        request: MachineCreateRequest,
        snapshot: Option<String>,
    ) -> Result<Machine, Failure> {
        let name = self.start.name.clone();
        for line in provider.notices(&request).await {
            eprintln!("{name}: {}", crate::cli::printable(&line));
        }
        let its = provider.knows_attempts();
        self.start.ask(Clock::now(), request.project.clone(), its);
        self.save()?;
        if self.start.cancels {
            self.turn(State::Cancelled)?;
            return Err(Failure::Other(CANCELLED.to_owned()));
        }
        // This process may be ended from now on, and then somebody else has to look.
        crate::carry::wake();
        let mut tried = match &self.start.attempt {
            Some(attempt) => {
                let once = provider.create_once(attempt, request.clone(), snapshot.clone());
                match once.await {
                    Ok(tried) => tried,
                    // It was not asked.
                    Err(error) => {
                        self.turn(State::Refused)?;
                        return Err(Failure::Other(error));
                    }
                }
            }
            None => Tried::Refused(Refused::Unsupported, String::new()),
        };
        if matches!(tried, Tried::Refused(Refused::Unsupported, _)) {
            // Nobody can find out later what became of this.
            self.start.ask(Clock::now(), None, false);
            self.save()?;
            let made = match snapshot {
                Some(snapshot) => provider.create_from_snapshot(snapshot, request).await,
                None => provider.create(request).await,
            };
            tried = match made {
                Ok(machine) => Tried::Made(machine),
                Err(error) => Tried::Unclear(None, error),
            };
            if let Tried::Unclear(_, error) = &tried {
                self.start.unclear = Some(error.clone());
            }
        }
        if !self.settle(&tried)? {
            if self.start.attempt.is_none() {
                let (Tried::Refused(_, error) | Tried::Unclear(_, error)) = tried else {
                    return Err(Failure::Other(
                        "nobody knows whether it was made".to_owned(),
                    ));
                };
                return Err(Failure::Unclear(error));
            }
            if let Tried::Unclear(_, error) = &tried {
                eprintln!("{error}");
            }
            eprintln!(
                "{name}: it is not certain whether it was made. Looking for it for up to {} \
                 minutes; ctrl+c leaves that to the background",
                (CREATE_WITHIN + LATE_SECONDS) / 60
            );
            tried = self.find_out(provider).await?;
        }
        match tried {
            Tried::Made(machine) => Ok(machine),
            Tried::Refused(Refused::Full, why) => Err(Failure::Full(why)),
            Tried::Refused(_, why) | Tried::Unclear(_, why) => Err(Failure::Refused(why)),
        }
    }

    /// Note what the provider said, and return whether that is certain.
    pub fn settle(&mut self, tried: &Tried) -> Result<bool, String> {
        let is_certain = self.start.settle(tried, Clock::now());
        self.save()?;
        Ok(is_certain)
    }

    /// Look for the machine of an unclear attempt until it is certain what became of it.
    pub async fn find_out(&mut self, provider: &Provider<'_>) -> Result<Tried, String> {
        /// How long the first wait is, and the longest between two questions.
        const POLL: (Duration, Duration) = (Duration::from_secs(1), Duration::from_secs(10));
        let mut wait = POLL.0;
        loop {
            tokio::time::sleep(wait).await;
            wait = (wait * 2).min(POLL.1);
            let Some(attempt) = &self.start.attempt else {
                return Err("nobody can tell what became of it".to_owned());
            };
            let tried = look(provider, attempt, &self.start.name).await;
            if self.settle(&tried)? {
                return Ok(tried);
            }
        }
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        // The file would stay behind otherwise. Nobody may open it between these two, as they would
        // then lock a file that the next one no longer finds.
        if let Ok(_alone) = self.starts.alone() {
            let _ = std::fs::remove_file(self.starts.lock_file(&self.start.id));
            self.lock = None;
        }
    }
}

async fn look(provider: &Provider<'_>, attempt: &Attempt, name: &str) -> Tried {
    tokio::time::timeout(LIST_LIMIT, provider.find_attempt(attempt, name))
        .await
        .unwrap_or_else(|_| Tried::Unclear(None, "it did not answer".to_owned()))
}

fn failed(path: &std::path::Path, error: &std::io::Error) -> String {
    format!("could not use {}: {error}", path.display())
}

impl Starts {
    pub fn here() -> Self {
        Self {
            directory: crate::record::directory().join("placement"),
        }
    }

    pub fn directory(&self) -> &std::path::Path {
        &self.directory
    }

    fn file(&self, id: &str) -> PathBuf {
        self.directory.join(format!("{id}.json"))
    }

    fn warnings_file(&self) -> PathBuf {
        self.directory.join("warnings.json")
    }

    fn lock_file(&self, id: &str) -> PathBuf {
        self.directory.join(format!("{id}.lock"))
    }

    /// Nobody else on this computer changes a start until the file is dropped.
    pub fn alone(&self) -> Result<File, String> {
        let path = self.directory.join("lock");
        let lock = || {
            bcode_confined_fs::create_private_dir_all(&self.directory)?;
            let file = File::create(&path)?;
            file.lock()?;
            Ok(file)
        };
        lock().map_err(|error| failed(&path, &error))
    }

    fn load(&self, id: &str) -> Option<Start> {
        serde_json::from_slice(&std::fs::read(self.file(id)).ok()?).ok()
    }

    fn write(&self, start: &Start) -> Result<(), String> {
        let path = self.file(&start.id);
        let text = serde_json::to_string(start).map_err(|error| error.to_string())?;
        crate::claude::write_private(&path, &text).map_err(|error| failed(&path, &error))
    }

    pub fn read(&self) -> Ledger {
        #[derive(Deserialize)]
        struct Versioned {
            version: u32,
        }
        let mut ledger = Ledger::default();
        for entry in std::fs::read_dir(&self.directory)
            .into_iter()
            .flatten()
            .flatten()
        {
            let path = entry.path();
            let is_start = path
                .extension()
                .is_some_and(|extension| extension == "json");
            let Some(id) = path
                .file_stem()
                .and_then(|id| id.to_str())
                .filter(|id| is_start && *id != "told" && *id != "warnings")
            else {
                continue;
            };
            let read = || {
                let text = std::fs::read(&path).ok()?;
                let version = serde_json::from_slice::<Versioned>(&text).ok()?.version;
                let start = serde_json::from_slice::<Start>(&text).ok()?;
                (version <= VERSION).then_some(start)
            };
            match read() {
                Some(start) => ledger.starts.push(start),
                // It was deleted meanwhile.
                None if !path.exists() => {}
                None => ledger.unread.push(id.to_owned()),
            }
        }
        ledger
            .starts
            .sort_by(|one, other| (one.at, &one.id).cmp(&(other.at, &other.id)));
        ledger
    }

    /// Decide with what is reserved now, and reserve the result before anybody else can decide.
    /// Nothing is written when `decide` chooses nothing. Starts are remembered for so many seconds at
    /// least.
    pub fn reserve<T>(
        &self,
        remember: u64,
        decide: impl FnOnce(&Ledger) -> (T, Option<Start>),
    ) -> Result<(T, Option<Held>), String> {
        let _alone = self.alone()?;
        let ledger = self.read();
        let now = crate::cli::now();
        for start in ledger
            .starts
            .iter()
            .filter(|start| start.is_past(now, remember))
        {
            let _ = std::fs::remove_file(self.file(&start.id));
        }
        let (decision, start) = decide(&ledger);
        let Some(start) = start else {
            return Ok((decision, None));
        };
        let path = self.lock_file(&start.id);
        let lock = File::create(&path).and_then(|file| file.lock().map(|()| file));
        let lock = Locked::new(lock.map_err(|error| failed(&path, &error))?);
        self.write(&start)?;
        let held = Held {
            starts: self.clone(),
            start,
            lock: Some(lock),
        };
        Ok((decision, Some(held)))
    }

    /// The start as it is now, unless a process works on it.
    fn take(&self, id: &str) -> Option<Held> {
        let _alone = self.alone().ok()?;
        let lock = File::create(self.lock_file(id)).ok()?;
        lock.try_lock().ok()?;
        let lock = Some(Locked::new(lock));
        let Some(start) = self.load(id) else {
            let _ = std::fs::remove_file(self.lock_file(id));
            return None;
        };
        Some(Held {
            starts: self.clone(),
            start,
            lock,
        })
    }

    /// Machines whose time is over and that nobody else ends, since their provider does not say that
    /// it does.
    pub fn to_end(&self, now: u64) -> Vec<Ending> {
        let starts = self.read().starts.into_iter();
        starts
            .filter(|start| {
                // One of an earlier version is left as it was.
                let nobody_does =
                    (start.ends.as_deref()).is_some_and(|ends| !matches!(ends, STOPS | SLEEPS));
                // Once it was stopped it has no time any more.
                nobody_does && start.state == State::Done && start.commitment.gone.is_none()
            })
            .filter_map(|start| {
                let at = start.until?.max(start.commitment.ends());
                (start.runs_past != Some(at)).then_some(())?;
                Some(Ending {
                    at,
                    provider: start.commitment.provider,
                    machine: start.machine?,
                })
            })
            .filter(|ending| ending.at + KEPT_IN_MIND > now)
            .collect()
    }

    /// Nobody stops this machine at the end that it had. The user is told so once.
    pub fn runs_past(&self, provider: &str, id: &str, note: &str) -> Result<(), String> {
        self.follow(provider, id, |start| {
            start.runs_past = (start.until).map(|until| until.max(start.commitment.ends()));
            start.note = Some(note.to_owned());
        })
    }

    /// Whether some start has to be looked after when nobody runs a command.
    pub fn need_care(&self, now: u64) -> bool {
        self.read()
            .starts
            .iter()
            .any(|start| match (&start.state, &start.attempt) {
                (State::Waiting, _) if start.is_over() => start.is_given_up(),
                (State::Chosen | State::Giving | State::Waiting, _) | (State::Asked, Some(_)) => {
                    true
                }
                (State::Asked, None) => {
                    start.tries_again() || start.may_try_again() && start.is_given_up()
                }
                (State::Made, _) => start.is_left() || start.cancels,
                (State::Done, _) => start.moves.is_some(),
                (State::Refused, Some(attempt)) => {
                    attempt.look_until.is_some_and(|until| until > now)
                }
                _ => false,
            })
    }

    /// Find out what became of starts whose process is gone, and give back what they reserved. With
    /// `late`, also look for machines that a service showed too late, and delete them.
    pub async fn settle(&self, providers: &Providers<'_>, late: bool) {
        let clock = Clock::now();
        for start in self.read().starts {
            let looks = match start.state {
                State::Chosen | State::Asked | State::Giving => true,
                // In the background nobody would read about it.
                State::Made => !late || start.cancels || start.is_deleted(),
                State::Refused => {
                    let attempt = start.attempt.as_ref();
                    late && attempt
                        .and_then(|it| it.look_until)
                        .is_some_and(|until| until > clock.wall)
                }
                State::Waiting => start.cancels || start.is_attended(),
                State::Done | State::Cancelled => false,
            };
            if looks
                && let Some(held) = self.take(&start.id)
                && let Err(error) = settle_one(providers, held, late).await
            {
                eprintln!("{}: {error}", start.name);
            }
        }
    }

    /// Whether a command made this machine and still works on it.
    pub fn sets_up(&self, provider: &str, id: &str) -> bool {
        let starts = self.read().starts;
        let made = starts.iter().find(|start| {
            start.state == State::Made
                && start.machine.as_deref() == Some(id)
                && start.commitment.provider == provider
        });
        made.is_some_and(|start| self.take(&start.id).is_none())
    }

    /// The starts whose machine is there but not ready, and that no process works on.
    pub fn left_behind(&self, now: u64) -> Vec<Held> {
        let is_due = |start: &Start| {
            // The clock was set back when that is still to come.
            let is_early = (start.tried..start.tried + TRY_AGAIN_AFTER).contains(&now);
            start.is_left() && (start.tries == 0 || !is_early)
        };
        let starts = self.read().starts.into_iter();
        starts
            .filter(is_due)
            .filter_map(|start| self.take(&start.id))
            .filter(|held| is_due(&held.start))
            .collect()
    }

    /// Whether there is something to do in the background now: such starts, and those that waited
    /// long enough.
    pub fn has_left(&self, now: u64) -> bool {
        let ledger = self.read();
        let mut due = ledger.due(now).into_iter();
        due.any(|start| !start.is_attended()) || !self.left_behind(now).is_empty()
    }

    /// Those that wait and may be possible now, in their order. A command sees to its own.
    pub fn due(&self, now: u64) -> Vec<Held> {
        let ledger = self.read();
        let due = ledger.due(now).into_iter();
        due.filter(|start| !start.is_attended())
            .filter_map(|start| self.take(&start.id))
            .filter(|held| held.start.state == State::Waiting)
            .collect()
    }

    /// Only one process decides about those that wait. Nothing when another one does.
    pub fn deciding(&self) -> Option<Locked> {
        let file = File::create(self.directory.join("queue.lock")).ok()?;
        file.try_lock().ok()?;
        Some(Locked::new(file))
    }

    /// Whether one that comes before this may be possible now, and somebody will see to it.
    pub fn is_due_before(&self, order: &Order, now: u64) -> bool {
        let ledger = self.read();
        let mut due = ledger.due(now).into_iter();
        due.any(|start| {
            // One whose command ended is given up.
            start.order() < *order && (!start.is_attended() || self.take(&start.id).is_none())
        })
    }

    /// Those that have waited for more than `most` seconds do not begin by themselves any more, and the
    /// user is told so. Who waits in a terminal sees to that there.
    pub fn end_waiting(&self, most: u64, now: u64) {
        let is_too_long = |start: &Start| {
            let since = start.waits_since();
            start.state == State::Waiting
                && !start.is_over()
                && !start.is_given_up()
                && (since > now || since.saturating_add(most) <= now)
        };
        for start in self.read().starts.iter().filter(|start| is_too_long(start)) {
            // Whoever works on it decides about it just now.
            let Some(mut held) = self.take(&start.id) else {
                continue;
            };
            if !is_too_long(&held.start) {
                continue;
            }
            let since = held.start.waits_since();
            let waits = held.start.waits.get_or_insert_default();
            if since > now {
                // The clock was set back since.
                waits.from = now;
            } else {
                waits.over = Some(now);
                held.start.note = Some(held.start.told_over());
            }
            if let Err(error) = held.save() {
                eprintln!("{}: {error}", start.name);
            }
        }
    }

    /// One that waits, also when it does not begin by itself any more, unless a process sees to it.
    pub fn waiting(&self, name: &str) -> Option<Held> {
        let ledger = self.read();
        let mut waiting = (ledger.starts.iter()).filter(|start| start.state == State::Waiting);
        let start = waiting.find(|start| start.is_called(name))?;
        let held = self.take(&start.id)?;
        (held.start.state == State::Waiting).then_some(held)
    }

    /// Ask for a machine that work moves on to, once.
    pub fn move_on(&self, start: Start) -> Result<(), String> {
        let Some(moves) = start.moves.clone() else {
            return Ok(());
        };
        let asked = self.reserve(0, |ledger| {
            let next = ledger.next_of(&moves.provider, &moves.machine);
            let waits = Waits {
                number: ledger.next_number(),
                is_for_work: true,
                ..Waits::default()
            };
            let start = Start {
                state: State::Waiting,
                waits: Some(waits),
                ..start
            };
            ((), matches!(next, Next::Unasked).then_some(start))
        });
        asked.map(drop)
    }

    /// The work of this machine does not move on. Gives up what is not made yet, and returns the
    /// machine that is ready for nothing.
    pub fn stays(&self, provider: &str, id: &str) -> Result<Option<Start>, String> {
        let _alone = self.alone()?;
        let mut ready = None;
        for mut start in self.read().starts {
            let moves = start.moves.as_ref();
            if !moves.is_some_and(|moves| moves.is_from(provider, id)) {
                continue;
            }
            let is_ready = matches!(start.next(), Next::Ready(_));
            start.cancels |= !is_ready;
            if is_ready {
                // It is forgotten once it is deleted.
                ready = Some(start);
                continue;
            }
            start.moves = None;
            self.write(&start)?;
        }
        Ok(ready)
    }

    /// A machine has the work of the one before it, and its name.
    pub fn took_over(
        &self,
        next: &Start,
        old: Option<&Start>,
        note: Option<&str>,
    ) -> Result<(), String> {
        let Some(id) = &next.machine else {
            return Ok(());
        };
        self.follow(&next.commitment.provider, id, |start| {
            if let Some(moves) = start.moves.take() {
                start.name = moves.name;
            }
            start.kept = None;
            start.note = note.map(str::to_owned);
            if let Some(old) = old {
                start.tasks = old.tasks;
            }
        })
    }

    /// Record a one-shot user-visible warning (such as a pre-delete feedback collection warning
    /// emitted by background automatic replacement) so [`Self::notes`] surfaces it even when the
    /// deleted machine has no active `Start` record.
    pub fn record_warning(&self, name: &str, note: &str) -> Result<(), String> {
        let _alone = self.alone()?;
        let path = self.warnings_file();
        let mut warnings: Vec<(String, String)> = std::fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        if !warnings
            .iter()
            .any(|(existing_name, existing_note)| existing_name == name && existing_note == note)
        {
            warnings.push((name.to_owned(), note.to_owned()));
            let text = serde_json::to_string(&warnings).map_err(|error| error.to_string())?;
            crate::claude::write_private(&path, &text).map_err(|error| failed(&path, &error))?;
        }
        Ok(())
    }

    /// The user had work put onto this machine, which is one like any other from then on.
    pub fn has_work(&self, provider: &str, id: &str) -> Result<(), String> {
        self.follow(provider, id, |start| {
            start.moves = None;
            if let Some(kept) = start.kept.take()
                && start.note.as_deref() == Some(&*kept)
            {
                start.note = None;
            }
        })
    }

    /// A machine gets the work of another one now, so that what is on it is only a copy. Whatever changes
    /// after that is its own. Without a time, somebody used it before, and nobody can tell what is whose.
    pub fn gets_copy(&self, provider: &str, id: &str, now: Option<u64>) -> Result<(), String> {
        self.follow(provider, id, |start| start.copied = now)
    }

    /// Nobody used this machine, but it could not be deleted. It is looked at again before the next try.
    pub fn is_undeleted(&self, provider: &str, id: &str, now: &Undeleted) -> Result<(), String> {
        self.follow(provider, id, |start| {
            start.woken = None;
            start.undeleted = Some(now.clone());
        })
    }

    /// This machine is started now to find out whether it is used.
    pub fn is_woken(&self, provider: &str, id: &str, now: u64) -> Result<(), String> {
        self.follow(provider, id, |start| start.woken = Some(now))
    }

    /// No work moves on to this machine, which is still there, for this reason. With `for_now`, somebody
    /// tries again to delete it.
    pub fn is_kept(&self, next: &Start, why: &str, for_now: bool) -> Result<(), String> {
        let Some(id) = &next.machine else {
            return Ok(());
        };
        self.follow(&next.commitment.provider, id, |start| {
            if !for_now {
                start.moves = None;
            }
            // Trying again brings mostly the same, which is told once.
            if start.kept.as_deref() != Some(why) {
                start.note = Some(why.to_owned());
                start.kept = Some(why.to_owned());
            }
        })
    }

    /// Those whose machine is gone from here though its work was to move on to them, and those that
    /// were made although it does not move on any more, whether they are still there or not.
    pub fn orphans(&self) -> Vec<Moves> {
        let starts = self.read().starts.into_iter();
        starts
            .filter(|start| !matches!(start.state, State::Refused | State::Cancelled))
            .filter_map(|start| {
                let was_made = matches!(start.next(), Next::Ready(_) | Next::Gone);
                let moves = start.moves?;
                let (provider, id) = (&moves.provider, &moves.machine);
                let is_needless = was_made && !crate::record::moves_on(provider, id);
                (is_needless || !crate::record::is_known(provider, id)).then_some(moves)
            })
            .collect()
    }

    /// Move one that waits to the front.
    ///
    /// # Errors
    /// When none of this name waits.
    pub fn move_first(&self, name: &str, now: u64) -> Result<(), String> {
        let _alone = self.alone()?;
        let ledger = self.read();
        let is_over = |start: &&Start| start.is_over() && start.is_called(name);
        if let Some(over) = ledger.starts.iter().find(is_over) {
            return Err(format!("{}: {}", over.name, over.told_over()));
        }
        let queue = ledger.queue();
        let start = queue.iter().find(|start| start.is_called(name));
        let mut start = (*start.ok_or_else(|| format!("nothing called {name} waits"))?).clone();
        // Two in the same second: the later one is before.
        let before = queue.iter().filter_map(|it| it.waits.as_ref()?.first).max();
        let first = before.map_or(now, |before| now.max(before + 1));
        start.waits.get_or_insert_default().first = Some(first);
        self.write(&start)
    }

    /// What the user was not told yet. It is told once.
    pub fn notes(&self) -> Vec<(String, String)> {
        let starts = self.read().starts.into_iter();
        let mut notes = Vec::new();
        let is_told = |start: &Start| start.state == State::Done || start.is_over();
        for start in starts.filter(|start| is_told(start) && start.note.is_some()) {
            if let Some(mut held) = self.take(&start.id)
                && let Some(note) = held.start.note.take()
                && held.save().is_ok()
            {
                notes.push((held.start.name.clone(), note));
            }
        }
        let warnings_path = self.warnings_file();
        if warnings_path.exists()
            && let Ok(_alone) = self.alone()
        {
            if let Ok(bytes) = std::fs::read(&warnings_path)
                && let Ok(warnings) = serde_json::from_slice::<Vec<(String, String)>>(&bytes)
            {
                notes.extend(warnings);
            }
            let _ = std::fs::remove_file(&warnings_path);
        }
        notes
    }

    /// Give up the starts of this name that are not done. Whoever works on one clears it up, and
    /// [`Self::settle`] does where nobody does.
    ///
    /// # Errors
    /// When there is none, or its agent has the task, or the command that has it asks the user something.
    pub fn cancel(&self, name: &str) -> Result<(), String> {
        let starts = self.read().starts.into_iter();
        let mut starts: Vec<_> = starts.filter(|start| start.is_called(name)).collect();
        if starts.iter().any(|start| start.state == State::Giving) {
            return Err(format!(
                "{name} is given its task just now. `bcode machine delete {name}` ends it"
            ));
        }
        // One that has nothing left for the background, while its command asks before it gives the task.
        let asks = |start: &Start| {
            start.state == State::Done && start.note.is_some() && self.take(&start.id).is_none()
        };
        let is_asked = starts.iter().any(asks);
        starts.retain(|start| {
            matches!(start.state, State::Waiting | State::Chosen | State::Made)
                || start.state == State::Asked && start.attempt.is_some()
                || start.may_try_again()
        });
        if starts.is_empty() && is_asked {
            return Err(format!(
                "the command that starts {name} asks you something just now. End that command, and no \
                 agent gets the task"
            ));
        }
        if starts.is_empty() {
            return Err(format!("nothing called {name} waits or is being started"));
        }
        let _alone = self.alone()?;
        for start in starts {
            if let Some(mut now) = self.load(&start.id) {
                now.cancels = true;
                self.write(&now)?;
            }
        }
        Ok(())
    }

    /// One of which nobody knows whether it has a machine, and that still has something to do.
    pub fn unclear_one(&self, name: &str) -> Option<Held> {
        let mut starts = self.read().starts.into_iter();
        let start = starts.find(|start| start.may_try_again() && start.is_called(name))?;
        self.take(&start.id)
            .filter(|held| held.start.may_try_again())
    }

    /// A machine of this name that is not ready and that no process works on.
    pub fn left(&self, name: &str) -> Option<Held> {
        let mut starts = self.read().starts.into_iter();
        let is_left = |start: &Start| {
            start.state == State::Made && start.wanted.is_some() && !start.is_deleted()
        };
        starts
            .find_map(|start| {
                (is_left(&start) && start.is_called(name))
                    .then(|| self.take(&start.id))
                    .flatten()
            })
            .filter(|held| is_left(&held.start))
    }

    /// Starts of which nobody knows yet whether they made a machine, and that no process works on.
    pub fn unclear(&self, now: u64) -> Vec<Start> {
        let starts = self.read().starts.into_iter();
        starts
            .filter(|start| start.state == State::Asked && start.may_exist(now))
            .filter_map(|start| self.take(&start.id))
            .map(|held| held.start.clone())
            .filter(|start| start.state == State::Asked)
            .collect()
    }

    /// The machines that a provider made for this computer and nobody deleted here, which its list
    /// must have by now.
    pub fn listed(&self, provider: &str, clock: Clock) -> Vec<Listed> {
        let starts = self.read().starts.into_iter();
        starts
            .filter(|start| {
                matches!(start.state, State::Made | State::Giving | State::Done)
                    && start.commitment.provider == provider
                    && start.commitment.gone.is_none()
                    && start.is_shown(clock)
            })
            .filter_map(|start| {
                Some(Listed {
                    is_missing: start.commitment.missing.is_some(),
                    id: start.machine?,
                })
            })
            .collect()
    }

    /// The machines of a name that count.
    pub fn made(&self, name: &str, now: u64) -> Vec<Start> {
        let mut starts = self.read().starts;
        starts.retain(|start| {
            matches!(start.state, State::Made | State::Giving | State::Done)
                && start.is_called(name)
                && start.may_exist(now)
        });
        starts
    }

    /// Have every start that made this machine follow a change of it.
    fn follow(&self, provider: &str, id: &str, change: impl Fn(&mut Start)) -> Result<(), String> {
        if !self.directory.exists() {
            return Ok(());
        }
        let _alone = self.alone()?;
        for mut start in self.read().starts {
            let is_it =
                start.machine.as_deref() == Some(id) && start.commitment.provider == provider;
            if is_it {
                change(&mut start);
                self.write(&start)?;
            }
        }
        Ok(())
    }

    /// A machine runs until then, from now on.
    pub fn runs(&self, provider: &str, id: &str, now: u64, until: u64) -> Result<(), String> {
        self.follow(provider, id, |start| {
            start.commitment.missing = None;
            start.commitment.run(now, until);
            start.until = Some(until);
        })
    }

    /// The start that made this machine.
    pub fn of_machine(&self, provider: &str, id: &str) -> Option<Start> {
        self.read().of(provider, id).cloned()
    }

    /// Have a machine run from now until then, if `judge` allows what it takes with that. It gets
    /// everything that is reserved. `is_given` when that is its time from now on, rather than the minutes
    /// of a command. Returns how it was before, unless nothing is known of it.
    pub fn go_on(
        &self,
        provider: &str,
        id: &str,
        (now, until): (u64, u64),
        is_given: bool,
        judge: impl FnOnce(&Ledger, &Start, &Commitment) -> Result<(), String>,
    ) -> Result<Option<Before>, String> {
        let _alone = self.alone()?;
        let Some(mut start) = self.of_machine(provider, id) else {
            return Ok(None);
        };
        let mut new = start.commitment.clone();
        new.missing = None;
        new.run(now, until);
        judge(&self.read(), &start, &new)?;
        let before = Before {
            awake: std::mem::replace(&mut start.commitment, new).awake,
            until: start.until,
        };
        // The minutes of a command are not what the machine was given.
        if is_given {
            start.until = Some(until);
        }
        self.write(&start)?;
        Ok(Some(before))
    }

    /// A machine that was to go on does not.
    pub fn runs_as_before(&self, provider: &str, id: &str, before: &Before) -> Result<(), String> {
        self.follow(provider, id, |start| {
            start.commitment.awake.clone_from(&before.awake);
            start.until = before.until;
        })
    }

    /// Reserve that a machine gets another size, and runs until then if that is told. Returns what it
    /// had, unless nothing is known of it here.
    ///
    /// # Errors
    /// What `judge` has against it, or when it cannot be written.
    pub fn resize(
        &self,
        provider: &str,
        id: &str,
        costs: &Costs,
        runs: Option<(u64, u64)>,
        judge: impl FnOnce(&Ledger, &Start, &Commitment) -> Result<(), String>,
    ) -> Result<Option<Costs>, String> {
        let _alone = self.alone()?;
        let Some(mut start) = self.of_machine(provider, id) else {
            return Ok(None);
        };
        let before = start.commitment.costs(start.size.clone());
        let mut new = start.commitment.clone();
        new.costs_now(costs, true);
        if let Some((now, until)) = runs {
            new.missing = None;
            new.run(now, until);
        }
        judge(&self.read(), &start, &new)?;
        start.commitment = new;
        start.size.clone_from(&costs.size);
        self.write(&start)?;
        Ok(Some(before))
    }

    /// A machine that was to get another size has the one before.
    pub fn has_as_before(&self, provider: &str, id: &str, before: &Costs) -> Result<(), String> {
        self.follow(provider, id, |start| {
            start.commitment.costs_now(before, false);
            start.commitment.unit.clone_from(&before.unit);
            start.size.clone_from(&before.size);
        })
    }

    /// A machine has another size now. With `wished`, it got so much memory as it had too little.
    pub fn has_size(
        &self,
        provider: &str,
        id: &str,
        grew: bool,
        wished: Option<f64>,
    ) -> Result<(), String> {
        self.follow(provider, id, |start| {
            start.grew = grew;
            let used = start.used.take().unwrap_or_default();
            start.used = Some(used.with_another_size(wished));
        })
    }

    /// A command that kept a machine awake is done. Nothing changes when it was given more since.
    pub fn ends_moment(&self, provider: &str, id: &str, now: u64, most: u64) -> Result<(), String> {
        self.follow(provider, id, |start| {
            let is_given = start.until.is_some_and(|until| until > now);
            if !is_given && start.commitment.ends() <= now + most {
                start.commitment.stop(now);
            }
        })
    }

    /// It was seen asleep, so that it takes no place and costs only its disk until it wakes.
    pub fn sleeps(&self, provider: &str, id: &str, now: u64) -> Result<(), String> {
        let is_done = |start: &Start| {
            // One that is being made has not been used yet.
            start.state == State::Done && start.commitment.is_awake(now)
        };
        if self.of_machine(provider, id).as_ref().is_some_and(is_done) {
            self.follow(provider, id, |start| start.commitment.stop(now))?;
        }
        Ok(())
    }

    /// It is off, and only its disk may still cost something.
    pub fn is_off(&self, provider: &str, id: &str, now: u64) -> Result<(), String> {
        self.follow(provider, id, |start| {
            start.commitment.stop(now);
            start.until = None;
        })
    }

    /// An agent has a task there from now on.
    pub fn has_task(&self, provider: &str, id: &str) -> Result<(), String> {
        self.follow(provider, id, |start| {
            start.tasks += 1;
            start.kept = None;
            if let Some(used) = &mut start.used {
                used.next_task();
            }
        })
    }

    /// What a look at a machine told of its use, which counts once it had a task.
    pub fn uses(&self, provider: &str, id: &str, reading: Reading) -> Result<(), String> {
        self.follow(provider, id, |start| {
            if start.tasks > 0 {
                start.used.get_or_insert_default().add(reading);
            }
        })
    }

    pub fn is_gone(&self, provider: &str, id: &str, now: u64) -> Result<(), String> {
        self.follow(provider, id, |start| {
            start.commitment.gone.get_or_insert(now);
            // Whoever deleted it has nothing to do for it any more.
            start.note = None;
        })
    }

    /// Its provider's list lacks it since then, or shows it again.
    pub fn is_missing(&self, provider: &str, id: &str, since: Option<u64>) -> Result<(), String> {
        self.follow(provider, id, |start| start.commitment.missing = since)
    }

    pub fn is_now(&self, provider: &str, old: &str, new: &str, name: &str) -> Result<(), String> {
        self.follow(provider, old, |start| {
            start.machine = Some(new.to_owned());
            name.clone_into(&mut start.name);
        })?;
        // The one that its work moves on to is still for it.
        if !self.directory.exists() {
            return Ok(());
        }
        let _alone = self.alone()?;
        for mut start in self.read().starts {
            let its = start.moves.as_mut();
            if let Some(moves) = its.filter(|moves| moves.is_from(provider, old)) {
                new.clone_into(&mut moves.machine);
                name.clone_into(&mut moves.name);
                self.write(&start)?;
            }
        }
        Ok(())
    }

    /// Give up starts of which nobody knows whether they made a machine. Returns how many.
    pub fn release(&self, name: &str) -> Result<usize, String> {
        let ledger = self.read();
        let mut released = 0;
        if ledger.unread.iter().any(|id| id == name) {
            let _alone = self.alone()?;
            std::fs::remove_file(self.file(name))
                .map_err(|error| failed(&self.file(name), &error))?;
            released += 1;
        }
        for start in ledger.starts {
            let is_open = matches!(start.state, State::Chosen | State::Asked);
            if !(is_open && start.is_called(name)) {
                continue;
            }
            let mut held = self
                .take(&start.id)
                .ok_or_else(|| format!("{name} is being made just now"))?;
            if held.start.tries_again() {
                // The user knows that there is none, so it goes on at once.
                held.begin_again()?;
            } else {
                held.start.state = State::Refused;
                held.save()?;
            }
            released += 1;
        }
        Ok(released)
    }

    /// Limits no longer count this machine, which the user says is gone, until it is listed again.
    pub fn give_up(&self, start: &Start, now: u64) -> Result<(), String> {
        let mut held = self
            .take(&start.id)
            .ok_or_else(|| format!("{} is being made just now", start.name))?;
        held.finish()?;
        let id = held.start.machine.as_deref().unwrap_or_default();
        self.is_missing(&held.start.commitment.provider, id, Some(now))
    }
}

/// Let another machine have the name of a start that nobody can look for, once its provider lists
/// none of that name. It may still have made one, so that what is reserved stays.
pub async fn free_name(providers: &Providers<'_>, held: &mut Held) -> Result<(), String> {
    let start = &held.start;
    if start.name_is_free || !start.is_shown(Clock::now()) {
        return Ok(());
    }
    let provider = providers.named(&start.commitment.provider).await?;
    let list = tokio::time::timeout(LIST_LIMIT, provider.machines()).await;
    let list = list.map_err(|_| provider.says("did not list its machines in time"))??;
    if list.machines.iter().any(|one| one.name == start.name) {
        let its = &provider.info.display_name;
        let told = format!("{its} lists a machine of this name now, which may be the one");
        if start.unclear.as_ref() != Some(&told) {
            held.start.unclear = Some(told);
            held.save()?;
        }
    } else if list.problems.is_empty() {
        held.start.name_is_free = true;
        held.save()?;
    }
    Ok(())
}

/// Whether the machine of a command that ended is still there. Without an answer it may be.
async fn left_halfway(providers: &Providers<'_>, held: &Held) -> Result<bool, String> {
    let (commitment, id) = (&held.start.commitment, held.start.machine.as_deref());
    let (None, Some(id)) = (commitment.gone, id) else {
        return Ok(false);
    };
    let provider = providers.named(&commitment.provider).await?;
    let is_gone = matches!(provider.look_up(id).await, Ok(None));
    if is_gone {
        // It was deleted elsewhere.
        (held.starts).is_gone(&commitment.provider, id, crate::cli::now())?;
    }
    Ok(!is_gone)
}

/// See to one of which nobody can ask whether it has a machine, and whose process is gone.
async fn settle_unclear(providers: &Providers<'_>, mut held: Held) -> Result<(), String> {
    if held.start.unclear.is_none() {
        let why = "the command that asked for it ended before the answer";
        held.start.unclear = Some(why.to_owned());
        held.save()?;
    }
    if held.start.may_try_again() && held.start.is_given_up() {
        held.give_up()?;
    }
    free_name(providers, &mut held).await?;
    if held.start.name_is_free && held.start.tries_again() {
        eprintln!(
            "{}: {} lists no such machine, so it is tried once more",
            held.start.name, held.start.commitment.provider
        );
        held.try_again()?;
    }
    Ok(())
}

async fn settle_one(
    providers: &Providers<'_>,
    mut held: Held,
    in_background: bool,
) -> Result<(), String> {
    let was = held.start.state;
    match was {
        State::Chosen | State::Waiting if held.start.cancels || held.start.is_attended() => {
            return held.clear_up(None).await;
        }
        // Nothing was asked for, so that it can begin again.
        State::Chosen if held.start.waits.is_some() => {
            return held.begin_again();
        }
        State::Chosen => {
            held.start.wanted = None;
            return held.turn(State::Refused);
        }
        // Its own process did so meanwhile.
        State::Done | State::Cancelled | State::Waiting => return Ok(()),
        State::Giving => {
            let name = &held.start.name;
            held.start.note = Some(format!(
                "Bcode ended while it gave its agent the task, and does not send it twice. Look at \
                 `bcode machine sessions {name}`. If none has it, give it with `bcode machine task \
                 {name} \"TASK\"`."
            ));
            return held.finish();
        }
        // Nothing costs anything any more, and nothing is left to go on with.
        State::Made if held.start.is_deleted() => return held.finish(),
        State::Asked | State::Made | State::Refused => {}
    }
    if was != State::Made {
        let Some(attempt) = held.start.attempt.clone() else {
            return settle_unclear(providers, held).await;
        };
        let provider = providers.named(&held.start.commitment.provider).await?;
        let tried = look(provider, &attempt, &held.start.name).await;
        if was == State::Refused {
            let Tried::Made(machine) = tried else {
                return Ok(());
            };
            provider.delete(&machine.id).await?;
            held.start.attempt = None;
            eprintln!(
                "{}: {} showed it only now, after it had said that there was none, so it is \
                 deleted",
                machine.name, provider.info.display_name
            );
            return held.save();
        }
        held.settle(&tried)?;
    }
    if held.start.state == State::Refused && held.start.waits.is_some() && !held.start.cancels {
        return if held.start.is_attended() {
            Ok(())
        } else {
            held.begin_again()
        };
    }
    if held.start.cancels && held.start.state == State::Made {
        let provider = providers.named(&held.start.commitment.provider).await?;
        return held.clear_up(Some(provider)).await;
    }
    if held.start.state == State::Made && held.start.wanted.is_some() {
        if !in_background && held.start.tries >= MOST_TRIES {
            let why = held.start.note.as_deref().unwrap_or("it failed twice");
            eprintln!(
                "{0}: its machine is there, but not ready: {why}\nIt costs what it costs until its \
                 end. Go on with `bcode machine queue start {0}`, or delete it with `bcode machine \
                 queue cancel {0}`.",
                held.start.name
            );
        }
        return Ok(());
    }
    if held.start.state == State::Made && !in_background {
        if !left_halfway(providers, &held).await? {
            return held.finish();
        }
        held.start.note = Some(format!(
            "it was made for a command that ended before it was set up. It costs what it costs \
             until its end. Go on with `bcode machine setup {}`, or delete it.",
            held.start.name
        ));
        return held.finish();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::find::tests::{Attempts, Fake, Fakes, machine};
    use std::collections::BTreeSet;

    fn starts(directory: &tempfile::TempDir) -> Starts {
        Starts {
            directory: directory.path().join("placement"),
        }
    }

    fn one(name: &str, now: u64) -> Start {
        Start {
            commitment: Commitment {
                provider: "one".to_owned(),
                awake: vec![(now, now + 3600)],
                keeps_disk: true,
                ..Commitment::default()
            },
            ..Start::new(name, now)
        }
    }

    fn reserve(starts: &Starts, start: Start) -> Held {
        let ((), held) = starts.reserve(0, |_| ((), Some(start))).expect("reserved");
        held.expect("start")
    }

    #[test]
    fn a_start_counts_until_there_is_certainly_no_machine() {
        let directory = tempfile::tempdir().expect("directory");
        let starts = starts(&directory);
        let now = crate::cli::now();
        let mut held = reserve(&starts, one("web", now));
        assert!(bcode_machine_models::is_attempt(&held.start.id));
        assert_eq!(starts.read().commitments().len(), 1);
        assert!(
            starts.take(&held.start.id).is_none(),
            "a process works on it"
        );
        held.start.ask(Clock::now(), None, true);
        held.save().expect("saved");
        let none = Tried::Refused(Refused::None, String::new());
        assert_eq!(
            held.settle(&none),
            Ok(false),
            "the calendar alone is not trusted"
        );
        assert_eq!(starts.read().commitments().len(), 1);
        let full = Tried::Refused(Refused::Full, String::new());
        assert_eq!(held.settle(&full), Ok(true));
        assert_eq!(starts.read().commitments(), []);
        assert!(!starts.need_care(now), "it said so itself");
    }

    #[test]
    fn only_one_holds_a_start_however_often_it_changes_hands() {
        use std::sync::atomic::{AtomicU32, Ordering};
        let directory = tempfile::tempdir().expect("directory");
        let starts = starts(&directory);
        let id = reserve(&starts, one("web", 1000)).start.id.clone();
        let (holders, times) = (AtomicU32::new(0), AtomicU32::new(0));
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    for _ in 0..200 {
                        let Some(held) = starts.take(&id) else {
                            continue;
                        };
                        assert_eq!(holders.fetch_add(1, Ordering::SeqCst), 0);
                        times.fetch_add(1, Ordering::SeqCst);
                        std::thread::yield_now();
                        holders.fetch_sub(1, Ordering::SeqCst);
                        drop(held);
                    }
                });
            }
        });
        assert!(times.into_inner() > 0);
        assert!(!starts.lock_file(&id).exists());
    }

    #[test]
    fn what_is_decided_of_a_start_goes_by_what_it_is_now() {
        let directory = tempfile::tempdir().expect("directory");
        let starts = starts(&directory);
        let waits = Start {
            state: State::Waiting,
            waits: Some(Waits::default()),
            ..one("web", 1000)
        };
        let mut held = reserve(&starts, waits);
        let choose = |_: &Ledger, start: &Start| {
            let first = start.waits.as_ref().and_then(|waits| waits.first);
            let start = Start {
                state: State::Chosen,
                ..start.clone()
            };
            (first, Some(start))
        };
        starts.move_first("web", 2000).expect("moved");
        let mut done = starts.read().starts.remove(0);
        done.state = State::Done;
        let waits = std::fs::read(starts.file(&done.id)).expect("start");
        starts.write(&done).expect("written");
        assert!(held.decide(choose).is_err(), "it does not wait any more");
        assert_eq!(starts.read().starts[0].state, State::Done);
        std::fs::write(starts.file(&done.id), waits).expect("written");
        assert_eq!(held.decide(choose), Ok(Some(2000)));
    }

    #[test]
    fn whoever_cancels_while_a_command_asks_is_told_to_end_that() {
        let directory = tempfile::tempdir().expect("directory");
        let starts = starts(&directory);
        let mut held = reserve(&starts, one("web", 1000));
        held.start.machine = Some("web".to_owned());
        held.turn(State::Made).expect("saved");
        held.start.note = Some("it ended".to_owned());
        held.finish().expect("saved");
        let error = starts.cancel("web").expect_err("it asks");
        assert!(error.contains("End that command"), "{error}");
        drop(held);
        let error = starts.cancel("web").expect_err("it ended");
        assert!(error.contains("nothing called web"), "{error}");
    }

    #[test]
    fn a_task_that_cannot_be_noted_as_given_gives_nothing_up() {
        let directory = tempfile::tempdir().expect("directory");
        let starts = starts(&directory);
        let mut held = reserve(&starts, one("web", 1000));
        held.turn(State::Made).expect("saved");
        // Nothing can be written there.
        let file = starts.file(&held.start.id);
        std::fs::remove_file(&file).expect("removed");
        std::fs::create_dir_all(file.join("in the way")).expect("directory");
        assert!(held.gives().is_err());
        assert_eq!(
            (held.start.state, held.is_cancelled()),
            (State::Made, false)
        );
    }

    #[test]
    fn nothing_was_made_only_after_the_same_time_by_the_steady_clock() {
        let begun = Clock {
            wall: 1_000_000,
            steady: 500,
        };
        let none = Tried::Refused(Refused::None, String::new());
        let settled = |unclear: Option<u64>, clock: Clock| {
            let mut start = one("web", begun.wall);
            start.ask(begun, None, true);
            start.settle(&Tried::Unclear(unclear, String::new()), begun);
            start.settle(&none, clock)
        };
        let at = |wall: u64, steady: u64| Clock {
            wall: begun.wall + wall,
            steady,
        };
        assert!(!settled(None, at(90_000, 510)), "the calendar was set");
        assert!(!settled(None, at(599, 1099)));
        assert!(settled(None, at(600, 1100)));
        // After a new start of the computer, at least the time since then has passed.
        assert!(!settled(None, at(9000, 400)));
        // The same holds for when a list must show it.
        let mut start = one("web", begun.wall);
        start.ask(begun, None, false);
        let shown = [at(90_000, 510), at(599, 1099), at(600, 1100)];
        assert_eq!(
            shown.map(|clock| start.is_shown(clock)),
            [false, false, true]
        );
        // The provider allows for more.
        let until = begun.wall + CREATE_WITHIN + 900;
        assert!(!settled(Some(until), at(700, 1200)));
        assert!(settled(Some(until), at(1200, 1700)));
    }

    #[test]
    fn a_reservation_follows_its_machine() {
        let directory = tempfile::tempdir().expect("directory");
        let starts = starts(&directory);
        let mut held = reserve(&starts, one("web", 1000));
        held.start.machine = Some("m1".to_owned());
        held.start.state = State::Done;
        held.save().expect("saved");
        drop(held);
        let commitment = || starts.read().starts.remove(0).commitment;
        starts.runs("one", "m1", 2000, 9000).expect("extended");
        assert_eq!(commitment().awake, [(1000, 9000)]);
        starts
            .runs("two", "m1", 2000, 99_000)
            .expect("another provider's");
        assert_eq!(commitment().ends(), 9000);
        starts.is_off("one", "m1", 3000).expect("stopped");
        assert_eq!(commitment().awake, [(1000, 3000)]);
        starts.is_now("one", "m1", "m2", "api").expect("renamed");
        starts.runs("one", "m2", 5000, 6000).expect("started");
        assert_eq!(commitment().awake, [(1000, 3000), (5000, 6000)]);
        starts.is_gone("one", "m2", 5500).expect("deleted");
        assert_eq!(commitment().ends(), 5500);
    }

    #[test]
    fn a_file_of_a_later_version_is_left_alone_and_can_be_released() {
        let directory = tempfile::tempdir().expect("directory");
        let starts = starts(&directory);
        drop(reserve(&starts, one("web", crate::cli::now())));
        std::fs::write(starts.file("later"), r#"{"version":2,"state":"dreaming"}"#)
            .expect("written");
        let ledger = starts.read();
        assert_eq!(
            (ledger.starts.len(), &*ledger.unread),
            (1, &["later".to_owned()][..])
        );
        assert_eq!(starts.release("later"), Ok(1));
        assert_eq!(starts.release("web"), Ok(1));
        let ledger = starts.read();
        assert!(ledger.commitments().is_empty() && ledger.unread.is_empty());
        assert_eq!(starts.release("web"), Ok(0));
    }

    #[test]
    fn old_starts_are_forgotten_once_they_cost_nothing() {
        let directory = tempfile::tempdir().expect("directory");
        let starts = starts(&directory);
        for (name, gone) in [("kept", None), ("gone", Some(2000))] {
            let mut held = reserve(&starts, one(name, 1000));
            held.start.state = State::Done;
            held.start.commitment.gone = gone;
            held.save().expect("saved");
        }
        let _ = starts.reserve(0, |_| ((), None)).expect("looked");
        let left: Vec<_> = starts
            .read()
            .starts
            .into_iter()
            .map(|start| start.name)
            .collect();
        assert_eq!(left, ["kept"], "its disk still costs something");
    }

    #[tokio::test]
    async fn a_start_whose_process_is_gone_is_found_or_given_back() {
        let directory = tempfile::tempdir().expect("directory");
        let starts = starts(&directory);
        let now = crate::cli::now();
        let mut fake = Fake::default().offering(&[]);
        fake.attempts = Attempts::Kept;
        let fakes = Fakes::new([("one", fake)]);
        // The provider was never asked for the first one.
        drop(reserve(&starts, one("early", now)));
        let mut ids = Vec::new();
        for name in ["made", "lost"] {
            let mut held = reserve(&starts, one(name, now));
            held.start.ask(Clock::now(), None, true);
            held.save().expect("saved");
            ids.push(held.start.id.clone());
        }
        let unclear = |starts: &Starts| {
            let unclear = starts.unclear(now).into_iter();
            unclear.map(|start| start.name).collect::<BTreeSet<_>>()
        };
        let names = |names: &[&str]| -> BTreeSet<String> {
            names.iter().map(|name| (*name).to_owned()).collect()
        };
        assert_eq!(unclear(&starts), names(&["made", "lost"]));
        let held = starts.take(&ids[0]).expect("free");
        assert_eq!(
            unclear(&starts),
            names(&["lost"]),
            "a command works on the other"
        );
        drop(held);
        fakes.appear("one", &ids[0], machine("m1", "made"));
        assert!(starts.need_care(now));
        starts.settle(&fakes.providers(), false).await;
        let state = |name: &str| {
            let all = starts.read().starts.into_iter();
            all.filter(|start| start.name == name)
                .map(|start| (start.state, start.machine))
                .next()
        };
        assert_eq!(state("early"), Some((State::Refused, None)));
        assert_eq!(state("made"), Some((State::Done, Some("m1".to_owned()))));
        assert_eq!(
            state("lost"),
            Some((State::Asked, None)),
            "it is not certain yet"
        );
    }

    #[tokio::test]
    async fn nothing_is_said_of_a_machine_that_is_gone() {
        let directory = tempfile::tempdir().expect("directory");
        let starts = starts(&directory);
        let fake = Fake {
            machines: vec![machine("m3", "there")],
            ..Fake::default().offering(&[])
        };
        let fakes = Fakes::new([("one", fake)]);
        let said = |id: &str, name: &str| {
            let mut held = reserve(&starts, one(name, crate::cli::now()));
            held.start.state = State::Made;
            held.start.machine = Some(id.to_owned());
            held.save().expect("saved");
            assert!(starts.sets_up("one", id), "its command works on it");
            drop(held);
            assert!(!starts.sets_up("one", id));
        };
        said("m1", "cstry");
        starts.is_now("one", "m1", "m1", "cstwo").expect("renamed");
        starts.is_gone("one", "m1", 5500).expect("deleted");
        said("m2", "elsewhere");
        said("m3", "there");
        let providers = fakes.providers();
        let mut told = BTreeSet::new();
        for start in starts.read().starts {
            let held = starts.take(&start.id).expect("free");
            if left_halfway(&providers, &held).await.expect("known") {
                told.insert(start.name);
            }
        }
        assert_eq!(told, BTreeSet::from(["there".to_owned()]));
        starts.settle(&providers, false).await;
        let read = starts.read().starts;
        assert!(read.iter().all(|start| start.state == State::Done));
        // The one that was deleted elsewhere costs nothing more.
        let gone = |name: &str| {
            let start = read.iter().find(|start| start.name == name);
            start.expect("start").commitment.gone
        };
        assert_eq!(gone("cstwo"), Some(5500));
        assert!(gone("elsewhere").is_some() && gone("there").is_none());
    }

    #[tokio::test]
    async fn a_start_that_was_finished_meanwhile_is_left_alone() {
        let directory = tempfile::tempdir().expect("directory");
        let starts = starts(&directory);
        let mut fake = Fake::default().offering(&[]);
        fake.attempts = Attempts::Kept;
        let fakes = Fakes::new([("one", fake)]);
        let mut held = reserve(&starts, one("web", crate::cli::now()));
        held.start.ask(Clock::now(), None, true);
        held.start.state = State::Done;
        held.save().expect("saved");
        let settled = settle_one(&fakes.providers(), held, false).await;
        assert_eq!(settled, Ok(()));
        assert!(
            !fakes
                .asked()
                .contains(&"plugin.one find-attempt".to_owned())
        );
        let start = starts.read().starts.remove(0);
        assert_eq!(start.state, State::Done);
        assert!(start.may_exist(start.at + 99_999), "its disk is kept");
    }

    #[tokio::test]
    async fn a_machine_that_shows_up_after_all_is_deleted() {
        let directory = tempfile::tempdir().expect("directory");
        let starts = starts(&directory);
        let now = crate::cli::now();
        let mut fake = Fake::default().offering(&[]);
        fake.attempts = Attempts::Kept;
        fake.machines = vec![machine("m1", "web")];
        let fakes = Fakes::new([("one", fake)]);
        let mut held = reserve(&starts, one("web", now));
        held.start.ask(Clock::now(), None, true);
        held.start.state = State::Refused;
        held.start.attempt.as_mut().expect("attempt").look_until = Some(now + 1000);
        held.save().expect("saved");
        let id = held.start.id.clone();
        drop(held);
        fakes.appear("one", &id, machine("m1", "web"));
        starts.settle(&fakes.providers(), false).await;
        assert!(
            fakes.changes().is_empty(),
            "only the background process looks for these"
        );
        starts.settle(&fakes.providers(), true).await;
        assert_eq!(fakes.changes(), ["delete m1"]);
        assert!(!starts.need_care(now));
    }
}

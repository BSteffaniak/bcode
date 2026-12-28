//! Giving a machine another size: a larger one when memory or disk is the limit, or whatever the user
//! wants.
//!
//! The disk stays, but everything that runs on the machine ends. So its agents are told first, and it
//! stops once none works, or after a while. Each step is noted in the machine's record before it is
//! done, so that another process goes on from there. When the new size does not work, the machine
//! starts with the one it had. Either way its agents are told what happened and which of their commands
//! were cut off.
//!
//! Where a provider cannot do that to a machine, its work moves on to a new one, as it does before a
//! machine ends (see `next`).
//!
//! What the user agreed to is one size of one machine, at one place and one price. When any of that is
//! another one before the change begins, nothing is done and they are asked again.
use crate::{
    carry::{all_saved, its_target, saves_from_now},
    cli::{printable, settings_of, started, stopped, usual_lifetime},
    config::{MachinesConfig, Settings, SizeUp},
    next::{self, Moving},
    placement::{
        going,
        larger::{costs, described, hourly, is_covered, is_free, larger},
        limits::Costs,
        size::priced,
        starts::{Next, Starts},
    },
    providers::{Begun, Provider},
    record::{self, Record},
    rest,
    short::{self, Short, gigabytes},
    work::{self, InUse, LookedOver, Runs},
};
use bcode_client::BcodeClient;
use bcode_machine_models::{
    Ability, AgentAsk, AgentAskKind, Machine, MachineState, Size, SizesRequest,
};
use bcode_session_models::SessionId;
use serde::{Deserialize, Serialize};
use std::fmt::Write as _;

/// What each question's name begins with, for `bcode machine answer`.
pub const ASK: &str = "size-up";
/// How long agents may bring what they do to an end, in seconds.
pub const NOTICE: u64 = 15 * 60;
/// Seconds between two looks while they do.
pub const AGAIN: u64 = 30;
/// How long nobody is asked again after a refusal or a failure, in seconds.
const QUIET: u64 = 24 * 60 * 60;
/// How long a machine is tried to start again, in seconds.
const TRIED: u64 = 24 * 60 * 60;
/// The least time that a machine gets when it starts again, in seconds.
const LEAST: u64 = 60 * 60;
/// Most commands that an agent is told of.
const MOST_CUT: usize = 10;

/// What is known of a machine's next size.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(default)]
pub struct Sizing {
    /// The user is asked for it.
    pub asks: Option<Asked>,
    /// It is being done.
    pub doing: Option<Doing>,
    /// Nothing is done or asked by itself before this UNIX-seconds time.
    pub quiet_until: u64,
    /// Why it has no larger size.
    pub problem: Option<String>,
}

/// A question for the user.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(default)]
pub struct Asked {
    /// What it is called. Each has its own name, so that an answer is only for what was read.
    pub id: String,
    /// The provider's name for the size.
    pub to: String,
    /// The work moves on to a new machine.
    pub moves: bool,
    /// Where that would be.
    pub place: String,
    /// What it was told to cost.
    pub costs: Costs,
    pub text: String,
    /// What the provider wants the user to know first is in the text.
    pub tells_all: bool,
    /// What the machine has too little of. Empty when that is not why.
    pub why: String,
}

/// How far a change is.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Step {
    /// Its agents bring what they do to an end.
    #[default]
    Waits,
    /// It is told to stop.
    Stops,
    /// It is off, and starts with the new size.
    Starts,
    /// It starts with the size that it had.
    Returns,
    /// It runs, and its agents are told.
    Tells,
}

/// A change that is under way.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(default)]
#[allow(clippy::struct_excessive_bools)] // Each is a fact of its own.
pub struct Doing {
    /// The provider's name for the new size.
    pub to: String,
    /// The same for the one before, where that is known.
    pub from: Option<String>,
    pub step: Step,
    /// Where the new machine is, and what the size costs, as the user or a rule agreed to.
    pub place: String,
    pub costs: Costs,
    /// The user wants it.
    pub agreed: bool,
    /// They also know what the provider wants them to, or want it whatever that is.
    pub knows: bool,
    /// Nobody waits for its agents.
    pub at_once: bool,
    /// It was off, and stays so when the new size does not work.
    pub was_off: bool,
    /// The work moves on to a new machine.
    pub moves: bool,
    /// Since when, in UNIX seconds.
    pub since: u64,
    /// What it had too little of, if that is why.
    pub why: Option<String>,
    /// When it was to end by itself.
    pub ends: Option<u64>,
    /// For how many hours it is to run instead.
    pub hours: Option<f64>,
    /// These know that it stops soon.
    pub told: Vec<SessionId>,
    /// These are still to be told what happened. Each is told at most once.
    pub untold: Vec<SessionId>,
    /// Sessions there wait for a usage limit, and go on with Bcode.
    pub limited: bool,
    /// It was off meanwhile, so that everything that ran there ended.
    pub ended: bool,
    /// What ran when it stopped.
    pub cut: Vec<Runs>,
    /// Why the new size did not work.
    pub failed: Option<String>,
    /// What the provider wants the user to know before that.
    pub asks: Option<String>,
    /// What was reserved for it before, if something was.
    pub before: Option<Costs>,
    pub is_reserved: bool,
}

/// What came of a step.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Stand {
    /// It goes on later.
    Waits,
    /// It is over: the machine has its new size, or this is why not.
    Done(Result<(), String>),
}

/// Whether a machine is looked at for this.
pub fn is_wanted(provider: &Provider<'_>, config: &MachinesConfig) -> bool {
    !provider.info.existing && config.size_up.unwrap_or_default() != SizeUp::Off
}

/// What the user should know of a machine: what it lacks, and what happens or could happen for that.
pub fn noted(
    provider: &str,
    name: &str,
    record: &Record,
    short: &Short,
    now: u64,
) -> Option<String> {
    let sizing = &record.sizing;
    if let Some(doing) = &sizing.doing {
        let to = &doing.to;
        return Some(match doing.step {
            Step::Waits if doing.moves => {
                format!("its work moves on to a machine of the size {to}, which gets ready")
            }
            Step::Waits => format!("gets the size {to} once its agents can stop"),
            Step::Returns => format!("starts again as it was, as the size {to} did not work"),
            _ => format!("gets the size {to} now"),
        });
    }
    let mut text = short.told(now)?;
    if let Some(asked) = &sizing.asks {
        let _ = write!(
            text,
            "; `bcode machine answer {provider}/{name} {} --approve` gives it the size {}, {}",
            asked.id,
            asked.to,
            priced_at(&asked.costs)
        );
    } else if let Some(problem) = &sizing.problem {
        let _ = write!(text, "; {problem}");
    }
    Some(text)
}

/// The same for a machine by its record here.
pub fn noted_of(provider: &Provider<'_>, machine: &Machine) -> Option<String> {
    let id = &provider.info.provider_id;
    let record = record::load(id, machine).unwrap_or_default();
    let short = Short::load(id, &machine.id);
    noted(id, &machine.name, &record, &short, crate::cli::now())
}

/// The question for the user, as if an agent there asked it.
pub fn ask_of(record: &Record) -> Option<AgentAsk> {
    let asked = record.sizing.asks.as_ref()?;
    Some(AgentAsk {
        id: asked.id.clone(),
        kind: AgentAskKind::Permission,
        text: asked.text.clone(),
    })
}

/// Do what the user answered: the change begins at the next good moment, or nobody asks for a while. An
/// agent cannot agree for the user.
///
/// # Errors
/// When that is not asked any more, when an agent agrees, or when that cannot be noted.
pub fn answer(
    provider: &Provider<'_>,
    machine: &Machine,
    ask: &str,
    agrees: bool,
    by_agent: bool,
    now: u64,
) -> Result<String, String> {
    if agrees && by_agent {
        return Err("only the user decides what a machine may cost, and no agent".to_owned());
    }
    let id = &provider.info.provider_id;
    let mut record = record::load(id, machine).unwrap_or_default();
    let Some(asked) = record.sizing.asks.take() else {
        return Err(format!("{}: nobody asks for another size", machine.name));
    };
    if asked.id != ask {
        return Err(format!(
            "this is not asked any more, but {}: {}",
            asked.id, asked.text
        ));
    }
    let said = if agrees {
        let said = format!("it gets the size {}", asked.to);
        record.sizing.doing = Some(Doing {
            to: asked.to,
            moves: asked.moves,
            place: asked.place,
            costs: asked.costs,
            agreed: true,
            knows: asked.tells_all,
            since: now,
            why: Some(asked.why).filter(|why| !why.is_empty()),
            ..Doing::default()
        });
        record.sizing.problem = None;
        said
    } else {
        record.sizing.quiet_until = now + QUIET;
        record.sizing.problem = Some("you kept its size".to_owned());
        "it keeps its size".to_owned()
    };
    record::save(provider, machine, &record)?;
    Ok(said)
}

/// The user stopped the machine, so that nothing starts it again.
pub fn is_over(provider: &str, id: &str, record: &mut Record) {
    if let Some(doing) = record.sizing.doing.take() {
        if let Some(before) = &doing.before {
            let _ = Starts::here().has_as_before(provider, id, before);
        }
        // Its work was to move on only for that.
        record.moves_on &= !doing.moves;
    }
    record.sizing.asks = None;
}

/// The sizes that a machine may have, as its provider tells them.
pub struct Sizes {
    /// The one it has, by its name.
    pub now: Option<String>,
    /// All that the provider tells of, with prices of the user where it tells none.
    pub all: Vec<Size>,
    /// The names of those that this machine can start with.
    pub in_place: Vec<String>,
    /// Why others are not among them.
    pub why: Option<String>,
    /// Where a new machine for its work would be: the target of this one, else its provider.
    pub place: String,
}

impl Sizes {
    pub async fn of(
        settings: &Settings,
        provider: &Provider<'_>,
        machine: &Machine,
        record: &Record,
    ) -> Result<Self, String> {
        let request = SizesRequest {
            project: record.project.clone(),
            origin: record.origin.clone(),
        };
        let mut all = match provider.sizes(request).await {
            Some(told) => told?.sizes,
            None => Vec::new(),
        };
        let own = Starts::here().of_machine(&provider.info.provider_id, &machine.id);
        let target = own
            .as_ref()
            .and_then(|start| start.commitment.target.as_ref());
        let target = target.and_then(|name| settings.placement.targets.get(name));
        let price = target.and_then(|target| target.price.as_ref());
        for size in &mut all {
            size.price = priced(size.price.take(), price);
        }
        let (now, in_place, why) = match provider.sizes_for(&machine.id).await {
            Some(told) => {
                let told = told?;
                (told.now, told.sizes, told.why)
            }
            None => (None, Vec::new(), None),
        };
        Ok(Self {
            now: now.or_else(|| own.and_then(|start| start.size)),
            all,
            in_place,
            why,
            place: its_target(settings, record, &provider.info.provider_id)
                .unwrap_or_else(|| provider.info.provider_id.clone()),
        })
    }

    /// What a size costs, or that nobody knows.
    pub fn costs(&self, name: &str) -> Costs {
        self.find(name).map_or_else(
            || Costs {
                size: Some(name.to_owned()),
                ..Costs::default()
            },
            costs,
        )
    }

    /// Whether what was agreed to is still what it would be.
    fn holds(&self, doing: &Doing) -> bool {
        is_covered(&doing.costs, &self.costs(&doing.to))
            && (!doing.moves || doing.place == self.place)
    }

    /// The question whether a machine gets this size, with all that the user has to know.
    pub fn question(
        &self,
        provider: &Provider<'_>,
        name: &str,
        (to, moves): (&str, bool),
        why: &str,
    ) -> Asked {
        let size = self.find(to);
        let wanted = size.map_or_else(|| to.to_owned(), described);
        let compared = size.map_or_else(|| UNKNOWN.to_owned(), |size| self.compared(size));
        let because = if why.is_empty() {
            String::new()
        } else {
            format!("{why}. ")
        };
        let mut text = format!("{name}: {because}Give it the size {wanted}? {compared} ");
        if moves {
            let _ = write!(
                text,
                "Its provider cannot change this machine, so its work moves on to a new one at {}, \
                 and this one is deleted. Files and Git state move, but what Git ignores, such as \
                 builds, does not. Both run until the new one is ready.",
                self.place
            );
        } else {
            text.push_str(IN_PLACE);
            for loss in losses(provider).unwrap_or_default() {
                let _ = write!(text, " It may lose something: {loss}");
            }
        }
        Asked {
            id: new_id(),
            to: to.to_owned(),
            moves,
            place: self.place.clone(),
            costs: self.costs(to),
            text: printable(&text),
            tells_all: false,
            why: why.to_owned(),
        }
    }

    pub fn find(&self, name: &str) -> Option<&Size> {
        self.all.iter().find(|size| size.value == name)
    }

    fn its(&self) -> Option<&Size> {
        self.find(self.now.as_deref()?)
    }

    pub fn is_in_place(&self, name: &str) -> bool {
        self.in_place.iter().any(|size| size == name)
    }

    /// Whether the machine certainly costs no more with this size.
    pub fn is_free(&self, new: &Size) -> bool {
        self.its()
            .is_some_and(|its| is_free(&costs(its), &costs(new)))
    }

    /// What it would cost, beside what it costs.
    pub fn compared(&self, new: &Size) -> String {
        let new = hourly(&costs(new));
        let old = self.its().and_then(|its| hourly(&costs(its)));
        match (new, old) {
            (Some(new), Some(old)) if new == old => format!("That costs the same: {new}."),
            (Some(new), Some(old)) => format!("That costs {new}, and now it is {old}."),
            (Some(new), None) => format!("That costs {new}."),
            (None, _) => UNKNOWN.to_owned(),
        }
    }
}

const UNKNOWN: &str = "What that costs is not known.";
/// How agents and what they run are treated, for whoever is asked.
const IN_PLACE: &str = "Its disk stays. Its agents are told before it stops, and what runs then has to \
                        run again, also in open terminals.";

/// A name for a question that no other has.
fn new_id() -> String {
    let id = SessionId::new().to_string();
    let end = id.rsplit('-').next().unwrap_or_default();
    format!("{ASK}-{}", end.get(..8).unwrap_or(end))
}

/// What an hour costs, after a comma.
fn priced_at(costs: &Costs) -> String {
    hourly(costs).map_or_else(
        || "whose price is not known".to_owned(),
        |price| format!("which costs {price}"),
    )
}

/// What a machine loses when it stops and starts, or whether it cannot do that.
fn losses(provider: &Provider<'_>) -> Result<Vec<String>, String> {
    let both = [Ability::Stop, Ability::Start];
    for ability in both {
        provider.able(ability, None)?;
    }
    if provider.info.disposable {
        return Err(provider.says("a machine keeps nothing when it stops"));
    }
    Ok(both.iter().filter_map(|it| provider.loses(*it)).collect())
}

/// Whether a size may be taken without a question, though it costs more. What nobody knows the price of
/// was not allowed by any limit.
fn is_within(config: &MachinesConfig, size: &Size) -> bool {
    if config.size_up != Some(SizeUp::Automatic) {
        return false;
    }
    let its = costs(size);
    #[allow(clippy::cast_precision_loss)] // No memory is that large.
    let memory = size.memory_bytes.map(|bytes| bytes as f64 / 1e9);
    let within = |most: Option<f64>, there: Option<f64>| {
        most.is_none_or(|most| there.is_some_and(|there| there <= most))
    };
    // Without any limit, nothing was allowed.
    (config.size_up_memory_gb.or(config.size_up_hourly)).is_some()
        && its.hour.is_some()
        && within(config.size_up_memory_gb, memory)
        && within(config.size_up_hourly, its.hour)
}

/// Everything that changing the size of machines needs.
#[derive(Clone, Copy)]
pub struct Sizer<'s, 'a> {
    pub client: &'s BcodeClient,
    pub settings: &'s Settings,
    pub provider: &'s Provider<'a>,
}

impl Sizer<'_, '_> {
    fn id(&self) -> &str {
        &self.provider.info.provider_id
    }

    fn record(&self, machine: &Machine) -> Record {
        record::load(self.id(), machine).unwrap_or_default()
    }

    /// See to a machine that runs, after a look at it: begin with a larger size, or ask for one, when it
    /// has too little.
    ///
    /// # Errors
    /// When that cannot be found out or noted.
    pub async fn see(
        &self,
        machine: &Machine,
        looked: &LookedOver,
        now: u64,
    ) -> Result<(), String> {
        let (record, config) = settings_of(self.settings, self.provider, machine)?;
        let Some(mut record) = record.filter(|_| is_wanted(self.provider, &config)) else {
            return Ok(());
        };
        let short = Short::load(self.id(), &machine.id);
        let lacks = short.lacks(now);
        let sizing = &mut record.sizing;
        if !lacks.any() {
            // What was asked is no longer the case.
            let is_over = sizing
                .asks
                .as_ref()
                .is_some_and(|asked| !asked.why.is_empty());
            if is_over {
                sizing.asks = None;
            }
            if sizing.problem.take().is_some() || is_over {
                record::save(self.provider, machine, &record)?;
            }
            return Ok(());
        }
        if now < sizing.quiet_until || sizing.asks.is_some() || sizing.doing.is_some() {
            return Ok(());
        }
        let why = short.told(now).unwrap_or_default();
        let sizes = Sizes::of(self.settings, self.provider, machine, &record).await?;
        let losses = losses(self.provider);
        let in_place = sizes
            .all
            .iter()
            .filter(|size| sizes.is_in_place(&size.value));
        let in_place = larger(in_place, sizes.its(), &short, lacks).filter(|_| losses.is_ok());
        let size = in_place.or_else(|| larger(sizes.all.iter(), sizes.its(), &short, lacks));
        let Some(size) = size else {
            let more = match (lacks.memory, lacks.disk) {
                (true, true) => "memory and disk",
                (true, false) => "memory",
                _ => "disk",
            };
            let because = sizes.why.map_or_else(String::new, |why| format!(": {why}"));
            let problem = format!("there is no size with more {more} for it{because}");
            return self.gives_up(machine, &problem, now);
        };
        let moves = in_place.is_none();
        let losses = losses.unwrap_or_default();
        let is_allowed = sizes.is_free(size) || is_within(&config, size);
        if is_allowed && !moves && losses.is_empty() {
            // Somebody who has it open, or their own broker on it, is not interrupted unasked.
            let is_open = looked.has_terminal
                || looked.in_use.shown.is_some()
                || rest::unused(self.id(), &machine.id).is_none();
            if is_open || self.provider.has_no_broker(&machine.id).await.is_err() {
                return Ok(());
            }
            eprintln!("{}: {why}. It gets the size {}", machine.name, size.value);
            record.sizing.doing = Some(Doing {
                to: size.value.clone(),
                place: sizes.place.clone(),
                costs: costs(size),
                since: now,
                why: Some(why),
                ..Doing::default()
            });
            record::save(self.provider, machine, &record)?;
            return self.go_on(machine.clone(), now).await.map(drop);
        }
        let wanted = (&*size.value, moves);
        let asked = sizes.question(self.provider, &machine.name, wanted, &why);
        record.sizing.problem = None;
        eprintln!("{}", asked.text);
        record.sizing.asks = Some(asked);
        record::save(self.provider, machine, &record)
    }

    /// What was agreed to is not what it would be now, so nothing is done and the user is asked again.
    fn asks_anew(&self, machine: &Machine, sizes: &Sizes) -> Result<String, String> {
        let mut record = self.record(machine);
        let Some(doing) = record.sizing.doing.take() else {
            return Err(format!("{}: its new size was given up", machine.name));
        };
        if let Some(before) = &doing.before {
            Starts::here().has_as_before(self.id(), &machine.id, before)?;
        }
        let why = doing.why.unwrap_or_default();
        let wanted = (&*doing.to, doing.moves);
        let mut asked = sizes.question(self.provider, &machine.name, wanted, &why);
        asked.text = format!("{} It was to be another price or place before.", asked.text);
        let said = format!(
            "nothing is done, as its price or place changed. `bcode machine answer {}/{} {}` shows \
             what it would be now",
            self.id(),
            machine.name,
            asked.id
        );
        eprintln!("{}", asked.text);
        record.sizing.asks = Some(asked);
        record::save(self.provider, machine, &record)?;
        Ok(said)
    }

    /// Nothing is done for a machine for now, for this reason.
    fn gives_up(&self, machine: &Machine, problem: &str, now: u64) -> Result<(), String> {
        let mut record = self.record(machine);
        if let Some(before) = record.sizing.doing.take().and_then(|doing| doing.before) {
            Starts::here().has_as_before(self.id(), &machine.id, &before)?;
        }
        record.sizing.problem = Some(printable(problem));
        record.sizing.quiet_until = now + QUIET;
        eprintln!("{}: {problem}", machine.name);
        record::save(self.provider, machine, &record)
    }

    /// Go on with a change from the step that is noted, as far as that is possible now.
    ///
    /// # Errors
    /// When a step has to be tried again. Nothing is lost by that.
    pub async fn go_on(&self, machine: Machine, now: u64) -> Result<Stand, String> {
        let Some(_claim) = record::claim_size(self.id(), &machine.id) else {
            return Ok(Stand::Waits);
        };
        Box::pin(self.steps(machine, now)).await
    }

    async fn steps(&self, mut machine: Machine, now: u64) -> Result<Stand, String> {
        loop {
            let record = self.record(&machine);
            let Some(doing) = record.sizing.doing.clone() else {
                let problem = record.sizing.problem;
                return Ok(Stand::Done(problem.map_or(Ok(()), Err)));
            };
            let failed = |why: &str| {
                self.gives_up(&machine, why, now)?;
                Ok(Stand::Done(Err(why.to_owned())))
            };
            match doing.step {
                Step::Waits if doing.moves => return self.begin_to_move(&machine, now).await,
                Step::Waits => {
                    if !doing.is_reserved {
                        let sizes =
                            Sizes::of(self.settings, self.provider, &machine, &record).await?;
                        if !sizes.holds(&doing) {
                            return self
                                .asks_anew(&machine, &sizes)
                                .map(|why| Stand::Done(Err(why)));
                        }
                        if let Err(error) = self.reserve(&machine, &doing, sizes).await {
                            return failed(&format!("it keeps its size: {error}"));
                        }
                    }
                    if doing.was_off {
                        self.turn(&machine, |doing| doing.step = Step::Starts)?;
                        continue;
                    }
                    if machine.state == MachineState::Starting {
                        return Ok(Stand::Waits);
                    }
                    if machine.state != MachineState::Running {
                        return failed("it is off, so it keeps its size");
                    }
                    match self.is_time(&machine, now).await {
                        Ok(None) => return Ok(Stand::Waits),
                        Ok(Some(in_use)) => {
                            if let Err(error) = self.leaves(&machine, &in_use).await {
                                // Its agents may know already, and have ended what they did.
                                self.turn(&machine, |doing| {
                                    doing.note(&in_use, Vec::new());
                                    doing.failed = Some(error);
                                    doing.step = Step::Tells;
                                })?;
                            }
                        }
                        Err(error) if now < doing.since + TRIED => return Err(error),
                        Err(error) => return failed(&format!("it keeps its size: {error}")),
                    }
                }
                Step::Stops => machine = self.stops(machine).await?,
                Step::Starts => machine = self.starts(machine).await?,
                Step::Returns => machine = self.returns(machine, now).await?,
                Step::Tells => return self.tells(machine, now).await,
            }
        }
    }

    /// Note something of the change, before it is done.
    fn turn(&self, machine: &Machine, change: impl FnOnce(&mut Doing)) -> Result<Doing, String> {
        let mut record = self.record(machine);
        let Some(doing) = &mut record.sizing.doing else {
            return Err(format!("{}: its new size was given up", machine.name));
        };
        change(doing);
        let doing = doing.clone();
        record::save(self.provider, machine, &record)?;
        Ok(doing)
    }

    /// Reserve what the new size costs, before anything changes, and note what there was before.
    async fn reserve(&self, machine: &Machine, doing: &Doing, sizes: Sizes) -> Result<(), String> {
        let record = self.record(machine);
        let mut new = sizes.costs(&doing.to);
        let request = bcode_machine_models::RoomRequest {
            size: Some(doing.to.clone()),
            project: record.project.clone(),
            origin: record.origin.clone(),
        };
        if let Some(Ok(room)) = self.provider.room(request).await {
            let pools = room.pools.into_iter();
            new.takes = pools.map(|pool| (pool.id, pool.takes)).collect();
        }
        let start = Starts::here().of_machine(self.id(), &machine.id);
        let reserved = start.map(|start| start.commitment.ends());
        let clock = crate::cli::now();
        let until = if doing.was_off {
            Some(clock + usual_lifetime(self.settings, self.provider, machine, doing.hours)?)
        } else {
            None
        };
        let config = &self.settings.placement;
        let before = going::reserve_size(config, self.provider, machine, &new, until).await?;
        self.turn(machine, |doing| {
            doing.is_reserved = true;
            doing.before = before;
            doing.from = sizes.now;
            doing.ends = machine.stops_at.or(reserved).filter(|ends| *ends > clock);
        })?;
        Ok(())
    }

    /// Whether the machine may stop now, and who is busy there then. Its agents are told the first time.
    async fn is_time(&self, machine: &Machine, now: u64) -> Result<Option<InUse>, String> {
        let looked = work::look_over(self.provider, machine, None).await?;
        let doing = self.record(machine).sizing.doing.unwrap_or_default();
        let working = &looked.in_use.working;
        let is_quiet = working.is_empty() && looked.is_known;
        // Nobody may have seen to this for long, and they get their time all the same.
        let is_first = doing.told.is_empty() && !working.is_empty();
        if doing.at_once || is_quiet || !is_first && now >= doing.since + NOTICE {
            return Ok(Some(looked.in_use));
        }
        if is_first {
            self.turn(machine, |doing| doing.since = now)?;
        }
        for session in working.iter().filter(|id| !doing.told.contains(id)) {
            // Each is told once at most, whatever comes of it.
            self.turn(machine, |doing| doing.told.push(*session))?;
            let text = format!(
                "This machine gets the size {}{}. For that it stops for a few minutes: files stay, \
                 but every program that runs ends. Begin nothing long now, bring what you do to a \
                 point from which it can go on, and end your turn. You get a message when it is back. \
                 It stops in {} minutes at the latest.",
                doing.to,
                (doing.why.as_ref()).map_or_else(String::new, |why| format!(", as {why}")),
                NOTICE / 60
            );
            if let Err(error) = work::tell(self.provider, machine, *session, &text, true).await {
                eprintln!(
                    "{}: could not tell session {session}: {error}",
                    machine.name
                );
            }
        }
        Ok(None)
    }

    /// Save the work, note what runs, and end what agents still do.
    async fn leaves(&self, machine: &Machine, in_use: &InUse) -> Result<(), String> {
        let mut record = self.record(machine);
        if record.work.is_some() {
            // What cannot be saved stays on the disk all the same.
            let saved = all_saved(self.provider, machine, &mut record).await;
            saved.map_err(|error| format!("its work could not be saved: {error}"))?;
        }
        let cut = self.runs_there(machine).await;
        if !in_use.working.is_empty() {
            work::pause(self.provider, machine, false).await?;
        }
        self.turn(machine, |doing| {
            doing.note(in_use, cut);
            doing.step = Step::Stops;
        })?;
        Ok(())
    }

    /// What agents run there. Without an answer they are told that everything ended.
    async fn runs_there(&self, machine: &Machine) -> Vec<Runs> {
        work::runs(self.provider, machine)
            .await
            .unwrap_or_else(|error| {
                eprintln!("{}: what runs there is not known: {error}", machine.name);
                Vec::new()
            })
    }

    async fn stops(&self, machine: Machine) -> Result<Machine, String> {
        let name = &machine.name;
        if machine.state == MachineState::Running {
            eprintln!("{name}: stopping, as it gets another size");
            self.agrees();
            let stop = self.provider.stop(&machine.id).await;
            if let Err(error) = stop {
                let there = self.provider.get(&machine.id).await?;
                if there.state == MachineState::Running {
                    self.turn(&machine, |doing| {
                        doing.failed = Some(format!("it did not stop: {error}"));
                        doing.step = Step::Tells;
                    })?;
                    return Ok(there);
                }
            }
        }
        let there = self.provider.get(&machine.id).await?;
        let there = stopped(self.provider, there).await?;
        self.turn(&there, |doing| {
            doing.ended = true;
            doing.step = Step::Starts;
        })?;
        Ok(there)
    }

    /// The user knows what stopping and starting may lose, or it loses nothing.
    fn agrees(&self) {
        self.provider.agree(Ability::Stop);
        self.provider.agree(Ability::Start);
    }

    /// Seconds for which it runs when it starts again.
    fn lifetime(&self, machine: &Machine, doing: &Doing) -> Result<u64, String> {
        let left = doing
            .ends
            .map(|ends| ends.saturating_sub(crate::cli::now()));
        left.filter(|_| doing.hours.is_none()).map_or_else(
            || usual_lifetime(self.settings, self.provider, machine, doing.hours),
            |left| Ok(left.max(LEAST)),
        )
    }

    async fn starts(&self, machine: Machine) -> Result<Machine, String> {
        let doing = self.record(&machine).sizing.doing.unwrap_or_default();
        if matches!(
            machine.state,
            MachineState::Running | MachineState::Starting
        ) {
            // An earlier attempt got so far, or somebody else started it.
            self.turn(&machine, |doing| doing.step = Step::Tells)?;
            return Ok(machine);
        }
        let lifetime = self.lifetime(&machine, &doing)?;
        eprintln!("{}: starting with the size {}", machine.name, doing.to);
        self.agrees();
        let begun = (self.provider)
            .start_sized(&machine, &doing.to, lifetime, doing.knows)
            .await;
        let (failed, asks) = match begun {
            Ok(Begun::On(machine)) => {
                self.turn(&machine, |doing| doing.step = Step::Tells)?;
                return Ok(machine);
            }
            Ok(Begun::Asks(ask)) => (ask.clone(), Some(ask)),
            Err(error) => (error, None),
        };
        eprintln!("{}: {failed}", machine.name);
        let there = self.provider.get(&machine.id).await.unwrap_or(machine);
        let is_on = matches!(there.state, MachineState::Running | MachineState::Starting);
        self.turn(&there, |doing| {
            // One that starts all the same is asked for its size later.
            doing.step = if is_on { Step::Tells } else { Step::Returns };
            doing.failed = Some(failed);
            doing.asks = asks;
        })?;
        Ok(there)
    }

    /// Start it as it was. It is tried again and again, as its work is there.
    async fn returns(&self, machine: Machine, now: u64) -> Result<Machine, String> {
        let doing = self.record(&machine).sizing.doing.unwrap_or_default();
        let is_on = matches!(
            machine.state,
            MachineState::Running | MachineState::Starting
        );
        if is_on || doing.was_off {
            self.turn(&machine, |doing| doing.step = Step::Tells)?;
            return Ok(machine);
        }
        let machine = stopped(self.provider, machine).await?;
        let lifetime = self.lifetime(&machine, &doing)?;
        eprintln!("{}: starting it as it was", machine.name);
        self.agrees();
        let has = match self.provider.sizes_for(&machine.id).await {
            Some(Ok(told)) => told.now,
            _ => None,
        };
        let begun = match &doing.from {
            // It may have the new size already, though it did not start.
            Some(from) if has.as_ref() != Some(from) && has.is_some() => {
                (self.provider)
                    .start_sized(&machine, from, lifetime, true)
                    .await
            }
            _ => self.provider.start(&machine, lifetime, true).await,
        };
        let error = match begun {
            Ok(Begun::On(machine)) => {
                self.turn(&machine, |doing| doing.step = Step::Tells)?;
                return Ok(machine);
            }
            Ok(Begun::Asks(ask)) => ask,
            Err(error) => error,
        };
        let failed = doing.failed.unwrap_or_default();
        let (name, id) = (&machine.name, self.id());
        let error = format!(
            "it is off: {failed}. It did not start as it was either: {error}. Its disk is there; \
             `bcode machine start {id}/{name}` starts it"
        );
        if now >= doing.since + TRIED {
            self.gives_up(&machine, &error, now)?;
        }
        Err(format!("{name}: {error}"))
    }

    /// It runs, or stays off as it was: tell its agents and the user what came of it.
    async fn tells(&self, machine: Machine, now: u64) -> Result<Stand, String> {
        let doing = self.record(&machine).sizing.doing.unwrap_or_default();
        let is_off = doing.was_off && doing.failed.is_some() && !is_starting(&machine);
        let machine = if is_off {
            Starts::here().is_off(self.id(), &machine.id, crate::cli::now())?;
            machine
        } else {
            let on = Box::pin(started(
                self.client,
                self.settings,
                self.provider,
                machine.clone(),
            ));
            match on.await {
                Ok(machine) => machine,
                Err(error) => {
                    let there = self.provider.get(&machine.id).await?;
                    if doing.failed.is_none() && !is_starting(&there) {
                        // It cannot run with the new size.
                        self.turn(&there, |doing| {
                            doing.failed = Some(error);
                            doing.step = Step::Returns;
                        })?;
                        let there = self.returns(there, now).await?;
                        return Box::pin(self.tells(there, now)).await;
                    }
                    return Err(error);
                }
            }
        };
        let has = match self.provider.sizes_for(&machine.id).await {
            Some(Ok(told)) => told.now,
            _ => None,
        };
        let failed = match (doing.failed, &has) {
            // It did all the same.
            (Some(_), Some(has)) if *has == doing.to && !is_off => None,
            (None, Some(has)) if *has != doing.to => Some(format!("it has the size {has}")),
            (failed, _) => failed,
        };
        let failed = self.turn(&machine, |doing| doing.failed = failed)?.failed;
        let starts = Starts::here();
        if failed.is_none() {
            let record = self.record(&machine);
            let sizes = Sizes::of(self.settings, self.provider, &machine, &record);
            let wished = sizes.await.ok().and_then(|sizes| {
                #[allow(clippy::cast_precision_loss)] // No memory is that large.
                let memory = sizes
                    .find(&doing.to)?
                    .memory_bytes
                    .map(|bytes| bytes as f64);
                memory
            });
            let grew = doing.why.is_some();
            let wished = wished.filter(|_| grew);
            starts.has_size(self.id(), &machine.id, grew, wished)?;
            short::forget(self.id(), &machine.id);
        } else if let Some(before) = &doing.before {
            starts.has_as_before(self.id(), &machine.id, before)?;
        }
        if !is_off {
            self.agents_go_on(&machine).await?;
        }
        self.is_done(&machine, now)
    }

    /// Tell the agents of a machine that runs again.
    async fn agents_go_on(&self, machine: &Machine) -> Result<(), String> {
        if let Err(error) = going::before_a_task(self.provider, machine).await {
            eprintln!("{error}");
        }
        // It may have more than its provider says.
        if let Err(error) = work::look_at_use(self.provider, machine).await {
            eprintln!("{}: its real size is not known: {error}", machine.name);
        }
        let real = Short::load(self.id(), &machine.id).memory;
        let mut doing = self.record(machine).sizing.doing.unwrap_or_default();
        if doing.limited {
            work::start_bcode(self.provider, machine).await?;
        }
        while let Some(session) = doing.untold.pop() {
            let text = doing.message(session, real);
            self.turn(machine, |doing| doing.untold.retain(|id| *id != session))?;
            if let Err(error) = work::tell(self.provider, machine, session, &text, false).await {
                eprintln!(
                    "{}: could not tell session {session} to go on: {error}",
                    machine.name
                );
            }
        }
        Ok(())
    }

    /// Nothing is left to do.
    fn is_done(&self, machine: &Machine, now: u64) -> Result<Stand, String> {
        let mut record = self.record(machine);
        let doing = record.sizing.doing.take().unwrap_or_default();
        let name = &machine.name;
        let done = match (doing.failed, doing.asks) {
            (None, _) => {
                eprintln!("{name}: it has the size {} now", doing.to);
                *record.sizing = Sizing::default();
                Ok(())
            }
            (Some(failed), asks) => {
                let problem = format!("it could not get the size {}: {failed}", doing.to);
                eprintln!("{name}: {problem}");
                record.sizing.asks = asks.map(|ask| Asked {
                    id: new_id(),
                    text: printable(&format!(
                        "{name}: give it the size {}, {}? {ask} {IN_PLACE}",
                        doing.to,
                        priced_at(&doing.costs)
                    )),
                    to: doing.to,
                    moves: false,
                    place: doing.place,
                    costs: doing.costs,
                    tells_all: true,
                    why: doing.why.unwrap_or_default(),
                });
                record.sizing.problem = Some(printable(&problem));
                record.sizing.quiet_until = now + QUIET;
                Err(problem)
            }
        };
        record::save(self.provider, machine, &record)?;
        Ok(Stand::Done(done))
    }

    /// Have the work of a machine move on to a new one with the wanted size. The rest is done where work
    /// moves on.
    async fn begin_to_move(&self, machine: &Machine, now: u64) -> Result<Stand, String> {
        let mut record = self.record(machine);
        let is_begun = record.moves_on && record.work.is_some();
        if is_begun {
            return Ok(Stand::Waits);
        }
        let doing = record.sizing.doing.clone().unwrap_or_default();
        let sizes = Sizes::of(self.settings, self.provider, machine, &record).await?;
        if !sizes.holds(&doing) {
            return (self.asks_anew(machine, &sizes)).map(|why| Stand::Done(Err(why)));
        }
        let saves = saves_from_now(self.client, self.settings, self.provider, machine);
        match saves.await {
            Ok(work) => {
                record.work = Some(work);
                record.moves_on = true;
                record::save(self.provider, machine, &record)?;
                Ok(Stand::Waits)
            }
            Err(error) => {
                let problem = format!("its work cannot move on to a larger machine: {error}");
                self.gives_up(machine, &problem, now)?;
                Ok(Stand::Done(Err(problem)))
            }
        }
    }
}

const fn is_starting(machine: &Machine) -> bool {
    matches!(
        machine.state,
        MachineState::Running | MachineState::Starting
    )
}

impl Doing {
    /// Note who is told afterwards: the agents that worked, also until they were told to end that, and
    /// those whose commands ran on.
    fn note(&mut self, in_use: &InUse, cut: Vec<Runs>) {
        let cut_ones = cut.iter().filter_map(|runs| runs.session);
        let all = (self.told.iter().copied())
            .chain(in_use.working.iter().copied())
            .chain(cut_ones);
        let mut untold: Vec<_> = all.collect();
        untold.sort_unstable();
        untold.dedup();
        self.untold = untold;
        self.limited = !in_use.limited.is_empty();
        self.cut = cut;
    }

    /// What ran for this agent, or for one that nobody knows.
    fn cut_off(&self, session: SessionId) -> String {
        if !self.ended && !self.moves {
            return "Programs that ran there run on.".to_owned();
        }
        let is_its = |runs: &&Runs| runs.session.is_none_or(|id| id == session);
        let mut its: Vec<_> = self
            .cut
            .iter()
            .filter(is_its)
            .map(|it| &*it.command)
            .collect();
        its.dedup();
        if its.is_empty() {
            return "Programs that were running have ended.".to_owned();
        }
        let more = its.len().saturating_sub(MOST_CUT);
        its.truncate(MOST_CUT);
        let more = if more > 0 {
            format!("\n- and {more} more")
        } else {
            String::new()
        };
        format!(
            "These commands were cut off, so run those again that you still need:\n- {}{more}\n",
            its.join("\n- ")
        )
    }

    /// What an agent is told afterwards. `memory` is how much there really is now.
    fn message(&self, session: SessionId, memory: Option<f64>) -> String {
        let has = memory.map_or_else(String::new, |memory| {
            format!(", with {} of memory", gigabytes(memory))
        });
        let what = match (&self.failed, self.moves) {
            (Some(failed), _) => format!(
                "This machine was to get the size {}, which did not work ({failed}). It runs as \
                 before{has}, and files are as they were.",
                self.to
            ),
            (None, true) => format!(
                "This session goes on on a new machine of the size {}{has}. Files and Git state are \
                 as they were. What Git ignores, such as builds, is gone.",
                self.to
            ),
            (None, false) => format!(
                "This machine was stopped and has the size {} now{has}. Files are as they were.",
                self.to
            ),
        };
        let cut = self.cut_off(session);
        let space = if cut.ends_with('\n') { "" } else { " " };
        format!("{what} {cut}{space}Go on with what you were doing.")
    }
}

/// What the agents are told whose work moved on to a machine with another size, unless that is not why
/// it did.
pub fn told_after_move(record: &Record, session: SessionId) -> Option<String> {
    let doing = record.sizing.doing.as_ref().filter(|doing| doing.moves)?;
    Some(doing.message(session, None))
}

/// Move the work of a machine on to one with another size, while the old one runs. It is deleted only
/// when the new one has everything.
pub async fn moves(
    moving: &Moving<'_, '_>,
    there: (&Provider<'_>, &Machine),
    mut record: Record,
    now: u64,
) -> Result<(), String> {
    let (provider, machine) = there;
    let sizer = Sizer {
        client: moving.client,
        settings: moving.settings,
        provider,
    };
    if machine.state != MachineState::Running {
        return stays(moving, there, "the machine is off", now).await;
    }
    let why = match moving.next() {
        Next::Unasked => {
            let asked = next::ask_for(moving.settings, moving.work, &mut record, now);
            match asked {
                Ok(()) => return Ok(()),
                Err(error) => error,
            }
        }
        Next::Starting | Next::Waits(None) => return Ok(()),
        Next::Waits(Some(why)) | Next::Unclear(why) | Next::NeedsUser(why) => why,
        Next::Gone => "the new machine was given up, or is gone".to_owned(),
        Next::Ready(next) => {
            let in_use = if let Some(in_use) = record.moving.clone() {
                in_use
            } else {
                let Some(in_use) = sizer.is_time(machine, now).await? else {
                    return Ok(());
                };
                let cut = sizer.runs_there(machine).await;
                let doing = sizer.turn(machine, |doing| doing.note(&in_use, cut))?;
                record.sizing.doing = Some(doing.clone());
                InUse {
                    working: doing.untold,
                    ..in_use
                }
            };
            match next::leave(there, &mut record, in_use, false, now).await {
                Err(error) => error,
                Ok(_) => match moving.onto(record.clone(), Some(there), &next).await {
                    // Until the name means the new one, everything is still here.
                    Err(error)
                        if record::after(&moving.work.provider, &moving.work.machine).is_none() =>
                    {
                        error
                    }
                    moved => return moved,
                },
            }
        }
    };
    stays(moving, there, &why, now).await
}

/// The work stays where it is: nothing is left of the new machine, and the agents go on.
async fn stays(
    moving: &Moving<'_, '_>,
    (provider, machine): (&Provider<'_>, &Machine),
    why: &str,
    now: u64,
) -> Result<(), String> {
    let id = &provider.info.provider_id;
    let mut record = record::load(id, machine).unwrap_or_default();
    let Some(doing) = record.sizing.doing.take() else {
        return Ok(());
    };
    let moving_on = record.moving.take();
    // Those that were only told of it brought what they did to an end.
    let mut sessions = doing.told;
    if let Some(moving_on) = &moving_on {
        sessions.extend(&moving_on.working);
    }
    sessions.sort_unstable();
    sessions.dedup();
    let (_, config) = settings_of(moving.settings, provider, machine)?;
    // One that keeps nothing moves on when it ends, as before.
    record.moves_on = provider.info.disposable && config.auto_continue != Some(false);
    let problem = format!("its work could not move on to the size {}: {why}", doing.to);
    record.sizing.problem = Some(printable(&problem));
    record.sizing.quiet_until = now + QUIET;
    eprintln!("{}: {problem}", machine.name);
    record::save(provider, machine, &record)?;
    if moving_on.is_some_and(|it| !it.limited.is_empty()) {
        // It goes on with these by itself.
        work::start_bcode(provider, machine).await?;
    }
    for session in sessions {
        let text = format!(
            "Your work was to move on to a larger machine, which did not work ({why}). So everything \
             stays here as it was. Go on with what you were doing."
        );
        if let Err(error) = work::tell(provider, machine, session, &text, false).await {
            eprintln!(
                "{}: could not tell session {session}: {error}",
                machine.name
            );
        }
    }
    moving.give_up().await
}

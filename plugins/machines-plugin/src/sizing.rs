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
    next::{self, Look, Moving},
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
/// For how many seconds a question waits for somebody's answer before the machine stops all the same. Whoever
/// asked it brings nothing to an end meanwhile, and asks again afterwards.
pub const ANSWERED: u64 = 2 * 60;
/// Seconds between two looks while they do.
pub const AGAIN: u64 = 30;
/// How long nobody is asked again after a refusal or a failure, in seconds.
pub const QUIET: u64 = 24 * 60 * 60;
/// How long something is tried again and again, in seconds, above all the start of a machine.
const TRIED: u64 = 24 * 60 * 60;
/// The same for what is left to do on a machine that runs again.
pub const TOLD: u64 = 60 * 60;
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
    /// Nothing is done or asked by itself before this UNIX-seconds time. Without a reason in `problem`,
    /// the user did not want it.
    pub quiet_until: u64,
    /// Why it has no larger size.
    pub problem: Option<String>,
}

impl Sizing {
    /// What is done when the work moves on to have another size, and not because its machine ends.
    pub fn moves(&self) -> Option<&Doing> {
        (self.doing.as_ref()).filter(|doing| doing.moves && !doing.is_off)
    }
}

/// A step that did not work yet.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(default)]
pub struct Stuck {
    /// Since when, in UNIX seconds.
    pub since: u64,
    pub why: String,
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
    /// It is off, and nothing happens until it starts: then it gets the size, or its agents are told.
    pub is_off: bool,
    /// It was off, and stays so when the new size does not work.
    pub was_off: bool,
    /// The work moves on to a new machine.
    pub moves: bool,
    /// Since when, in UNIX seconds.
    pub since: u64,
    /// The new machine was right for the work before anybody was told of it.
    pub was_right: bool,
    /// Since when whoever is busy there has time to bring that to an end.
    pub notice: Option<u64>,
    /// Since when all that work there only wait until somebody answers them.
    pub waited: Option<u64>,
    /// Since when it is off for this.
    pub off_since: Option<u64>,
    pub stuck: Option<Stuck>,
    /// What it had too little of, if that is why.
    pub why: Option<String>,
    /// When it was to end by itself.
    pub ends: Option<u64>,
    /// For how many hours it is to run instead.
    pub hours: Option<f64>,
    /// These know that it stops soon.
    pub told: Vec<SessionId>,
    /// These are still to be told what happened, until that worked.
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

/// What the user should know of a machine: what it lacks, and what happens or could happen for that. Of
/// one that is `off`, only what is still to be done or decided.
pub fn noted(
    (provider, name): (&str, &str),
    record: &Record,
    short: &Short,
    off: bool,
    now: u64,
) -> Option<String> {
    let sizing = &record.sizing;
    if let Some(doing) = &sizing.doing {
        let noted = doing.noted(&format!("{provider}/{name}"));
        let refused = record.refused.as_ref().filter(|_| doing.moves);
        return Some(match refused {
            Some(refused) => format!(
                "{noted}; that fails so far, and is tried again: {}",
                printable(&refused.why)
            ),
            None => noted,
        });
    }
    if let Some(noted) = moves_noted(record) {
        return Some(noted);
    }
    let told = short.told(now).filter(|_| !off);
    if let Some(asked) = &sizing.asks {
        let why = told.unwrap_or_else(|| match &*asked.why {
            "" => "another size is asked for".to_owned(),
            why => why.to_owned(),
        });
        return Some(format!(
            "{why}; `bcode machine answer {provider}/{name} {} --approve` gives it the size {}, {}",
            asked.id,
            asked.to,
            priced_at(&asked.costs)
        ));
    }
    let is_quiet = now < sizing.quiet_until;
    match (told, &sizing.problem) {
        (Some(told), Some(problem)) => Some(format!("{told}; {problem}")),
        (Some(told), None) if is_quiet => Some(format!("{told}; you kept its size")),
        (told @ Some(_), None) => told,
        // Also what was typed by hand and did not work.
        (None, problem) => problem.clone().filter(|_| is_quiet && !off),
    }
}

/// What the user should know of work that moves, or moved, to another machine.
fn moves_noted(record: &Record) -> Option<String> {
    if let Some(left) = &record.left {
        let why = left.stuck.as_deref().map_or_else(String::new, |why| {
            format!("; that did not work yet, and is tried again: {why}")
        });
        return Some(format!(
            "its work is on another machine, and this one is deleted{why}"
        ));
    }
    if let Some(stuck) = record.tells.as_ref().and_then(|it| it.stuck.as_ref()) {
        return Some(format!(
            "not all of its agents go on yet, which is tried again: {}",
            stuck.why
        ));
    }
    let refused = record.refused.as_ref()?;
    let why = printable(&refused.why);
    Some(format!(
        "its work could not move on to a new machine so far: {why}"
    ))
}

/// The same for a machine by its record here.
pub fn noted_of(provider: &Provider<'_>, machine: &Machine) -> Option<String> {
    let id = &provider.info.provider_id;
    let record = record::load(id, machine).unwrap_or_default();
    let short = Short::load(id, &machine.id);
    let off = !is_starting(machine);
    noted((id, &machine.name), &record, &short, off, crate::cli::now())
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
        let is_off = !is_starting(machine);
        let before = record.sizing.doing.take();
        let to = &asked.to;
        let said = match (asked.moves, is_off) {
            (false, false) => format!("it gets the size {to}"),
            (false, true) => format!("it gets the size {to} when it starts next"),
            (true, false) => format!("its work moves on to a machine of the size {to}"),
            (true, true) => {
                format!("its work moves on to a machine of the size {to} once it runs again")
            }
        };
        let doing = Doing {
            to: asked.to,
            moves: asked.moves,
            place: asked.place,
            costs: asked.costs,
            agreed: true,
            knows: asked.tells_all,
            is_off,
            since: now,
            why: Some(asked.why).filter(|why| !why.is_empty()),
            ..Doing::default()
        };
        record.sizing.doing = Some(doing.after(before));
        said
    } else {
        record.sizing.quiet_until = now + QUIET;
        "it keeps its size".to_owned()
    };
    record.sizing.problem = None;
    record::save(provider, machine, &record)?;
    Ok(said)
}

/// The user stopped the machine, so that nothing starts it again. What they agreed to, or are asked, is
/// for its next start.
pub fn is_over(provider: &str, id: &str, record: &mut Record) {
    record.sizing.problem = None;
    let Some(mut doing) = record.sizing.doing.take() else {
        return;
    };
    if let Some(before) = &doing.before {
        let _ = Starts::here().has_as_before(provider, id, before);
    }
    if doing.step == Step::Waits && !doing.was_off && record.moving.is_none() {
        doing.waits_off();
        record.sizing.doing = Some(doing);
    }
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
        let Some(record) = record.filter(|_| is_wanted(self.provider, &config)) else {
            return Ok(());
        };
        let short = Short::load(self.id(), &machine.id);
        let lacks = short.lacks(now);
        let sizing = &record.sizing;
        if !lacks.any() {
            // What was asked is no longer the case.
            let is_over = (sizing.asks.as_ref()).is_some_and(|asked| !asked.why.is_empty());
            // Why something did not work is told for a while.
            let is_old = sizing.problem.is_some() && now >= sizing.quiet_until;
            if is_over || is_old {
                self.found(machine, &record, |sizing| {
                    sizing.asks.take_if(|_| is_over);
                    sizing.problem.take_if(|_| is_old);
                })?;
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
            eprintln!("{}: {problem}", machine.name);
            return (self.found(machine, &record, |sizing| {
                sizing.problem = Some(printable(&problem));
                sizing.quiet_until = now + QUIET;
            }))
            .map(drop);
        };
        let moves = in_place.is_none();
        let losses = losses.unwrap_or_default();
        let is_allowed = sizes.is_free(size) || is_within(&config, size);
        if is_allowed && !moves && losses.is_empty() {
            // Somebody who has it open, or their own broker on it, is not interrupted unasked.
            let is_open = looked.has_terminal
                || !looked.commands.is_empty()
                || looked.in_use.shown.is_some()
                || rest::unused(self.id(), &machine.id).is_none();
            if is_open || self.provider.has_no_broker(&machine.id).await.is_err() {
                return Ok(());
            }
            eprintln!("{}: {why}. It gets the size {}", machine.name, size.value);
            let doing = Doing {
                to: size.value.clone(),
                place: sizes.place.clone(),
                costs: costs(size),
                since: now,
                why: Some(why),
                ..Doing::default()
            };
            if !self.found(machine, &record, |sizing| sizing.doing = Some(doing))? {
                return Ok(());
            }
            return self.go_on(machine.clone(), now).await.map(drop);
        }
        let wanted = (&*size.value, moves);
        let asked = sizes.question(self.provider, &machine.name, wanted, &why);
        eprintln!("{}", asked.text);
        (self.found(machine, &record, |sizing| {
            sizing.problem = None;
            sizing.asks = Some(asked);
        }))
        .map(drop)
    }

    /// Note what came of a look at a machine, unless somebody changed something of it since it was
    /// `seen`, as with `size` or `stop`. Returns whether it was noted.
    ///
    /// # Errors
    /// When it cannot be written.
    pub fn found(
        &self,
        machine: &Machine,
        seen: &Record,
        change: impl FnOnce(&mut Sizing),
    ) -> Result<bool, String> {
        let mut record = self.record(machine);
        let is_same = record.sizing == seen.sizing
            && record.may_rest_until == seen.may_rest_until
            && record.unused_since == seen.unused_since;
        if is_same {
            change(&mut record.sizing);
            record::save(self.provider, machine, &record)?;
        }
        Ok(is_same)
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
        let why = doing.why.clone().unwrap_or_default();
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
        record.sizing.doing = doing.stays("its price or place changed");
        record::save(self.provider, machine, &record)?;
        Ok(said)
    }

    /// Nothing is done for a machine for now, for this reason. `keeps` when it has the new size.
    fn gives_up(
        &self,
        machine: &Machine,
        problem: &str,
        keeps: bool,
        now: u64,
    ) -> Result<Stand, String> {
        let mut record = self.record(machine);
        let before = record.sizing.doing.take().and_then(|doing| doing.before);
        if let Some(before) = before.filter(|_| !keeps) {
            Starts::here().has_as_before(self.id(), &machine.id, &before)?;
        }
        record.sizing.problem = Some(printable(problem));
        record.sizing.quiet_until = now + QUIET;
        eprintln!("{}: {problem}", machine.name);
        record::save(self.provider, machine, &record)?;
        Ok(Stand::Done(Err(problem.to_owned())))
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
            let Some(doing) = &record.sizing.doing else {
                let problem = record.sizing.problem;
                return Ok(Stand::Done(problem.map_or(Ok(()), Err)));
            };
            let done = match doing.step {
                Step::Waits if doing.moves => return self.begin_to_move(&machine, now).await,
                Step::Waits => self.waits(&machine, &record, doing, now).await,
                Step::Stops => self.stops(&mut machine, now).await,
                Step::Starts => self.starts(&mut machine).await,
                Step::Returns => self.returns(&mut machine).await,
                Step::Tells => self.tells(&mut machine, now).await,
            };
            match done {
                Ok(None) => {}
                Ok(Some(stand)) => {
                    if stand == Stand::Waits && doing.stuck.is_some() {
                        self.turn(&machine, |doing| doing.stuck = None)?;
                    }
                    return Ok(stand);
                }
                Err(error) => return self.fails(&machine, error, now).await,
            }
        }
    }

    /// A step did not work. It is tried again, for so long that nobody may still wait for it, and the
    /// user can see why until then.
    async fn fails(&self, machine: &Machine, why: String, now: u64) -> Result<Stand, String> {
        let Some(doing) = self.record(machine).sizing.doing else {
            return Err(why);
        };
        let since = doing.stuck.as_ref().map_or(now, |stuck| stuck.since);
        let (since, most) = match doing.step {
            Step::Starts | Step::Returns => (doing.off_since.unwrap_or(since), TRIED),
            Step::Waits | Step::Stops => (since, TRIED),
            Step::Tells => (since, TOLD),
        };
        let stuck = Stuck {
            since,
            why: printable(&why),
        };
        if now < since + most {
            self.turn(machine, |doing| doing.stuck = Some(stuck))?;
            return Err(why);
        }
        let there = self.provider.get(&machine.id).await;
        let there = there.unwrap_or_else(|_| machine.clone());
        let is_before = matches!(doing.step, Step::Waits | Step::Stops);
        if is_before && !(doing.told.is_empty() && doing.untold.is_empty()) {
            // Its agents wait for a word.
            self.turn(&there, |doing| {
                doing.note(&InUse::default(), Vec::new());
                doing.fails(printable(&why), None);
            })?;
            return Err(why);
        }
        let to = &doing.to;
        if doing.off_since.is_some() && !is_starting(&there) {
            // Whoever starts it finds its agents, who still have to be told.
            if let Some(before) = &doing.before {
                Starts::here().has_as_before(self.id(), &machine.id, before)?;
            }
            Starts::here().is_off(self.id(), &machine.id, crate::cli::now())?;
            let doing = self.turn(&there, |doing| {
                let failed = format!("it did not start: {why}");
                doing.failed.get_or_insert(failed);
                doing.step = Step::Returns;
                doing.is_off = true;
                doing.stuck = Some(stuck);
            })?;
            let name = format!("{}/{}", self.id(), machine.name);
            let problem = doing.noted(&name);
            eprintln!("{}: {problem}", machine.name);
            return Ok(Stand::Done(Err(problem)));
        }
        let should_have = doing.step == Step::Tells && doing.failed.is_none();
        let has = self.has(&there).await;
        let keeps = has.map_or(should_have, |has| has == *to);
        let problem = if keeps {
            format!("it has the size {to}, but not all is done after that: {why}")
        } else {
            format!("it could not get the size {to}: {why}")
        };
        self.gives_up(&there, &problem, keeps, now)
    }

    /// The size that the provider says it has, where it tells that.
    async fn has(&self, machine: &Machine) -> Option<String> {
        self.provider.sizes_for(&machine.id).await?.ok()?.now
    }

    /// Reserve it, and wait until it may stop.
    async fn waits(
        &self,
        machine: &Machine,
        record: &Record,
        doing: &Doing,
        now: u64,
    ) -> Result<Option<Stand>, String> {
        if !doing.was_off {
            if !is_starting(machine) {
                if !doing.is_off {
                    self.waits_off(machine)?;
                }
                return Ok(Some(Stand::Waits));
            }
            if doing.is_off {
                self.turn(machine, |doing| doing.is_off = false)?;
            }
            if machine.state == MachineState::Starting {
                return Ok(Some(Stand::Waits));
            }
        }
        let sizes = Sizes::of(self.settings, self.provider, machine, record);
        if !doing.is_reserved {
            let sizes = sizes.await?;
            // It may have gone off after its agents were told, who still wait for a word.
            let is_awaited = !doing.untold.is_empty();
            if !sizes.holds(doing) {
                if is_awaited {
                    self.turn(machine, |doing| doing.is_dearer(sizes.costs(&doing.to)))?;
                    return Ok(None);
                }
                let why = self.asks_anew(machine, &sizes)?;
                return Ok(Some(Stand::Done(Err(why))));
            }
            if let Err(error) = self.reserve(machine, doing, &sizes).await {
                if is_awaited {
                    self.turn(machine, |doing| doing.fails(error, None))?;
                    return Ok(None);
                }
                let problem = format!("it keeps its size: {error}");
                return self.gives_up(machine, &problem, false, now).map(Some);
            }
            // Whoever is there is seen to next.
            if doing.was_off {
                self.turn(machine, |doing| doing.step = Step::Starts)?;
            }
            return Ok(None);
        }
        let Some(in_use) = self.is_time(machine, now).await? else {
            return Ok(Some(Stand::Waits));
        };
        let sizes = sizes.await?;
        // This computer may have been off since it was reserved.
        if !sizes.holds(doing) {
            self.turn(machine, |doing| {
                doing.note(&in_use, Vec::new());
                doing.is_dearer(sizes.costs(&doing.to));
            })?;
            return Ok(None);
        }
        let mut record = self.record(machine);
        let saved = if record.work.is_some() {
            // What cannot be saved stays on the disk all the same.
            all_saved(self.provider, machine, &mut record).await
        } else {
            Ok(true)
        };
        self.turn(machine, |doing| match saved {
            Ok(_) => doing.step = Step::Stops,
            Err(error) => {
                // Its agents may know already, and have ended what they did.
                doing.note(&in_use, Vec::new());
                doing.fails(format!("its work could not be saved: {error}"), None);
            }
        })?;
        Ok(None)
    }

    /// It is off, so that it gets the size when it starts next. Until then it costs what it did.
    fn waits_off(&self, machine: &Machine) -> Result<(), String> {
        let mut before = None;
        self.turn(machine, |doing| {
            before.clone_from(&doing.before);
            doing.waits_off();
        })?;
        before.map_or(Ok(()), |before| {
            Starts::here().has_as_before(self.id(), &machine.id, &before)
        })
    }

    /// Note something of the change, before it is done.
    fn turn(&self, machine: &Machine, change: impl FnOnce(&mut Doing)) -> Result<Doing, String> {
        let mut record = self.record(machine);
        let Some(doing) = &mut record.sizing.doing else {
            return Err(format!("{}: its new size was given up", machine.name));
        };
        let (step, stuck) = (doing.step, doing.stuck.clone());
        change(doing);
        if doing.step != step && doing.stuck == stuck {
            doing.stuck = None;
        }
        let doing = doing.clone();
        record::save(self.provider, machine, &record)?;
        Ok(doing)
    }

    /// Reserve what the new size costs, before anything changes, and note what there was before.
    async fn reserve(&self, machine: &Machine, doing: &Doing, sizes: &Sizes) -> Result<(), String> {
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
        let reserved = start.as_ref().map(|start| start.commitment.ends());
        let clock = crate::cli::now();
        // Known before it is reserved, and only the first time: another process may go on from here.
        self.turn(machine, |doing| {
            if doing.before.is_none() {
                doing.before = start.map(|start| start.commitment.costs(start.size));
                doing.from.clone_from(&sizes.now);
            }
            doing.ends = machine.stops_at.or(reserved).filter(|ends| *ends > clock);
        })?;
        let until = if doing.was_off {
            Some(clock + usual_lifetime(self.settings, self.provider, machine, doing.hours)?)
        } else {
            None
        };
        let config = &self.settings.placement;
        going::reserve_size(config, self.provider, machine, &new, until).await?;
        self.turn(machine, |doing| doing.is_reserved = true)?;
        Ok(())
    }

    /// Whether the machine may stop now, and who is busy there then. Its agents are told the first time,
    /// and whoever has it open gets as much time as they.
    async fn is_time(&self, machine: &Machine, now: u64) -> Result<Option<InUse>, String> {
        let looked = work::look_over(self.provider, machine, None).await?;
        let doing = self.record(machine).sizing.doing.unwrap_or_default();
        let working = &looked.in_use.working;
        // Whoever has it open may be about to answer.
        let is_alone = looked.is_known && self.open_there(machine, &looked).is_ok();
        let only_wait = !working.is_empty() && working.iter().all(|id| looked.waiting.contains(id));
        let waited = only_wait.then(|| doing.waited.unwrap_or(now));
        if waited != doing.waited {
            self.turn(machine, |doing| doing.waited = waited)?;
        }
        let nobody_answers = waited.is_some_and(|since| now >= since + ANSWERED);
        let is_quiet = is_alone && (working.is_empty() || nobody_answers);
        // Nobody may have seen to this for long, and they get their time all the same.
        let is_over = doing.notice.is_some_and(|since| now >= since + NOTICE);
        if doing.at_once || is_quiet || is_over {
            return Ok(Some(looked.in_use));
        }
        if doing.notice.is_none() {
            self.turn(machine, |doing| doing.notice = Some(now))?;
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

    /// Why somebody would lose something when it stops now. Otherwise nobody begins to use it from here
    /// for as long as this is held.
    fn open_there(
        &self,
        machine: &Machine,
        looked: &LookedOver,
    ) -> Result<rest::Used, &'static str> {
        if looked.has_terminal {
            return Err("somebody has a terminal open there");
        }
        if !looked.commands.is_empty() {
            return Err("a command runs there");
        }
        if looked.in_use.shown.is_some() {
            return Err("somebody looks at a session there");
        }
        rest::unused(self.id(), &machine.id).ok_or("a command of this computer uses it")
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

    /// End what agents still do, and stop it. Much may have changed since it was found quiet, so it is
    /// looked at once more, and one that is open stays on unless the user agreed.
    async fn stops(&self, machine: &mut Machine, now: u64) -> Result<Option<Stand>, String> {
        let name = &machine.name;
        if machine.state == MachineState::Running {
            let looked = work::look_over(self.provider, machine, None).await?;
            let doing = self.record(machine).sizing.doing.unwrap_or_default();
            let open = self.open_there(machine, &looked);
            if let Err(why) = &open
                && !doing.agreed
            {
                let asks = (!doing.at_once).then(|| format!("It was not done, as {why}."));
                self.turn(machine, |doing| {
                    doing.note(&looked.in_use, Vec::new());
                    doing.fails((*why).to_owned(), asks);
                })?;
                return Ok(None);
            }
            let cut = self.runs_there(machine).await;
            self.turn(machine, |doing| doing.note(&looked.in_use, cut))?;
            if !looked.in_use.working.is_empty() {
                work::pause(self.provider, machine, false).await?;
            }
            eprintln!("{name}: stopping, as it gets another size");
            self.agrees();
            let stop = self.provider.stop(&machine.id).await;
            if let Err(error) = stop {
                let there = self.provider.get(&machine.id).await?;
                if there.state == MachineState::Running {
                    self.turn(machine, |doing| {
                        doing.fails(format!("it did not stop: {error}"), None);
                    })?;
                    return Ok(None);
                }
            }
        }
        let there = self.provider.get(&machine.id).await?;
        *machine = stopped(self.provider, there).await?;
        self.turn(machine, |doing| {
            doing.ended = true;
            doing.off_since = Some(now);
            doing.step = Step::Starts;
        })?;
        Ok(None)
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

    async fn starts(&self, machine: &mut Machine) -> Result<Option<Stand>, String> {
        let doing = self.record(machine).sizing.doing.unwrap_or_default();
        if is_starting(machine) {
            // An earlier attempt got so far, or somebody else started it.
            self.turn(machine, |doing| doing.step = Step::Tells)?;
            return Ok(None);
        }
        let lifetime = self.lifetime(machine, &doing)?;
        eprintln!("{}: starting with the size {}", machine.name, doing.to);
        self.agrees();
        let begun = (self.provider)
            .start_sized(machine, &doing.to, lifetime, doing.knows)
            .await;
        let (failed, asks) = match begun {
            Ok(Begun::On(on)) => {
                *machine = on;
                self.turn(machine, |doing| doing.step = Step::Tells)?;
                return Ok(None);
            }
            Ok(Begun::Asks(ask)) => (ask.clone(), Some(ask)),
            Err(error) => (error, None),
        };
        eprintln!("{}: {failed}", machine.name);
        if let Ok(there) = self.provider.get(&machine.id).await {
            *machine = there;
        }
        let is_on = is_starting(machine);
        self.turn(machine, |doing| {
            // What it wants the user to know is in the next question.
            doing.knows |= asks.is_some();
            doing.fails(failed, asks);
            // One that starts all the same is asked for its size later.
            if !is_on {
                doing.step = Step::Returns;
            }
        })?;
        Ok(None)
    }

    /// Start it as it was. It is tried again and again, as its work is there.
    async fn returns(&self, machine: &mut Machine) -> Result<Option<Stand>, String> {
        let doing = self.record(machine).sizing.doing.unwrap_or_default();
        if is_starting(machine) || doing.was_off {
            self.turn(machine, |doing| {
                doing.step = Step::Tells;
                doing.is_off = false;
            })?;
            return Ok(None);
        }
        if doing.is_off {
            // It was tried for long enough.
            return Ok(Some(Stand::Waits));
        }
        *machine = stopped(self.provider, machine.clone()).await?;
        let lifetime = self.lifetime(machine, &doing)?;
        eprintln!("{}: starting it as it was", machine.name);
        self.agrees();
        let has = self.has(machine).await;
        let begun = match &doing.from {
            // It may have the new size already, though it did not start.
            Some(from) if has.as_ref() != Some(from) && has.is_some() => {
                (self.provider)
                    .start_sized(machine, from, lifetime, true)
                    .await
            }
            _ => self.provider.start(machine, lifetime, true).await,
        };
        let error = match begun {
            Ok(Begun::On(on)) => {
                *machine = on;
                self.turn(machine, |doing| doing.step = Step::Tells)?;
                return Ok(None);
            }
            Ok(Begun::Asks(ask)) => ask,
            Err(error) => error,
        };
        let failed = doing.failed.unwrap_or_default();
        Err(format!(
            "{failed}. It did not start as it was either: {error}"
        ))
    }

    /// It runs, or stays off as it was: tell its agents and the user what came of it.
    async fn tells(&self, machine: &mut Machine, now: u64) -> Result<Option<Stand>, String> {
        let doing = self.record(machine).sizing.doing.unwrap_or_default();
        let is_off = doing.was_off && doing.failed.is_some() && !is_starting(machine);
        if is_off {
            Starts::here().is_off(self.id(), &machine.id, crate::cli::now())?;
        } else {
            let on = Box::pin(started(
                self.client,
                self.settings,
                self.provider,
                machine.clone(),
            ));
            match on.await {
                Ok(on) => *machine = on,
                Err(error) => {
                    *machine = self.provider.get(&machine.id).await?;
                    if is_starting(machine) {
                        return Err(error);
                    }
                    // It cannot run with the new size, or went off again.
                    let is_first = doing.failed.is_none();
                    self.turn(machine, |doing| {
                        doing.failed.get_or_insert_with(|| error.clone());
                        doing.step = Step::Returns;
                    })?;
                    return if is_first { Ok(None) } else { Err(error) };
                }
            }
        }
        let has = self.has(machine).await;
        let failed = match (doing.failed, &has) {
            // It did all the same.
            (Some(_), Some(has)) if *has == doing.to && !is_off => None,
            (None, Some(has)) if *has != doing.to => Some(format!("it has the size {has}")),
            (failed, _) => failed,
        };
        let failed = self.turn(machine, |doing| doing.failed = failed)?.failed;
        let starts = Starts::here();
        if failed.is_none() {
            let record = self.record(machine);
            let sizes = Sizes::of(self.settings, self.provider, machine, &record);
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
            self.agents_go_on(machine).await?;
        } else if !doing.untold.is_empty() {
            // They are told when it runs.
            let doing = self.turn(machine, |doing| {
                doing.step = Step::Returns;
                doing.is_off = true;
                doing.was_off = false;
            })?;
            return Ok(Some(Stand::Done(Err(doing.failed.unwrap_or_default()))));
        }
        self.is_done(machine, now).map(Some)
    }

    /// Tell the agents of a machine that runs again. Bcode there may take a while until it answers, so
    /// those that did not hear it are told later.
    async fn agents_go_on(&self, machine: &Machine) -> Result<(), String> {
        if let Err(error) = going::before_a_task(self.provider, machine).await {
            eprintln!("{error}");
        }
        // It may have more than its provider says.
        if let Err(error) = work::look_at_use(self.provider, machine).await {
            eprintln!("{}: its real size is not known: {error}", machine.name);
        }
        let real = Short::load(self.id(), &machine.id).memory;
        let doing = self.record(machine).sizing.doing.unwrap_or_default();
        if doing.limited {
            work::start_bcode(self.provider, machine).await?;
        }
        let mut failed = None;
        // One message for each change.
        let name = format!("size-{}-{}", doing.since, doing.to);
        for session in &doing.untold {
            let text = doing.message(*session, real);
            let told = work::tell_once(self.provider, machine, *session, (&name, &text));
            match told.await {
                Ok(()) => {
                    self.turn(machine, |doing| doing.untold.retain(|id| id != session))?;
                }
                Err(error) => {
                    failed = Some(format!(
                        "could not tell session {session} to go on: {error}"
                    ));
                }
            }
        }
        failed.map_or(Ok(()), Err)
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
                let asked = record.sizing.asks.take();
                let again = asks.map(|ask| Asked {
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
                    tells_all: doing.knows,
                    why: doing.why.unwrap_or_default(),
                });
                record.sizing.asks = again.or(asked);
                record.sizing.problem = Some(printable(&problem));
                record.sizing.quiet_until = now + QUIET;
                Err(problem)
            }
        };
        record::save(self.provider, machine, &record)?;
        Ok(Stand::Done(done))
    }

    /// Have a machine save its work, as that is to move on to a new one with the wanted size. The rest is
    /// done where work moves on.
    async fn begin_to_move(&self, machine: &Machine, now: u64) -> Result<Stand, String> {
        let record = self.record(machine);
        let is_off = (record.sizing.doing.as_ref()).is_some_and(|doing| doing.is_off);
        if machine.state != MachineState::Running {
            return Ok(Stand::Waits);
        }
        if is_off {
            self.turn(machine, |doing| doing.is_off = false)?;
        }
        if record.work.is_some() {
            return Ok(Stand::Waits);
        }
        let saves = saves_from_now(self.client, self.settings, self.provider, machine);
        match saves.await {
            Ok(work) => {
                // The user may have stopped it meanwhile.
                let mut record = self.record(machine);
                if record.sizing.moves().is_some() {
                    record.work = Some(work);
                    record::save(self.provider, machine, &record)?;
                }
                Ok(Stand::Waits)
            }
            Err(error) => {
                let problem = format!("its work cannot move on to a larger machine: {error}");
                let mut record = self.record(machine);
                let doing = record.sizing.moves().cloned();
                if let Some(doing) = doing.and_then(|doing| doing.stays(&problem)) {
                    record.sizing.doing = Some(doing);
                    record::save(self.provider, machine, &record)?;
                    return Ok(Stand::Waits);
                }
                self.gives_up(machine, &problem, false, now)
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
    /// The same after another change, of which its agents may still have to hear.
    pub fn after(self, before: Option<Self>) -> Self {
        let before = before.unwrap_or_default();
        Self {
            untold: before.untold,
            cut: before.cut,
            ended: before.ended,
            limited: before.limited,
            ..self
        }
    }

    /// Its work does not move on, which agents who wait for a word are told next.
    fn stays(mut self, why: &str) -> Option<Self> {
        self.moves = false;
        self.fails(why.to_owned(), None);
        Some(self).filter(|doing| !doing.untold.is_empty())
    }

    /// When nobody waits any longer for a machine that nobody knows of.
    pub const fn is_given_up(&self) -> u64 {
        self.since + TRIED
    }

    /// What the user should know of it. `name` is the machine's, with its provider.
    fn noted(&self, name: &str) -> String {
        let to = &self.to;
        let what = match self.step {
            Step::Waits if self.moves && self.is_off => {
                format!("its work moves on to a machine of the size {to} once it runs again")
            }
            Step::Waits if self.moves => {
                format!("its work moves on to a machine of the size {to}, which gets ready")
            }
            Step::Waits if self.is_off => format!("gets the size {to} when it starts next"),
            Step::Waits => format!("gets the size {to} once its agents can stop"),
            Step::Returns => {
                let why = self.stuck.as_ref().map(|stuck| &stuck.why);
                let why = why.or(self.failed.as_ref()).map_or("", |why| why);
                let then = if self.is_off {
                    ""
                } else {
                    " by itself later, or"
                };
                return format!(
                    "Bcode stopped it for the size {to}, and it did not start again: {why}. Its disk \
                     is there. It starts{then} with `bcode machine start {name}`"
                );
            }
            _ => format!("gets the size {to} now"),
        };
        self.stuck.as_ref().map_or_else(
            || what.clone(),
            |stuck| {
                format!(
                    "{what}; that did not work yet, and is tried again: {}",
                    stuck.why
                )
            },
        )
    }

    /// It runs as before, which is told next. With `asks`, the user can still have it.
    fn fails(&mut self, why: String, asks: Option<String>) {
        self.failed = Some(why);
        self.asks = asks;
        self.step = Step::Tells;
    }

    /// It costs something else than what was agreed to, which is asked again.
    fn is_dearer(&mut self, costs: Costs) {
        self.costs = costs;
        self.fails(
            "its price changed".to_owned(),
            Some("That is another price than before.".to_owned()),
        );
    }

    /// Nothing is begun, and it is off until somebody starts it.
    fn waits_off(&mut self) {
        // Those that were told to end what they do wait for a word.
        self.note(&InUse::default(), Vec::new());
        self.told.clear();
        self.step = Step::Waits;
        self.is_off = true;
        self.was_off = false;
        self.is_reserved = false;
        self.before = None;
        self.notice = None;
    }

    /// Note who is told afterwards: the agents that worked, also until they were told to end that, and
    /// those whose commands ran on.
    fn note(&mut self, in_use: &InUse, cut: Vec<Runs>) {
        let cut_ones = cut.iter().filter_map(|runs| runs.session);
        // Another process may have noted some already, whose work it ended.
        let all = (self.untold.iter().copied())
            .chain(self.told.iter().copied())
            .chain(in_use.working.iter().copied())
            .chain(cut_ones);
        let mut untold: Vec<_> = all.collect();
        untold.sort_unstable();
        untold.dedup();
        self.untold = untold;
        self.limited |= !in_use.limited.is_empty();
        if !cut.is_empty() {
            self.cut = cut;
        }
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

/// Start a machine that is off with the size that the user agreed to meanwhile, if there is one. It is
/// off all the same when that did not work, and nothing is returned.
///
/// # Errors
/// When it runs, but something is still to be done there, or when that cannot be noted.
pub async fn start_kept(
    sizer: Sizer<'_, '_>,
    machine: &Machine,
    hours: Option<f64>,
    yes: bool,
) -> Result<Option<Machine>, String> {
    let is_kept = |doing: &Doing| doing.is_off && doing.step == Step::Waits && !doing.moves;
    let doing = sizer.record(machine).sizing.doing;
    if !doing.as_ref().is_some_and(is_kept) {
        return Ok(None);
    }
    sizer.turn(machine, |doing| {
        doing.is_off = false;
        doing.was_off = true;
        doing.hours = hours;
        doing.knows |= yes;
    })?;
    let done = sizer.go_on(machine.clone(), crate::cli::now()).await;
    let there = sizer.provider.get(&machine.id).await?;
    if is_starting(&there) {
        return done.map(|_| Some(there));
    }
    let doing = sizer.record(machine).sizing.doing;
    if doing.is_some_and(|doing| !doing.is_off) {
        sizer.waits_off(machine)?;
    }
    if let Ok(Stand::Done(Err(why))) | Err(why) = done {
        eprintln!("{}: it starts as it was: {why}", machine.name);
    }
    Ok(None)
}

/// A machine runs again: tell its agents what Bcode could not start it for, or have its work move on, if
/// the user agreed to that meanwhile.
///
/// # Errors
/// When something has to be tried again.
pub async fn runs_again(sizer: Sizer<'_, '_>, machine: &Machine) -> Result<(), String> {
    let doing = sizer.record(machine).sizing.doing;
    // One that got no size when it started is not stopped at once.
    let waits = |doing: &Doing| doing.is_off && (doing.moves || doing.step == Step::Returns);
    if !doing.as_ref().is_some_and(waits) {
        return Ok(());
    }
    let done = sizer.go_on(machine.clone(), crate::cli::now()).await;
    done.map(drop)
}

/// What the agents are told whose work moved on to a machine with another size, unless that is not why
/// it did.
pub fn told_after_move(record: &Record, session: SessionId) -> Option<String> {
    let doing = record.sizing.doing.as_ref().filter(|doing| doing.moves)?;
    Some(doing.message(session, None))
}

pub const GIVEN_UP: &str = "the new machine was given up, or is gone";

/// Move the work of a machine on to one with another size, while the old one runs. Until all of it is
/// ready, everything goes on there, and the old one is deleted only when the new one has everything.
/// `is_right` tells that the new one was just brought up to date.
pub async fn moves(
    moving: &Moving<'_, '_>,
    there: (&Provider<'_>, &Machine),
    mut record: Record,
    now: u64,
    is_right: bool,
) -> Result<Look, String> {
    let (provider, machine) = there;
    let sizer = Sizer {
        client: moving.client,
        settings: moving.settings,
        provider,
    };
    let Some(doing) = record.sizing.moves().cloned() else {
        return Ok(Look::Over);
    };
    if record.moving.is_none() && machine.state != MachineState::Running {
        if machine.state != MachineState::Starting {
            // It moves on once it runs, and nobody pays for two until then.
            sizer.waits_off(machine)?;
            moving.give_up().await?;
        }
        return Ok(Look::Over);
    }
    let why = match moving.next() {
        Next::Unasked => {
            let choice = Sizes::of(moving.settings, provider, machine, &record).await?;
            if !choice.holds(&doing) {
                return sizer.asks_anew(machine, &choice).map(|_| Look::Over);
            }
            // The user may have done something meanwhile.
            record = sizer.record(machine);
            if record.sizing.moves().is_none() {
                return Ok(Look::Over);
            }
            sizer.turn(machine, |doing| doing.since = now)?;
            record.refused = None;
            match next::ask_for(moving.settings, moving.work, &mut record, now) {
                Ok(()) => return Ok(Look::Over),
                Err(error) => error,
            }
        }
        Next::Starting | Next::Waits(None) => return Ok(Look::Over),
        Next::Unclear(_) if now < doing.is_given_up() => return Ok(Look::Over),
        Next::Waits(Some(why)) | Next::Unclear(why) | Next::NeedsUser(why) => why,
        Next::Gone => GIVEN_UP.to_owned(),
        Next::Ready(next) => {
            let in_use = if let Some(in_use) = record.moving.clone() {
                in_use
            } else {
                // Nobody is told or interrupted for a machine that is not right for the work.
                let is_time = if doing.was_right || is_right {
                    sizer.turn(machine, |doing| doing.was_right = true)?;
                    sizer.is_time(machine, now).await?
                } else {
                    Some(InUse::default())
                };
                let Some(in_use) = is_time else {
                    return Ok(Look::Over);
                };
                if !is_right {
                    return moving.check(there, &record, &next, now).await;
                }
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
                Ok(_) => match moving.onto(record.clone(), Some(there), &next, now).await {
                    // Until the name means the new one, everything is still here.
                    Err(error)
                        if record::after(&moving.work.provider, &moving.work.machine).is_none() =>
                    {
                        error
                    }
                    moved => return moved.map(|()| Look::Over),
                },
            }
        }
    };
    stays(moving, there, &why, now).await.map(|()| Look::Over)
}

/// The work stays where it is: the agents go on, and nothing is left of the new machine.
pub async fn stays(
    moving: &Moving<'_, '_>,
    (provider, machine): (&Provider<'_>, &Machine),
    why: &str,
    now: u64,
) -> Result<(), String> {
    let sizer = Sizer {
        client: moving.client,
        settings: moving.settings,
        provider,
    };
    let mut record = sizer.record(machine);
    let left = record.moving.take();
    let Some(doing) = record.sizing.doing.as_mut().filter(|doing| doing.moves) else {
        return Ok(());
    };
    // From here on it is a machine whose size did not change, and whose agents still have to hear that.
    doing.note(&left.clone().unwrap_or_default(), Vec::new());
    doing.ended = left.is_some();
    doing.moves = false;
    doing.fails(printable(why), None);
    record.refused = None;
    eprintln!("{}: its work stays: {why}", machine.name);
    record::save(provider, machine, &record)?;
    // First those who wait for a word. Whoever does not hear it is told later.
    let told = sizer.go_on(machine.clone(), now).await;
    moving.give_up().await?;
    told.map(drop)
}

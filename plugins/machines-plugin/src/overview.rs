//! `bcode machine status` and `wait`: what machines and the agents on them do.
use crate::{
    choose::{Chosen, LOOKS_AT_ONCE, One, Which, choose, is_session},
    cli::printable,
    look::{self, At},
    now::by_relevance,
    placement::starts::Starts,
    providers::{MAY_LOOK, Provider, Providers},
    record, rest, runs, sizing, work,
};
use bcode_machine_models::{
    Ability, AgentState, AgentStatus, CheckoutStatus, MACHINE_STATUS_VERSION, Machine,
    MachineAllowance, MachineEvent, MachineLook, MachineResources, MachineState, MachineStatus,
    MachinesStatus, MachinesWaited, ProviderAllowance, WaitOutcome,
    runs::{self as runs_api, Run},
};
use bcode_machines_ui_models::{MachineUse, Relevance};
use bcode_session_models::{SessionId, current_unix_timestamp_ms};
use clap::Args;
use futures_util::{
    StreamExt as _,
    future::{BoxFuture, join_all, join3},
    stream::{self, FuturesUnordered},
};
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Write as _,
    io::IsTerminal as _,
    sync::{Mutex, PoisonError},
    time::{Duration, Instant},
};
use tokio::sync::{Notify, Semaphore};

/// How long a provider may take to tell what is left there.
const ALLOWANCE_LIMIT: Duration = Duration::from_secs(20);
/// How much longer than the others the last few machines may take in `status`, once most of them
/// answered.
const STRAGGLERS: Duration = Duration::from_secs(5);
/// How long each of them may take in any case.
const LEAST_PATIENCE: Duration = Duration::from_secs(10);
/// Between two looks of `--watch`.
const WATCH_EVERY: Duration = Duration::from_secs(15);
/// Between two looks of `wait`.
const WAIT_EVERY: Duration = Duration::from_secs(10);
/// How long `--watch` and `wait` leave a machine alone that may fall asleep and where no agent does
/// anything. Each look counts as use, so that it would stay awake for as long as somebody watches.
const LEFT_ALONE: Duration = Duration::from_hours(1);
/// How many looks of `wait` at a machine that does not answer pass before its provider is asked
/// about it again.
const LOOKS_PER_QUESTION: u32 = 6;
/// After how many looks that did not tell what the agents do, one after the other, `wait` gives a
/// machine up.
const MOST_UNCERTAIN: u32 = 6;
/// The same for a machine whose agent worked when it was last seen.
const MOST_LOST: u32 = 30;
/// The least time that a look of `wait` gets, however short the user's limit is.
const SHORTEST_LOOK: Duration = Duration::from_secs(5);
/// How long `wait` looks for more after something happened, since one end often comes with others.
const TOGETHER: Duration = Duration::from_secs(3);
/// How much of what an agent said or asked is shown.
const SHOWN_LETTERS: usize = 100;

/// How long Bcode's server may take to tell of the commands on machines.
const RUNS_LIMIT: Duration = Duration::from_secs(5);

const MINUTE: u64 = 60 * 1000;

/// The exit status when the time was up before anything happened, as that of `timeout`.
const TIME_IS_UP: u8 = 124;
/// The exit status when nothing works, so that there is nothing to wait for.
const NOTHING_WORKS: u8 = 3;
/// The exit status when nobody can tell whether anything works.
const UNKNOWN: u8 = 1;

#[derive(Debug, Args)]
pub struct Status {
    /// Machines, by name or by a pattern such as 'web*', or one session as in NAME/SESSION [default: every
    /// machine].
    #[arg(value_name = "NAME")]
    names: Vec<String>,
    /// One session on the named machine, as in NAME/SESSION.
    #[arg(long, requires = "names", value_parser = crate::cli::session_letters)]
    session: Option<String>,
    /// Every machine, as without a name.
    #[arg(long, conflicts_with = "names")]
    all: bool,
    /// Look again and again, until you stop it.
    #[arg(long)]
    watch: bool,
    /// Print everything that is known, as versioned JSON. With `--watch`, one line for each look.
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Args)]
pub struct Wait {
    /// Machines, by name or by a pattern such as 'web*', or one session as in NAME/SESSION [default: every
    /// machine].
    #[arg(value_name = "NAME")]
    names: Vec<String>,
    /// One session on the named machine, as in NAME/SESSION.
    #[arg(long, requires = "names", value_parser = crate::cli::session_letters)]
    session: Option<String>,
    /// Every machine, as without a name.
    #[arg(long, conflicts_with = "names")]
    all: bool,
    /// Give up after so many minutes.
    #[arg(long, value_name = "MINUTES", value_parser = minutes)]
    timeout: Option<Duration>,
    /// Print what happened as JSON.
    #[arg(long)]
    json: bool,
}

pub fn minutes(text: &str) -> Result<Duration, String> {
    text.parse::<f64>()
        .ok()
        .and_then(|minutes| Duration::try_from_secs_f64(minutes * 60.0).ok())
        .ok_or_else(|| "that is no number of minutes".to_owned())
}

/// Those that are named, or all.
async fn which(
    providers: &Providers<'_>,
    names: &[String],
    session: Option<&str>,
) -> Result<Which, String> {
    if let Some(id) = session {
        let [name] = names else {
            return Err("name one machine for --session".to_owned());
        };
        let mut which = Which::new(names, false);
        if name.contains(',') || name.is_empty() || which.is_open() {
            return Err("name one machine for --session".to_owned());
        }
        which.sessions.push((name.clone(), id.to_owned()));
        return Ok(which);
    }
    Which::with_sessions(providers, names, names.is_empty()).await
}

/// Leave out the agents that are not meant. One stays that needs an answer and works for one that is meant.
/// Returns whether all that are named are there.
fn only_meant(which: &Which, provider: &str, machine: &str, look: &mut MachineLook) -> bool {
    let sessions = which.sessions_on(provider, machine);
    if sessions.is_empty() {
        return true;
    }
    let is_named = |id| sessions.iter().any(|letters| is_session(id, letters));
    let parents: BTreeMap<_, _> = (look.agents.iter())
        .filter_map(|agent| Some((agent.session_id, agent.parent_id?)))
        .collect();
    let above = |agent: &AgentStatus| {
        let next = |id: &_| parents.get(id).copied();
        std::iter::successors(agent.parent_id, next).take(parents.len())
    };
    look.agents.retain(|agent| {
        let asks = matches!(agent.state, AgentState::NeedsAnswer { .. });
        is_named(agent.session_id) || asks && above(agent).any(is_named)
    });
    let mut are_there = true;
    for letters in sessions {
        if !(look.agents.iter()).any(|agent| is_session(agent.session_id, letters)) {
            are_there = false;
            let problem = format!("no session {letters} is among the latest there");
            if !look.problems.contains(&problem) {
                look.problems.push(problem);
            }
        }
    }
    are_there
}

pub async fn show(providers: &Providers<'_>, options: Status) -> Result<(), String> {
    let which = which(providers, &options.names, options.session.as_deref()).await?;
    let mut providers = providers.afresh();
    let mut before = None;
    let may_look = MayLook::default();
    let mut changes = providers.host().changes(runs_api::INTERFACE_ID_STR);
    loop {
        let earlier = before.as_ref().map(|found| Earlier {
            found,
            may_look: &may_look,
        });
        let (mut found, runs) = tokio::join!(
            gather(&providers, &which, look::LIMIT, earlier),
            unfinished(&providers),
        );
        match runs {
            Ok(runs) => found.runs = of_these(runs, &which, &found.machines),
            Err(problem) => found.problems.push(problem),
        }
        print_found(&found, &options)?;
        if !options.watch {
            return if found.problems.is_empty() {
                Ok(())
            } else {
                Err(found.problems.join("\n"))
            };
        }
        for problem in &found.problems {
            eprintln!("{problem}");
        }
        // Of commands on machines, Bcode's server tells at once.
        let until = tokio::time::Instant::now() + WATCH_EVERY;
        while tokio::time::timeout_at(until, changes.next()).await == Ok(Some(())) {
            let Ok(runs) = unfinished(&providers).await else {
                continue;
            };
            let runs = of_these(runs, &which, &found.machines);
            if runs != found.runs {
                found.runs = runs;
                print_found(&found, &options)?;
            }
        }
        before = Some(found);
        providers.ask_again();
    }
}

fn print_found(found: &MachinesStatus, options: &Status) -> Result<(), String> {
    let text = if options.watch && options.json {
        serde_json::to_string(found).map_err(|error| error.to_string())? + "\n"
    } else if options.json {
        serde_json::to_string_pretty(found).map_err(|error| error.to_string())? + "\n"
    } else {
        shown(found)
    };
    if options.watch && !options.json && std::io::stdout().is_terminal() {
        // From the top of an empty screen.
        print!("\u{1b}[H\u{1b}[2J{text}");
    } else {
        print!("{text}");
    }
    let _ = std::io::Write::flush(&mut std::io::stdout());
    Ok(())
}

/// The commands on machines that have not ended.
async fn unfinished(providers: &Providers<'_>) -> Result<Vec<Run>, String> {
    let runs = tokio::time::timeout(RUNS_LIMIT, runs::unfinished(providers.host())).await;
    runs.unwrap_or_else(|_| Err("Bcode's server did not answer in time".to_owned()))
        .map_err(|error| {
            let error = printable(&error);
            format!("the commands on machines are not known: {error}")
        })
}

/// Those that are on one of these machines, or wait for one that is meant.
fn of_these(mut runs: Vec<Run>, which: &Which, machines: &[MachineStatus]) -> Vec<Run> {
    runs.retain(|run| {
        which.all
            || machines.iter().any(|one| is_there(run, one))
            || run.on.is_none() && which.names.contains(&run.machine)
    });
    runs
}

fn is_there(run: &Run, on: &MachineStatus) -> bool {
    runs::is_on(run, &on.provider, &on.machine.id, &on.machine.name)
}

/// Which machines may be looked at again, by provider and identifier, and until when that holds. The
/// user asked for the first look, and for none of those after it.
#[derive(Default)]
struct MayLook(Mutex<BTreeMap<(String, String), Instant>>);

impl MayLook {
    /// Why this machine is to be left alone now, if so.
    ///
    /// # Errors
    /// Its provider could not say.
    async fn left_alone(
        &self,
        one: &One<'_, '_>,
        limit: Duration,
    ) -> Result<Option<String>, String> {
        let (provider, id) = (one.provider, &one.machine.id);
        let key = (provider.info.provider_id.clone(), id.clone());
        let known = || self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if known()
            .get(&key)
            .is_some_and(|until| Instant::now() < *until)
        {
            return Ok(None);
        }
        let answer = tokio::time::timeout(limit, provider.left_alone(id)).await;
        let leave = answer.map_err(|_| "its provider did not answer in time".to_owned())??;
        if leave.is_some() {
            // An open connection may count as use.
            provider.channels.end(id);
        } else {
            known().insert(key, Instant::now() + MAY_LOOK);
        }
        Ok(leave.map(|why| format!("left alone, as {why}")))
    }
}

/// What the look before came to.
#[derive(Clone, Copy)]
struct Earlier<'e> {
    found: &'e MachinesStatus,
    may_look: &'e MayLook,
}

impl<'e> Earlier<'e> {
    fn of(&self, one: &One<'_, '_>) -> Option<&'e MachineStatus> {
        self.found.machines.iter().find(|status| {
            status.machine.id == one.machine.id && status.provider == one.provider.info.provider_id
        })
    }
}

/// Look at a machine again, unless its provider wants it left alone. It is then shown as before.
async fn look_once_more(one: One<'_, '_>, limit: Duration, before: Earlier<'_>) -> MachineStatus {
    if one.machine.state != MachineState::Running {
        return look_at(one, limit).await;
    }
    let why = match before.may_look.left_alone(&one, limit).await {
        Ok(None) => return look_at(one, limit).await,
        Ok(Some(why)) => why,
        Err(problem) => return told_of(&one, Err(problem)),
    };
    let earlier = before.of(&one);
    let earlier = earlier.filter(|status| status.machine.state == MachineState::Running);
    let Some((mut look, problem)) =
        earlier.and_then(|status| Some((status.look.clone()?, status.problem.clone())))
    else {
        return told_of(&one, Err(why));
    };
    if !look.problems.contains(&why) {
        look.problems.push(why);
    }
    status_of(&one, Some(look), problem)
}

/// Whether nobody needs to look at a machine now: it may fall asleep, and nothing was going on there
/// at a look that is not old.
fn may_doze(provider: &Provider<'_>, look: &MachineLook) -> bool {
    let age = current_unix_timestamp_ms().saturating_sub(look.observed_at_ms);
    provider.lets_sleep()
        && !look.agents_unknown
        && look.running_layers.is_empty()
        && u128::from(age) < LEFT_ALONE.as_millis()
        && !(look.agents.iter())
            .any(|agent| agent.state.is_busy() || agent.state == AgentState::Unknown)
}

/// What was found before of machines that are left alone now, with the machines as they are now.
fn dozing(machines: &mut Vec<One<'_, '_>>, before: Earlier<'_>) -> Vec<MachineStatus> {
    let mut kept = Vec::new();
    machines.retain(|one| {
        let earlier = before.of(one).filter(|status| status.problem.is_none());
        let look = earlier.and_then(|status| status.look.as_ref());
        let look = look.filter(|look| may_doze(one.provider, look));
        let Some(look) = look.filter(|_| one.machine.state == MachineState::Running) else {
            return true;
        };
        kept.push(status_of(one, Some(look.clone()), None));
        false
    });
    kept
}

/// Look at all of these machines at once. `before` is what the last look came to.
async fn gather(
    providers: &Providers<'_>,
    which: &Which,
    limit: Duration,
    before: Option<Earlier<'_>>,
) -> MachinesStatus {
    let Chosen {
        mut machines,
        mut missing,
        problems,
    } = choose(providers, which).await;
    missing.extend(problems);
    let all = machines.clone();
    let kept = kept_until(&all);
    let alone = before.map_or_else(Vec::new, |before| dozing(&mut machines, before));
    let (mut machines, allowances, kept) = join3(
        look_at_all(machines.clone(), limit, before),
        allowances(providers),
        kept,
    )
    .await;
    machines.extend(alone);
    for status in &mut machines {
        let key = (status.provider.clone(), status.machine.id.clone());
        status.kept_until = kept.get(&key).copied();
        if let Some(look) = &mut status.look {
            only_meant(which, &key.0, &status.machine.name, look);
        }
    }
    let now = current_unix_timestamp_ms();
    machines.sort_by_cached_key(|machine| {
        (
            urgency(
                &machine.machine,
                machine.problem.is_some(),
                machine.look.as_ref(),
                now,
            ),
            crate::choose::natural(&machine.machine.name),
            machine.provider.clone(),
        )
    });
    MachinesStatus {
        version: MACHINE_STATUS_VERSION,
        observed_at_ms: now,
        machines,
        runs: Vec::new(),
        allowances,
        problems: missing,
    }
}

/// Whether another command here just made this machine and still sets it up. It is busy with that, and
/// has nothing to tell yet.
fn is_set_up_now(one: &One<'_, '_>) -> bool {
    let provider = &one.provider.info.provider_id;
    one.machine.state == MachineState::Running && Starts::here().sets_up(provider, &one.machine.id)
}

/// A machine that is set up now. It cannot be used yet, as one that starts.
fn new_one(mut one: One<'_, '_>) -> MachineStatus {
    one.machine.state = MachineState::Starting;
    one.machine.detail = Some("it is being set up".to_owned());
    status_of(&one, None, None)
}

/// All of these machines. Once most of them answered, the others get only a little longer.
async fn look_at_all(
    machines: Vec<One<'_, '_>>,
    limit: Duration,
    before: Option<Earlier<'_>>,
) -> Vec<MachineStatus> {
    let mut looks: Vec<BoxFuture<'_, _>> = Vec::new();
    let (new, machines): (Vec<_>, Vec<_>) = (machines.into_iter()).partition(is_set_up_now);
    for one in machines.iter().cloned() {
        looks.push(match before {
            Some(before) => Box::pin(look_once_more(one, limit, before)),
            None => Box::pin(look_at(one, limit)),
        });
    }
    let answered = |status: &MachineStatus| status.problem.is_none();
    let (mut found, late) = most(looks, LOOKS_AT_ONCE, answered).await;
    let late = machines
        .iter()
        .enumerate()
        .filter(|(at, _)| late.contains(at));
    found.extend(late.map(|(_, one)| {
        told_of(
            one,
            Err("did not answer in the time of the others".to_owned()),
        )
    }));
    found.extend(new.into_iter().map(new_one));
    found
}

/// The results of all of these, with so many under way at once, and the places of those that were
/// given up. Once most came to a result, those left get as long as the slowest that `answered`, and
/// [`STRAGGLERS`] more, from when the last of them began.
async fn most<T: Send>(
    all: Vec<BoxFuture<'_, T>>,
    at_once: usize,
    answered: fn(&T) -> bool,
) -> (Vec<T>, BTreeSet<usize>) {
    let count = all.len();
    let mut waiting: BTreeSet<_> = (0..count).collect();
    let mut timed: Vec<BoxFuture<'_, _>> = Vec::new();
    for (at, one) in all.into_iter().enumerate() {
        timed.push(Box::pin(async move {
            let began = tokio::time::Instant::now();
            (at, one.await, began.elapsed())
        }));
    }
    let mut results = stream::iter(timed).buffer_unordered(at_once);
    let mut last_began = None;
    let mut slowest = Duration::ZERO;
    let mut ends = None;
    let mut found = Vec::new();
    loop {
        // No other waits for its turn.
        if last_began.is_none() && found.len() + at_once >= count {
            last_began = Some(tokio::time::Instant::now());
        }
        if let Some(began) = last_began
            && found.len() * 4 >= count * 3
        {
            let patience = LEAST_PATIENCE.max(slowest + STRAGGLERS);
            ends = ends.or_else(|| Some(began + patience));
        }
        let next = match ends {
            None => Ok(results.next().await),
            Some(ends) => tokio::time::timeout_at(ends, results.next()).await,
        };
        let Ok(Some((at, result, took))) = next else {
            return (found, waiting);
        };
        waiting.remove(&at);
        if answered(&result) {
            slowest = slowest.max(took);
        }
        found.push(result);
    }
}

/// One machine as it is now, or as it was at the last look when it cannot be reached.
pub async fn look_at(one: One<'_, '_>, limit: Duration) -> MachineStatus {
    let fresh = if one.machine.state == MachineState::Running {
        look::look(one.provider, &one.machine, At::Everything, limit).await
    } else {
        let state = one.provider.status(&one.machine);
        Err(match rest::of(one.provider, &one.machine) {
            Some(resting) => format!(
                "it is {state} until {}, for a usage limit",
                work::local_time(resting.until)
            ),
            None if rest::unused_since(one.provider, &one.machine).is_some() => {
                format!("it is {state}, as nobody used it, and starts when you use it")
            }
            None => format!("it is {state}"),
        })
    };
    told_of(&one, fresh)
}

/// A machine with what a look at it came to.
fn told_of(one: &One<'_, '_>, fresh: Result<MachineLook, String>) -> MachineStatus {
    let (provider, machine) = (one.provider, &one.machine);
    let (look, problem) = match fresh {
        Ok(look) => (Some(remember(provider, machine, look)), None),
        Err(problem) => (look::kept(provider, machine), Some(problem)),
    };
    status_of(one, look, problem)
}

fn status_of(
    one: &One<'_, '_>,
    look: Option<MachineLook>,
    problem: Option<String>,
) -> MachineStatus {
    let (provider, machine) = (one.provider, &one.machine);
    MachineStatus {
        provider: provider.info.provider_id.clone(),
        profile: record::load(&provider.info.provider_id, machine)
            .and_then(|record| record.profile),
        machine: machine.clone(),
        asleep: provider.is_asleep(machine),
        kept_until: None,
        short: sizing::noted_of(provider, machine),
        kept_on: (look.as_ref()).and_then(|look| rest::kept_on(provider, machine, &look.commands)),
        look,
        problem,
    }
}

/// Keep a look for later. One that tells of no agent, because the machine could not, does not take the
/// place of what was known of them, and says what that was.
pub fn remember(provider: &Provider<'_>, machine: &Machine, mut look: MachineLook) -> MachineLook {
    let before = (look.agents_unknown && look.agents.is_empty())
        .then(|| look::kept(provider, machine))
        .flatten()
        .filter(|before| !before.agents.is_empty());
    let Some(mut before) = before else {
        look::keep(provider, machine, &look);
        return look;
    };
    if let Some(agent) = present(&before, look.observed_at_ms).first() {
        let age = span(look.observed_at_ms.saturating_sub(before.observed_at_ms));
        look.problems.insert(
            0,
            format!("as of {age} ago: {}: {}", word(&agent.state), detail(agent)),
        );
    }
    // The age stays that of the agents. The rest is newer than it says.
    before.resources = look.resources;
    before.running_layers.clone_from(&look.running_layers);
    before.commands.clone_from(&look.commands);
    if !look.checkouts_unknown {
        before.checkouts.clone_from(&look.checkouts);
        before.checkouts_unknown = false;
    }
    look::keep(provider, machine, &before);
    look
}

/// Until when the disks of those machines that are off are kept, by provider and identifier. One that
/// fails to tell is no reason to show less.
pub async fn kept_until(machines: &[One<'_, '_>]) -> BTreeMap<(String, String), u64> {
    let mut providers = BTreeMap::new();
    for one in machines {
        if one.machine.state == MachineState::Stopped && one.provider.offered().can(Ability::Kept) {
            providers.insert(&*one.provider.info.provider_id, one.provider);
        }
    }
    let mut asked: Vec<BoxFuture<'_, _>> = Vec::new();
    for (id, provider) in providers {
        asked.push(Box::pin(async move {
            let kept = tokio::time::timeout(ALLOWANCE_LIMIT, provider.kept()).await;
            (id, kept.ok().and_then(Result::ok).unwrap_or_default())
        }));
    }
    let all = join_all(asked).await.into_iter();
    all.flat_map(|(id, kept)| {
        let each = kept.into_iter();
        each.map(move |kept| ((id.to_owned(), kept.id), kept.until))
    })
    .collect()
}

async fn allowance(provider: &Provider<'_>) -> Option<ProviderAllowance> {
    let allowance = tokio::time::timeout(ALLOWANCE_LIMIT, provider.allowance()).await;
    Some(ProviderAllowance {
        provider: provider.info.provider_id.clone(),
        allowance: allowance.ok()?.ok()?,
    })
}

/// What is left at each provider that can tell. One that fails to is no reason to show less.
async fn allowances(providers: &Providers<'_>) -> Vec<ProviderAllowance> {
    let all = providers.all().await;
    let mut asked: Vec<BoxFuture<'_, _>> = Vec::new();
    for provider in all {
        if provider.tells_allowance() && provider.problem().is_none() {
            asked.push(Box::pin(allowance(provider)));
        }
    }
    join_all(asked).await.into_iter().flatten().collect()
}

/// The agents that are worth a line, those that matter most now first: all that are not history.
pub fn present(look: &MachineLook, now: u64) -> Vec<&AgentStatus> {
    by_relevance(&look.agents, now)
        .into_iter()
        .filter(|(relevance, _)| *relevance != Relevance::Past)
        .map(|(_, agent)| agent)
        .collect()
}

/// Where a machine stands among others, the most urgent first, by the most urgent agent that is not
/// history, also while another one works. `unanswered` is whether it did not tell what it does now.
pub fn urgency(machine: &Machine, unanswered: bool, look: Option<&MachineLook>, now: u64) -> u8 {
    let agents = look.map_or_default(|look| present(look, now));
    let most = (agents.iter().map(|agent| agent.state.urgency())).min();
    let most = most.unwrap_or_else(|| AgentState::Idle.urgency());
    match machine.state {
        MachineState::Failed => AgentState::Failed { reason: None }.urgency(),
        // One that runs but cannot be reached, or does not tell of all agents, may need somebody.
        MachineState::Running if unanswered || look.is_some_and(|look| look.agents_unknown) => {
            most.min(AgentState::Unknown.urgency())
        }
        MachineState::Running => most,
        _ => AgentState::Idle.urgency() + 1,
    }
}

/// Whether an agent works on a machine.
fn machine_use(machine: &MachineStatus, now: u64) -> MachineUse {
    let look = (machine.look.as_ref()).filter(|_| machine.problem.is_none());
    let agents = look.map_or_default(|look| by_relevance(&look.agents, now));
    let is_on = !matches!(
        machine.machine.state,
        MachineState::Stopped | MachineState::Failed
    );
    // One of which nobody can tell may work.
    let tells = look.is_some_and(|look| {
        let mut agents = look.agents.iter();
        !look.agents_unknown && agents.all(|agent| agent.state != AgentState::Unknown)
    });
    MachineUse::of(
        is_on,
        agents.into_iter().map(|(relevance, _)| relevance),
        tells || machine.machine.state != MachineState::Running,
    )
}

/// How many machines work and how many do not. Nothing for a single one.
fn uses(machines: &[MachineStatus], now: u64) -> Option<String> {
    let uses: Vec<_> = (machines.iter())
        .map(|machine| machine_use(machine, now))
        .collect();
    let counts = MachineUse::ALL.map(|one| (one, uses.iter().filter(|used| **used == one).count()));
    let told: Vec<_> = (counts.into_iter())
        .filter(|(used, count)| *count > 0 || *used == MachineUse::Works)
        .map(|(used, count)| format!("{count} {}", used.label()))
        .collect();
    (machines.len() > 1).then(|| format!("machines: {}", told.join(", ")))
}

/// What an agent does, in a word or two.
pub const fn word(state: &AgentState) -> &'static str {
    match state {
        AgentState::NeedsAnswer { .. } => "waits for an answer",
        AgentState::Failed { .. } => "failed",
        AgentState::UsageLimit { goes_on: true, .. } => "waits for a usage limit",
        AgentState::UsageLimit { .. } => "at a usage limit",
        AgentState::Silent { .. } => "silent",
        AgentState::Working => "working",
        AgentState::Interrupted => "interrupted",
        AgentState::Finished => "finished",
        AgentState::Ended => "ended",
        AgentState::Idle => "idle",
        AgentState::Unknown => "unknown",
    }
}

/// When a usage limit ends, which is at this time.
pub fn ends_in(until_ms: u64) -> String {
    let left = until_ms.saturating_sub(current_unix_timestamp_ms());
    format!("ends in {}", span(left))
}

/// A time span, such as `3m` or `2h05m`.
pub fn span(milliseconds: u64) -> String {
    let minutes = milliseconds / MINUTE;
    match minutes {
        0 => format!("{}s", milliseconds / 1000),
        1..60 => format!("{minutes}m"),
        60..2880 => format!("{}h{:02}m", minutes / 60, minutes % 60),
        _ => format!("{}d", minutes / 1440),
    }
}

/// How much of something is used, in percent, with a mark when little is left.
fn used(total: Option<u64>, free: Option<u64>) -> String {
    let (Some(total @ 1..), Some(free)) = (total, free) else {
        return "-".to_owned();
    };
    let percent = u128::from(total.saturating_sub(free)) * 100 / u128::from(total);
    let mark = if percent >= 90 { "!" } else { "" };
    format!("{percent}%{mark}")
}

fn load(resources: &MachineResources) -> String {
    let Some(load) = resources.load_hundredths else {
        return "-".to_owned();
    };
    let processors = resources
        .processors
        .map_or_else(String::new, |processors| format!("/{processors}"));
    format!("{}.{}{processors}", load / 100, load % 100 / 10)
}

/// The checkout that an agent works in, or the only one there is.
fn checkout_of<'l>(
    look: &'l MachineLook,
    agent: Option<&AgentStatus>,
) -> Option<&'l CheckoutStatus> {
    let directory = agent.and_then(|agent| agent.directory.as_deref());
    let within = directory.and_then(|directory| {
        look.checkouts
            .iter()
            .filter(|checkout| {
                format!("{directory}/").contains(&format!("/{}/", checkout.directory))
            })
            .max_by_key(|checkout| checkout.directory.len())
    });
    within.or(match &look.checkouts[..] {
        [only] => Some(only),
        _ => None,
    })
}

/// A branch, with what is only there.
fn branch(checkout: &CheckoutStatus) -> String {
    let mut text = checkout
        .branch
        .clone()
        .unwrap_or_else(|| "no branch".to_owned());
    if checkout.uncommitted_files > 0 {
        let _ = write!(text, " +{}", checkout.uncommitted_files);
    }
    if checkout.unpushed_commits > 0 {
        let _ = write!(text, " ^{}", checkout.unpushed_commits);
    }
    if checkout.unread {
        text.push_str(" ?");
    }
    if let Some(request) = &checkout.pull_request {
        let _ = write!(text, " #{}", request.number);
    }
    text
}

fn clipped(text: &str) -> String {
    let text = printable(text);
    let mut text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if let Some((end, _)) = text.char_indices().nth(SHOWN_LETTERS) {
        text.truncate(end);
        text.push('…');
    }
    text
}

/// What to know about an agent beside its state: what it asks, why it failed, or what it said last.
fn detail(agent: &AgentStatus) -> String {
    let said = || agent.last_text.as_deref().map_or_default(clipped);
    match &agent.state {
        AgentState::Silent {
            tool: Some(tool), ..
        } => format!("No start confirmed for {}", clipped(tool)),
        AgentState::NeedsAnswer { asks } => {
            let more = asks.len().saturating_sub(1);
            asks.first().map_or_else(said, |ask| {
                let mut text = clipped(&ask.text);
                if more > 0 {
                    let _ = write!(text, " (and {more} more)");
                }
                text
            })
        }
        AgentState::Failed {
            reason: Some(reason),
        } => clipped(reason),
        AgentState::UsageLimit {
            reason, until_ms, ..
        } => {
            let ends = until_ms.map(ends_in);
            let parts: Vec<_> = ends
                .into_iter()
                .chain(reason.as_deref().map(clipped))
                .collect();
            parts.join(", ")
        }
        _ => said(),
    }
}

type Row = [String; HEAD.len()];

const HEAD: [&str; 8] = [
    "STATE", "MACHINE", "FOR", "STOPS IN", "DISK", "MEMORY", "LOAD", "WHAT",
];

/// One line for each agent that is not history. The machines are in the order in which they were
/// found, and the agents of each stay together.
fn shown(found: &MachinesStatus) -> String {
    let now = found.observed_at_ms;
    let rows: Vec<_> = (found.machines.iter())
        .flat_map(|machine| {
            let mut runs = found
                .runs
                .iter()
                .filter(|run| is_there(run, machine))
                .peekable();
            let mut rows = rows_of(machine, now, runs.peek().is_some());
            rows.extend(runs.map(|run| row_of(run, "", now)));
            rows
        })
        .chain({
            // Some wait for a machine that is not there.
            let is_there = |run: &&Run| !found.machines.iter().any(|one| is_there(run, one));
            let runs = found.runs.iter().filter(is_there);
            runs.map(|run| row_of(run, runs::machine(run), now))
        })
        .collect();
    let mut text = String::new();
    if rows.is_empty() {
        text.push_str("no machines\n");
    } else {
        let head = HEAD.map(str::to_owned);
        let widths: Vec<_> = (0..HEAD.len())
            .map(|column| {
                let cells = std::iter::once(&head).chain(&rows);
                cells
                    .map(|cells| cells[column].chars().count())
                    .max()
                    .unwrap_or_default()
            })
            .collect();
        for cells in std::iter::once(&head).chain(&rows) {
            let mut line = String::new();
            for (cell, width) in cells.iter().zip(&widths) {
                let _ = write!(line, "{cell:width$}  ");
            }
            text.push_str(line.trim_end());
            text.push('\n');
        }
    }
    if let Some(uses) = uses(&found.machines, now) {
        let _ = writeln!(text, "{uses}");
    }
    for ProviderAllowance {
        provider,
        allowance,
    } in &found.allowances
    {
        let _ = writeln!(text, "{provider}: {}", left(allowance, now));
    }
    text
}

/// A command that this computer runs on a machine.
fn row_of(run: &Run, machine: &str, now: u64) -> Row {
    let (state, since, what) = runs::brief(run, now);
    let mut row = Row::default();
    [row[0], row[1], row[2], row[HEAD.len() - 1]] = [state, printable(machine), since, what];
    row
}

/// How long the disk of a machine that is off is still kept.
fn kept(machine: &MachineStatus, now: u64) -> Option<String> {
    let left = machine.kept_until?.saturating_mul(1000).saturating_sub(now);
    Some(format!("kept for {} more", span(left)))
}

/// An agent that works so long before the end of its machine is told of it, in milliseconds.
const SOON: u64 = 15 * MINUTE;

fn machine_state(machine: &MachineStatus, has_run: bool) -> &'static str {
    let look = machine.look.as_ref();
    match machine.machine.state {
        MachineState::Running if machine.problem.is_some() => "no answer",
        MachineState::Running if look.is_some_and(|look| !look.running_layers.is_empty()) => {
            "running layer"
        }
        MachineState::Running if has_run || look.is_some_and(|look| !look.commands.is_empty()) => {
            "busy"
        }
        MachineState::Running => "no agent",
        MachineState::Starting => "starting",
        MachineState::Stopping => "stopping",
        MachineState::Stopped if machine.asleep => "asleep",
        MachineState::Stopped => "stopped",
        MachineState::Failed => "failed",
    }
}

fn rows_of(machine: &MachineStatus, now: u64, has_run: bool) -> Vec<Row> {
    let look = machine.look.as_ref();
    let problems: Vec<_> = look.map_or_default(|look| {
        (look.problems.iter())
            .map(|problem| clipped(problem))
            .collect()
    });
    let agents = look.map_or_default(|look| present(look, now));
    let runs = machine.machine.state == MachineState::Running;
    let live_look = look.filter(|_| runs && machine.problem.is_none());
    // Agents that it did not tell of get a line as well.
    let untold = machine.problem.is_none() && look.is_some_and(|look| look.agents_unknown);
    if (agents.is_empty() && !untold) || !runs {
        let state = machine_state(machine, has_run);
        let layers = live_look
            .into_iter()
            .flat_map(|look| &look.running_layers)
            .map(|name| clipped(name));
        let what = layers
            .chain(machine.short.as_deref().map(printable))
            .chain(machine.kept_on.clone().filter(|_| runs))
            .chain([branch_of(look, agents.first().copied())])
            .chain(machine.machine.detail.as_deref().map(clipped))
            .chain(kept(machine, now))
            .chain(problems)
            .collect();
        return vec![row(machine, now, true, state, "-".to_owned(), what)];
    }
    let mut agents: Vec<_> = agents.into_iter().map(Some).collect();
    if untold {
        // One of them may wait as well, but those that are known to come first.
        let waits = |agent: &AgentStatus| {
            matches!(
                agent.state,
                AgentState::NeedsAnswer { .. } | AgentState::Silent { .. }
            )
        };
        let known = agents.iter().flatten().take_while(|agent| waits(agent));
        let known = known.count();
        agents.insert(known, None);
    }
    let mut rows = Vec::new();
    let short = machine.short.as_deref().map(printable);
    for (at, agent) in agents.into_iter().enumerate() {
        let is_first = at == 0;
        let Some(agent) = agent else {
            let state = AgentState::Unknown;
            // The reason belongs here, wherever this line comes.
            let cells = row(
                machine,
                now,
                is_first,
                word(&state),
                "-".to_owned(),
                problems.clone(),
            );
            rows.push(cells);
            continue;
        };
        let who = [&agent.harness, &agent.model];
        let who: Vec<_> = (who.into_iter().flatten())
            .map(|part| printable(part))
            .collect();
        let mut what = vec![branch_of(look, Some(agent)), who.join(" "), detail(agent)];
        if is_first && let Some(look) = live_look {
            what.extend(
                look.running_layers
                    .iter()
                    .map(|layer| format!("running layer {}", clipped(layer))),
            );
        }
        if is_first && !untold {
            what.extend(problems.iter().cloned());
        }
        if is_first {
            // It may be why an agent gets nowhere.
            what.splice(0..0, short.clone());
            what.extend(machine.kept_on.clone());
        }
        if let Some(ends) = machine.machine.stops_at
            && agent.state == AgentState::Working
            && (ends * 1000).saturating_sub(now) <= SOON
        {
            what.insert(
                0,
                format!(
                    "the machine ends before long; `bcode machine extend {}` gives it more time if it can",
                    printable(&machine.machine.name)
                ),
            );
        }
        let state = if machine.problem.is_some() {
            what.insert(0, word(&agent.state).to_owned());
            "no answer"
        } else {
            word(&agent.state)
        };
        let since = match agent.state {
            AgentState::Silent { since_ms, .. } => since_ms,
            _ => agent.last_activity_ms,
        };
        let since = span(now.saturating_sub(since));
        rows.push(row(machine, now, is_first, state, since, what));
    }
    rows
}

fn branch_of(look: Option<&MachineLook>, agent: Option<&AgentStatus>) -> String {
    look.and_then(|look| checkout_of(look, agent))
        .map_or_default(|checkout| printable(&branch(checkout)))
}

/// One line. What is true of the machine as a whole is only in its first.
fn row(
    machine: &MachineStatus,
    now: u64,
    is_first: bool,
    state: &str,
    since: String,
    mut what: Vec<String>,
) -> Row {
    let look = machine.look.as_ref();
    let resources = look.map_or_default(|look| look.resources);
    let runs = machine.machine.state == MachineState::Running;
    let stops = machine.machine.stops_at.filter(|_| runs).map_or_else(
        || "-".to_owned(),
        |at| span((at * 1000).saturating_sub(now)),
    );
    let facts = if is_first {
        [
            stops,
            used(resources.disk_total_bytes, resources.disk_free_bytes),
            used(resources.memory_total_bytes, resources.memory_free_bytes),
            load(&resources),
        ]
    } else {
        Default::default()
    };
    what.retain(|part| !part.is_empty());
    let mut what = what.join(" · ");
    if let Some(problem) = &machine.problem {
        let age = look.map(|look| span(now.saturating_sub(look.observed_at_ms)));
        let age = age.map_or_default(|age| format!("; as of {age} ago"));
        let colon = if what.is_empty() { "" } else { ": " };
        what = format!("{}{age}{colon}{what}", clipped(problem));
    } else if let Some(look) = look
        && let age = now.saturating_sub(look.observed_at_ms)
        && age >= 2 * MINUTE
    {
        // Nobody looks at one all the time that may fall asleep.
        let point = if what.is_empty() { "" } else { " · " };
        what = format!("{what}{point}as of {} ago", span(age));
    }
    let [stops, disk, memory, load] = facts;
    [
        state.to_owned(),
        printable(&machine.machine.name),
        since,
        stops,
        disk,
        memory,
        load,
        what,
    ]
}

/// What is left at a provider, and for how long.
fn left(allowance: &MachineAllowance, now: u64) -> String {
    let unit = printable(&allowance.unit);
    let mut text = format!("{:.1} {unit} left", allowance.left);
    if let Some(used) = allowance.used_per_hour {
        let _ = write!(text, ", {used:.1} used in an hour now");
    }
    let hours = |hours: f64| {
        Duration::try_from_secs_f64(hours * 3600.0).map_or_else(
            |_| "years".to_owned(),
            |lasts| span(u64::try_from(lasts.as_millis()).unwrap_or(u64::MAX)),
        )
    };
    if let Some(lasts) = allowance.hours_left() {
        let _ = write!(text, ", which lasts {}", hours(lasts));
    }
    if let Some(renews) = allowance.renews_at {
        let _ = write!(
            text,
            "; filled up in {}",
            span((renews * 1000).saturating_sub(now))
        );
    }
    text
}

/// Something that happened, for people.
fn told(event: &MachineEvent) -> String {
    let machine = printable(&event.machine);
    let Some(agent) = &event.agent else {
        let problem = event.problem.as_deref().unwrap_or("it is gone");
        return format!("{machine}\t{}", printable(problem));
    };
    format!(
        "{machine}\t{}\t{}\t{}",
        word(&agent.state),
        agent.session_id,
        detail(agent)
    )
}

/// What is known of the agents of one machine from the looks before.
#[derive(Debug, Default)]
struct Seen {
    agents: BTreeMap<SessionId, (AgentState, Option<String>, u64)>,
    /// Whether there was a look at it.
    looked: bool,
    /// It was off for a usage limit when its provider was last asked, and starts again by itself.
    rests: bool,
    /// The agent that did something last.
    newest: Option<AgentStatus>,
    /// Why the last look failed, or left open what its agents do.
    problem: Option<String>,
    /// How many looks failed in a row.
    unanswered: u32,
    /// How many looks in a row failed, or left it open without showing an agent that works.
    uncertain: u32,
}

/// Whether waiting for a machine makes sense.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Prospect {
    /// Something may happen there.
    Open,
    /// Nobody can tell whether an agent works there.
    Unknown,
    /// No agent works there.
    Nothing,
}

impl Seen {
    /// Take in a look, and tell which agents somebody waits for: those that need an answer now, and
    /// those that ended a turn since the last look.
    fn take(&mut self, look: &MachineLook) -> Vec<AgentStatus> {
        self.unanswered = 0;
        let mut events = Vec::new();
        for agent in &look.agents {
            let before = self.agents.insert(
                agent.session_id,
                (
                    agent.state.clone(),
                    agent.last_text.clone(),
                    agent.last_activity_ms,
                ),
            );
            let worked = before.as_ref().is_some_and(|(state, ..)| state.is_busy());
            let happened = match &agent.state {
                AgentState::NeedsAnswer { .. } => true,
                // Whoever began it waits for it already.
                _ if agent.parent_id.is_some() => false,
                AgentState::Finished
                | AgentState::Failed { .. }
                | AgentState::Interrupted
                | AgentState::UsageLimit { goes_on: false, .. } => match before {
                    Some((_, text, at)) => {
                        // A short turn may have begun and ended between two looks.
                        worked || at < agent.last_activity_ms && text != agent.last_text
                    }
                    None => self.looked,
                },
                // Nobody can tell how, but it does not work any more.
                AgentState::Ended | AgentState::Unknown => worked,
                _ => false,
            };
            if happened {
                events.push(agent.clone());
            }
        }
        if !look.agents_unknown {
            // The others are gone.
            let there: BTreeSet<_> = look.agents.iter().map(|agent| agent.session_id).collect();
            self.agents.retain(|id, _| there.contains(id));
        }
        let unknown = (self.agents.values())
            .filter(|(state, ..)| *state == AgentState::Unknown)
            .count();
        self.problem = if look.agents_unknown {
            Some(look.problems.join("; "))
        } else if unknown > 0 {
            Some(format!(
                "it cannot tell what {unknown} of its agents {}",
                if unknown == 1 { "does" } else { "do" }
            ))
        } else {
            None
        };
        let shows_work = look.agents.iter().any(|agent| agent.state.is_busy());
        self.uncertain = if self.problem.is_some() && !shows_work {
            self.uncertain + 1
        } else {
            0
        };
        self.looked = true;
        self.newest = (look.agents.iter())
            .find(|agent| agent.parent_id.is_none())
            .cloned();
        events
    }

    /// Whether an agent worked there at the last look that told.
    fn works(&self) -> bool {
        self.agents.values().any(|(state, ..)| state.is_busy())
    }

    fn prospect(&self, state: MachineState) -> Prospect {
        let most = if self.works() {
            MOST_LOST
        } else {
            MOST_UNCERTAIN
        };
        match state {
            MachineState::Starting => Prospect::Open,
            _ if self.rests => Prospect::Open,
            MachineState::Running if self.problem.is_some() && self.uncertain >= most => {
                Prospect::Unknown
            }
            MachineState::Running if self.problem.is_some() || self.works() => Prospect::Open,
            // It is about to be told.
            _ if self.works() => Prospect::Open,
            _ => Prospect::Nothing,
        }
    }
}

/// Return when an agent finished, failed or needs an answer, and tell which.
pub async fn wait(providers: &Providers<'_>, options: Wait) -> Result<u8, String> {
    let which = which(providers, &options.names, options.session.as_deref()).await?;
    let ends = options.timeout.map(|limit| Instant::now() + limit);
    let waited = wait_for(providers, &which, ends, WAIT_EVERY).await?;
    let code = match waited.outcome {
        WaitOutcome::Happened => 0,
        WaitOutcome::NothingWorks => {
            eprintln!("no agent works there, so there is nothing to wait for");
            NOTHING_WORKS
        }
        WaitOutcome::Unknown => {
            eprintln!(
                "no agent is known to work there, but not every machine tells:\n{}",
                waited.problems.join("\n")
            );
            UNKNOWN
        }
        WaitOutcome::TimeIsUp => {
            eprintln!("the time is up, and no agent finished, failed or needs an answer");
            TIME_IS_UP
        }
    };
    if options.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&waited).map_err(|error| error.to_string())?
        );
    } else {
        for event in &waited.events {
            println!("{}", told(event));
        }
    }
    Ok(code)
}

/// What the looks at one machine came to so far.
struct Standing {
    prospect: Prospect,
    newest: Option<MachineEvent>,
    problem: Option<String>,
}

fn waited(
    outcome: WaitOutcome,
    events: Vec<MachineEvent>,
    problems: Vec<String>,
) -> MachinesWaited {
    MachinesWaited {
        version: MACHINE_STATUS_VERSION,
        observed_at_ms: current_unix_timestamp_ms(),
        outcome,
        events,
        problems,
    }
}

/// Look at the machines that were there at the beginning until something happens on one. Each is
/// looked at again and again by itself, so that a slow one holds up nobody.
async fn wait_for(
    providers: &Providers<'_>,
    which: &Which,
    ends: Option<Instant>,
    every: Duration,
) -> Result<MachinesWaited, String> {
    // Whoever set a short time still gets one look.
    let first_ends = ends.map(|ends| ends.max(Instant::now() + SHORTEST_LOOK));
    let chosen = by(first_ends, choose(providers, which)).await;
    let Some(chosen) = chosen else {
        let problem = "not every provider told its machines in time".to_owned();
        return Ok(waited(WaitOutcome::TimeIsUp, Vec::new(), vec![problem]));
    };
    let chosen = chosen.found()?;
    let mut problems = chosen.problems;
    for problem in &problems {
        eprintln!("{problem}");
    }
    if chosen.machines.is_empty() {
        return Err("there is no machine to wait for".to_owned());
    }
    let round = Round {
        ends,
        which,
        turns: Semaphore::new(LOOKS_AT_ONCE),
        hurry: Notify::new(),
        may_look: MayLook::default(),
    };
    let mut standings: Vec<Option<Standing>> = Vec::new();
    let mut looks: FuturesUnordered<BoxFuture<'_, _>> = FuturesUnordered::new();
    for (at, one) in chosen.machines.into_iter().enumerate() {
        standings.push(None);
        looks.push(Box::pin(round.look(
            at,
            one,
            Seen::default(),
            Duration::ZERO,
        )));
    }
    let mut told = BTreeSet::new();
    let mut events: Vec<MachineEvent> = Vec::new();
    let mut together = None;
    let outcome = loop {
        let is_first = standings.iter().any(Option::is_none);
        let until = together.or(if is_first { first_ends } else { ends });
        let Some(Some((at, one, seen, happened))) = by(until, looks.next()).await else {
            break if events.is_empty() {
                WaitOutcome::TimeIsUp
            } else {
                WaitOutcome::Happened
            };
        };
        tell_once(&mut told, &one, &seen);
        let name = &one.machine.name;
        standings[at] = Some(Standing {
            prospect: seen.prospect(one.machine.state),
            newest: (seen.newest.clone()).map(|agent| event_on(&one, Some(agent), None)),
            problem: (seen.problem.as_ref()).map(|problem| format!("{name}: {problem}")),
        });
        events.extend(happened);
        if events.is_empty() {
            let found: Vec<_> = standings.iter().flatten().collect();
            let any = |wanted| found.iter().any(|one| one.prospect == wanted);
            if found.len() == standings.len() && !any(Prospect::Open) {
                break if any(Prospect::Unknown) {
                    WaitOutcome::Unknown
                } else {
                    WaitOutcome::NothingWorks
                };
            }
            let dozes = one.provider.lets_sleep()
                && seen.looked
                && seen.prospect(one.machine.state) == Prospect::Nothing;
            let pause = if dozes { LEFT_ALONE } else { every };
            looks.push(Box::pin(round.look(at, one, seen, pause)));
        } else if together.is_none() {
            together = Some(Instant::now() + TOGETHER);
            round.hurry.notify_waiters();
        }
    };
    let mut newest = Vec::new();
    for standing in standings.into_iter().flatten() {
        newest.extend(standing.newest);
        problems.extend(standing.problem);
    }
    if matches!(outcome, WaitOutcome::NothingWorks | WaitOutcome::Unknown) {
        events = newest;
    }
    events.sort_by_key(|event| (event.agent.as_ref()).map_or(0, |agent| agent.state.urgency()));
    Ok(waited(outcome, events, problems))
}

/// What comes of it until then.
async fn by<T>(ends: Option<Instant>, what: impl Future<Output = T>) -> Option<T> {
    match ends {
        None => Some(what.await),
        Some(ends) => tokio::time::timeout_at(ends.into(), what).await.ok(),
    }
}

/// How the looks of one `wait` follow each other.
struct Round<'w> {
    /// When the user's time is up.
    ends: Option<Instant>,
    which: &'w Which,
    /// Only so many are under way at once.
    turns: Semaphore,
    /// Something happened, so that everybody looks once more now.
    hurry: Notify,
    may_look: MayLook,
}

impl Round<'_> {
    /// Look at a machine after `pause`.
    async fn look<'b, 'a>(
        &self,
        at: usize,
        one: One<'b, 'a>,
        seen: Seen,
        pause: Duration,
    ) -> (usize, One<'b, 'a>, Seen, Vec<MachineEvent>) {
        if !pause.is_zero() {
            let _ = tokio::time::timeout(pause, self.hurry.notified()).await;
        }
        // It is never closed.
        let _turn = self.turns.acquire().await;
        let left = self
            .ends
            .map(|ends| ends.saturating_duration_since(Instant::now()));
        let limit = left.map_or(look::LIMIT, |left| left.clamp(SHORTEST_LOOK, look::LIMIT));
        // The user asked for the first look, which has no pause.
        let may_look = (!pause.is_zero()).then_some(&self.may_look);
        let (one, seen, events) = look_again(one, seen, limit, may_look, self.which).await;
        (at, one, seen, events)
    }
}

fn event_on(
    one: &One<'_, '_>,
    agent: Option<AgentStatus>,
    problem: Option<String>,
) -> MachineEvent {
    MachineEvent {
        machine: one.machine.name.clone(),
        provider: one.provider.info.provider_id.clone(),
        agent,
        problem,
    }
}

/// Look at one machine, and ask its provider about it when it does not answer.
async fn look_again<'b, 'a>(
    mut one: One<'b, 'a>,
    mut seen: Seen,
    limit: Duration,
    may_look: Option<&MayLook>,
    which: &Which,
) -> (One<'b, 'a>, Seen, Vec<MachineEvent>) {
    if rest::of(one.provider, &one.machine).is_some() {
        seen.rests = true;
        return (one, seen, Vec::new());
    }
    // It was started again, or somebody said that it stays off.
    if seen.rests
        && let Ok(Some(machine)) = one.provider.look_up(&one.machine.id).await
    {
        one.machine = machine;
        seen.rests = false;
    }
    if is_set_up_now(&one) {
        one.machine.state = MachineState::Starting;
    }
    if one.machine.state == MachineState::Running {
        let leave = match may_look {
            Some(may_look) => may_look.left_alone(&one, limit).await,
            None => Ok(None),
        };
        let looked = match leave {
            Ok(None) => look::look(one.provider, &one.machine, At::Agents, limit).await,
            Ok(Some(why)) => {
                // Where nothing worked, there is nothing to miss.
                if seen.works() || seen.problem.is_some() {
                    seen.problem = Some(why);
                    seen.uncertain += 1;
                }
                return (one, seen, Vec::new());
            }
            Err(problem) => Err(problem),
        };
        match looked {
            Ok(mut look) => {
                let provider = &one.provider.info.provider_id;
                // One that is not listed may work all the same.
                look.agents_unknown |= !only_meant(which, provider, &one.machine.name, &mut look);
                let events = seen.take(&look).into_iter();
                let events = events
                    .map(|agent| event_on(&one, Some(agent), None))
                    .collect();
                return (one, seen, events);
            }
            Err(problem) => {
                seen.problem = Some(problem);
                seen.uncertain += 1;
            }
        }
    } else if !matches!(
        one.machine.state,
        MachineState::Starting | MachineState::Stopping
    ) && !seen.works()
    {
        // It is off or asleep, and nothing is to be expected of it.
        return (one, seen, Vec::new());
    }
    seen.unanswered += 1;
    // Services count requests.
    if seen.unanswered % LOOKS_PER_QUESTION != 1 {
        return (one, seen, Vec::new());
    }
    let state = match one.provider.look_up(&one.machine.id).await {
        Ok(Some(machine)) => {
            one.machine = machine;
            one.provider.status(&one.machine)
        }
        Ok(None) => {
            one.machine.state = MachineState::Stopped;
            "gone".to_owned()
        }
        // It may be there.
        Err(_) => return (one, seen, Vec::new()),
    };
    let ended = matches!(
        one.machine.state,
        MachineState::Stopped | MachineState::Failed
    );
    seen.rests = rest::of(one.provider, &one.machine).is_some();
    let events = if ended && seen.works() && !seen.rests {
        let problem = format!("it is {state}, and its agent had not finished");
        vec![event_on(&one, None, Some(problem))]
    } else {
        Vec::new()
    };
    (one, seen, events)
}

/// Tell once of each agent that stands still but may go on by itself, and of each machine that does
/// not answer.
fn tell_once(told: &mut BTreeSet<String>, one: &One<'_, '_>, seen: &Seen) {
    let name = &one.machine.name;
    for (agent, (state, ..)) in &seen.agents {
        if matches!(
            state,
            AgentState::Silent { .. } | AgentState::UsageLimit { goes_on: true, .. }
        ) && told.insert(agent.to_string())
        {
            eprintln!("{name}\t{}\t{agent}\tgoing on waiting", word(state));
        }
    }
    if let Some(problem) = &seen.problem
        && told.insert(format!("{}/{name}", one.provider.info.provider_id))
    {
        eprintln!("{name}: {problem}; trying again");
    }
}

#[cfg(test)]
#[path = "overview_tests.rs"]
mod tests;

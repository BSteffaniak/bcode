//! `bcode machine status` and `wait`: what machines and the agents on them do.
use crate::{
    choose::{Chosen, LOOKS_AT_ONCE, One, Which, at_once, choose},
    cli::{printable, status},
    look::{self, At},
    providers::{Provider, Providers},
    record,
};
use bcode_machine_models::{
    AgentState, AgentStatus, CheckoutStatus, MACHINE_STATUS_VERSION, MachineAllowance, MachineLook,
    MachineResources, MachineState, MachineStatus, MachinesStatus, ProviderAllowance,
};
use bcode_session_models::{SessionId, current_unix_timestamp_ms};
use clap::Args;
use futures_util::{
    StreamExt as _,
    future::{BoxFuture, join, join_all},
    stream,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Write as _,
    io::IsTerminal as _,
    time::{Duration, Instant},
};

/// How long a provider may take to tell what is left there.
const ALLOWANCE_LIMIT: Duration = Duration::from_secs(20);
/// How long `status` waits for the last few machines after most of them answered.
const STRAGGLERS: Duration = Duration::from_secs(5);
/// How long it waits for all of them in any case.
const LEAST_PATIENCE: Duration = Duration::from_secs(10);
/// Between two looks of `--watch`.
const WATCH_EVERY: Duration = Duration::from_secs(15);
/// Between two looks of `wait`.
const WAIT_EVERY: Duration = Duration::from_secs(10);
/// How many looks of `wait` at a machine that does not answer pass before its provider is asked
/// about it again.
const LOOKS_PER_QUESTION: u32 = 6;
/// How long a session that failed is shown beside newer ones, in milliseconds.
const FAILED_SHOWN: u64 = 24 * 60 * 60 * 1000;
/// How much of what an agent said or asked is shown.
const SHOWN_LETTERS: usize = 100;

const MINUTE: u64 = 60 * 1000;

/// The exit status when the time was up before anything happened, as that of `timeout`.
const TIME_IS_UP: u8 = 124;
/// The exit status when nothing works, so that there is nothing to wait for.
const NOTHING_WORKS: u8 = 3;

#[derive(Debug, Args)]
pub struct Status {
    /// Machines, by name or by a pattern such as 'web*' [default: every machine].
    #[arg(value_name = "NAME")]
    names: Vec<String>,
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
    /// Machines, by name or by a pattern such as 'web*' [default: every machine].
    #[arg(value_name = "NAME")]
    names: Vec<String>,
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

fn minutes(text: &str) -> Result<Duration, String> {
    text.parse::<f64>()
        .ok()
        .and_then(|minutes| Duration::try_from_secs_f64(minutes * 60.0).ok())
        .ok_or_else(|| "that is no number of minutes".to_owned())
}

/// Those that are named, or all.
fn which(names: &[String]) -> Which {
    Which::new(names, names.is_empty())
}

pub async fn show(providers: &Providers<'_>, options: Status) -> Result<(), String> {
    let which = which(&options.names);
    loop {
        let found = gather(providers, &which, look::LIMIT).await;
        let problems = found.problems.clone();
        let text = if options.watch && options.json {
            serde_json::to_string(&found).map_err(|error| error.to_string())? + "\n"
        } else if options.json {
            serde_json::to_string_pretty(&found).map_err(|error| error.to_string())? + "\n"
        } else {
            shown(&found)
        };
        if options.watch && !options.json && std::io::stdout().is_terminal() {
            // From the top of an empty screen.
            print!("\u{1b}[H\u{1b}[2J{text}");
        } else {
            print!("{text}");
        }
        let _ = std::io::Write::flush(&mut std::io::stdout());
        if !options.watch {
            return if problems.is_empty() {
                Ok(())
            } else {
                Err(problems.join("\n"))
            };
        }
        for problem in problems {
            eprintln!("{problem}");
        }
        tokio::time::sleep(WATCH_EVERY).await;
    }
}

/// Look at all of these machines at once.
async fn gather(providers: &Providers<'_>, which: &Which, limit: Duration) -> MachinesStatus {
    let Chosen { machines, problems } = choose(providers, which).await;
    let (mut machines, allowances) =
        join(look_at_all(machines, limit), allowances(providers)).await;
    let now = current_unix_timestamp_ms();
    machines.sort_by_cached_key(|machine| {
        (
            urgency(machine, now),
            crate::choose::natural(&machine.machine.name),
            machine.provider.clone(),
        )
    });
    MachinesStatus {
        version: MACHINE_STATUS_VERSION,
        observed_at_ms: now,
        machines,
        allowances,
        problems,
    }
}

/// All of these machines. Once most of them answered, the others get only a little longer.
async fn look_at_all(machines: Vec<One<'_, '_>>, limit: Duration) -> Vec<MachineStatus> {
    let count = machines.len();
    let mut waiting: BTreeMap<_, _> = machines.iter().cloned().enumerate().collect();
    let mut looks: Vec<BoxFuture<'_, _>> = Vec::new();
    for (at, one) in machines.into_iter().enumerate() {
        looks.push(Box::pin(async move { (at, look_at(one, limit).await) }));
    }
    let mut looks = stream::iter(looks).buffer_unordered(LOOKS_AT_ONCE);
    let began = Instant::now();
    let mut ends = None;
    let mut found = Vec::new();
    loop {
        let next = match ends {
            None => Ok(looks.next().await),
            Some(ends) => tokio::time::timeout_at(ends, looks.next()).await,
        };
        match next {
            Ok(Some((at, status))) => {
                waiting.remove(&at);
                found.push(status);
            }
            Ok(None) => return found,
            Err(_) => break,
        }
        if ends.is_none() && found.len() * 4 >= count * 3 {
            let ends_at = (began + LEAST_PATIENCE).max(Instant::now() + STRAGGLERS);
            ends = Some(ends_at.into());
        }
    }
    let problem = format!(
        "did not answer within {} seconds",
        began.elapsed().as_secs()
    );
    let late = waiting.into_values();
    found.extend(late.map(|one| told_of(&one, Err(problem.clone()))));
    found
}

/// One machine as it is now, or as it was at the last look when it cannot be reached.
pub async fn look_at(one: One<'_, '_>, limit: Duration) -> MachineStatus {
    let fresh = if one.machine.state == MachineState::Running {
        look::look(one.provider, &one.machine, At::Everything, limit).await
    } else {
        Err(format!("it is {}", status(&one.machine)))
    };
    told_of(&one, fresh)
}

/// A machine with what a look at it came to.
fn told_of(one: &One<'_, '_>, fresh: Result<MachineLook, String>) -> MachineStatus {
    let One {
        provider, machine, ..
    } = one;
    let (look, problem) = match fresh {
        Ok(look) => {
            look::keep(provider, machine, &look);
            (Some(look), None)
        }
        Err(problem) => (look::kept(provider, machine), Some(problem)),
    };
    MachineStatus {
        provider: provider.info.provider_id.clone(),
        profile: record::load(&provider.info.provider_id, machine)
            .and_then(|record| record.profile),
        machine: machine.clone(),
        look,
        problem,
    }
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
        if provider.info.tells_allowance && provider.problem().is_none() {
            asked.push(Box::pin(allowance(provider)));
        }
    }
    join_all(asked).await.into_iter().flatten().collect()
}

/// The agents that are worth a line: the newest of a machine, and all others that do something or
/// need somebody.
fn worth_showing(look: &MachineLook, now: u64) -> Vec<&AgentStatus> {
    let newest = (look.agents.iter())
        .find(|agent| agent.parent_id.is_none())
        .map(|agent| agent.session_id);
    let mut agents: Vec<_> = look
        .agents
        .iter()
        .filter(|agent| {
            newest == Some(agent.session_id)
                || match &agent.state {
                    AgentState::Failed { .. } => {
                        // Whoever began it looks after it.
                        agent.parent_id.is_none()
                            && now.saturating_sub(agent.last_activity_ms) < FAILED_SHOWN
                    }
                    AgentState::NeedsAnswer { .. } => true,
                    state => {
                        agent.parent_id.is_none() && (state.needs_somebody() || state.is_busy())
                    }
                }
        })
        .collect();
    agents.sort_by_key(|agent| (agent.state.urgency(), agent.last_activity_ms));
    agents
}

fn urgency(machine: &MachineStatus, now: u64) -> u8 {
    let agents = (machine.look.as_ref())
        .and_then(|look| {
            worth_showing(look, now)
                .first()
                .map(|agent| agent.state.urgency())
        })
        .unwrap_or_else(|| AgentState::Idle.urgency());
    match machine.machine.state {
        MachineState::Failed => AgentState::Failed { reason: None }.urgency(),
        // One that runs but cannot be reached may need somebody.
        MachineState::Running if machine.problem.is_some() => {
            agents.min(AgentState::Unknown.urgency())
        }
        MachineState::Running => agents,
        _ => AgentState::Idle.urgency() + 1,
    }
}

/// What an agent does, in a word or two.
pub const fn word(state: &AgentState) -> &'static str {
    match state {
        AgentState::NeedsAnswer { .. } => "waits for an answer",
        AgentState::Failed { .. } => "failed",
        AgentState::UsageLimit { .. } => "at a usage limit",
        AgentState::Silent { .. } => "silent",
        AgentState::Working => "working",
        AgentState::Interrupted => "interrupted",
        AgentState::Finished => "finished",
        AgentState::Idle => "idle",
        AgentState::Unknown => "unknown",
    }
}

/// A time span, such as `3m` or `2h05m`.
fn span(milliseconds: u64) -> String {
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
        AgentState::UsageLimit { reason, until_ms } => {
            let ends = until_ms.map(|until| {
                format!(
                    "ends in {}",
                    span(until.saturating_sub(current_unix_timestamp_ms()))
                )
            });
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

/// One line for each agent, those that need somebody first.
fn shown(found: &MachinesStatus) -> String {
    let now = found.observed_at_ms;
    let mut rows = Vec::new();
    for machine in &found.machines {
        rows.extend(rows_of(machine, now));
    }
    rows.sort_by_key(|(urgency, _)| *urgency);
    let rows: Vec<_> = rows.into_iter().map(|(_, cells)| cells).collect();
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
    for ProviderAllowance {
        provider,
        allowance,
    } in &found.allowances
    {
        let _ = writeln!(text, "{provider}: {}", left(allowance, now));
    }
    text
}

fn rows_of(machine: &MachineStatus, now: u64) -> Vec<(u8, Row)> {
    let look = machine.look.as_ref();
    let problems: Vec<_> = look.map_or_default(|look| {
        (look.problems.iter())
            .map(|problem| clipped(problem))
            .collect()
    });
    let least = urgency(machine, now);
    let agents = look.map_or_else(Vec::new, |look| worth_showing(look, now));
    let runs = machine.machine.state == MachineState::Running;
    if agents.is_empty() || !runs {
        let state = match machine.machine.state {
            MachineState::Running if machine.problem.is_some() => "no answer",
            MachineState::Running => "no agent",
            MachineState::Starting => "starting",
            MachineState::Stopping => "stopping",
            MachineState::Stopped => "stopped",
            MachineState::Failed => "failed",
        };
        let what = std::iter::once(branch_of(look, agents.first().copied()))
            .chain(problems)
            .collect();
        return vec![(least, row(machine, now, true, state, "-".to_owned(), what))];
    }
    let mut rows = Vec::new();
    for (at, agent) in agents.into_iter().enumerate() {
        let who = [&agent.harness, &agent.model];
        let who: Vec<_> = (who.into_iter().flatten())
            .map(|part| printable(part))
            .collect();
        let mut what = vec![branch_of(look, Some(agent)), who.join(" "), detail(agent)];
        let is_first = at == 0;
        if is_first {
            what.extend(problems.iter().cloned());
        }
        let (state, urgency) = if machine.problem.is_some() {
            what.insert(0, word(&agent.state).to_owned());
            ("no answer", least)
        } else {
            (word(&agent.state), agent.state.urgency())
        };
        let since = span(now.saturating_sub(agent.last_activity_ms));
        rows.push((urgency, row(machine, now, is_first, state, since, what)));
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

/// Something that happened while waiting.
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
struct Event {
    machine: String,
    provider: String,
    /// What the agent does now. Absent when the machine itself stopped while its agent worked.
    agent: Option<AgentStatus>,
    /// What happened to the machine, when that is what happened.
    problem: Option<String>,
}

impl Event {
    fn told(&self) -> String {
        let Some(agent) = &self.agent else {
            let problem = self.problem.as_deref().unwrap_or("it is gone");
            return format!("{}\t{problem}", self.machine);
        };
        format!(
            "{}\t{}\t{}\t{}",
            self.machine,
            word(&agent.state),
            agent.session_id,
            detail(agent)
        )
    }
}

/// What is known of the agents of one machine from the looks before.
#[derive(Debug, Default)]
struct Seen {
    agents: BTreeMap<SessionId, (AgentState, Option<String>, u64)>,
    /// Whether there was a look at it.
    looked: bool,
    /// The agent that did something last.
    newest: Option<AgentStatus>,
    /// Why the last look failed.
    problem: Option<String>,
    /// How many looks failed in a row.
    unanswered: u32,
}

impl Seen {
    /// Take in a look, and tell which agents somebody waits for: those that need an answer now, and
    /// those that ended a turn since the last look.
    fn take(&mut self, look: &MachineLook) -> Vec<AgentStatus> {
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
            let happened = match &agent.state {
                AgentState::NeedsAnswer { .. } => true,
                // Whoever began it waits for it already.
                _ if agent.parent_id.is_some() => false,
                AgentState::Finished | AgentState::Failed { .. } | AgentState::Interrupted => {
                    match before {
                        Some((state, text, at)) => {
                            // A short turn may have begun and ended between two looks.
                            is_under_way(&state)
                                || at < agent.last_activity_ms && text != agent.last_text
                        }
                        None => self.looked,
                    }
                }
                _ => false,
            };
            if happened {
                events.push(agent.clone());
            }
        }
        self.looked = true;
        self.newest = (look.agents.iter())
            .find(|agent| agent.parent_id.is_none())
            .cloned();
        events.sort_by_key(|agent| agent.state.urgency());
        events
    }

    fn works(&self) -> bool {
        self.agents.values().any(|(state, ..)| is_under_way(state))
    }

    /// Whether something may still happen there.
    fn may_work(&self, state: MachineState) -> bool {
        match state {
            MachineState::Starting => true,
            MachineState::Running => self.works() || self.problem.is_some(),
            _ => self.works(),
        }
    }
}

/// Whether the agent goes on by itself, so that it can be waited for.
const fn is_under_way(state: &AgentState) -> bool {
    state.is_busy() || matches!(state, AgentState::UsageLimit { .. })
}

/// Return when an agent finished, failed or needs an answer, and tell which.
pub async fn wait(providers: &Providers<'_>, options: Wait) -> Result<u8, String> {
    let which = which(&options.names);
    let ends = options.timeout.map(|limit| Instant::now() + limit);
    let waited = wait_for(providers, &which, ends, WAIT_EVERY).await?;
    let (code, events) = match waited {
        Waited::Happened(events) => (0, events),
        Waited::NothingWorks(events) => {
            eprintln!("no agent works there, so there is nothing to wait for");
            (NOTHING_WORKS, events)
        }
        Waited::TimeIsUp => {
            eprintln!("the time is up, and no agent finished, failed or needs an answer");
            (TIME_IS_UP, Vec::new())
        }
    };
    if options.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&events).map_err(|error| error.to_string())?
        );
    } else {
        for event in events {
            println!("{}", event.told());
        }
    }
    Ok(code)
}

/// How waiting ended.
#[derive(Debug, PartialEq)]
enum Waited {
    Happened(Vec<Event>),
    /// With the newest agent of each machine as it is.
    NothingWorks(Vec<Event>),
    TimeIsUp,
}

/// Look at the machines that were there at the beginning until something happens on one.
async fn wait_for(
    providers: &Providers<'_>,
    which: &Which,
    ends: Option<Instant>,
    every: Duration,
) -> Result<Waited, String> {
    let chosen = choose(providers, which).await.found()?;
    for problem in &chosen.problems {
        eprintln!("{problem}");
    }
    if chosen.machines.is_empty() {
        return Err("there is no machine to wait for".to_owned());
    }
    let mut waiting: Vec<_> = (chosen.machines.into_iter())
        .map(|one| (one, Seen::default()))
        .collect();
    let mut told = BTreeSet::new();
    loop {
        let left = ends.map(|ends| ends.saturating_duration_since(Instant::now()));
        // Whoever set a short time still gets one look.
        let limit = left.map_or(look::LIMIT, |left| {
            left.clamp(Duration::from_secs(5), look::LIMIT)
        });
        let mut looks: Vec<BoxFuture<'_, _>> = Vec::new();
        for (one, seen) in waiting {
            looks.push(Box::pin(look_again(one, seen, limit)));
        }
        let looks = at_once(LOOKS_AT_ONCE, looks).await;
        let (mut events, mut newest) = (Vec::new(), Vec::new());
        let mut still = Vec::new();
        for (one, seen, happened) in looks {
            events.extend(happened);
            newest.extend(
                seen.newest
                    .clone()
                    .map(|agent| event_on(&one, Some(agent), None)),
            );
            tell_once(&mut told, &one, &seen);
            still.push((one, seen));
        }
        waiting = still;
        events.sort_by_key(|event: &Event| {
            (event.agent.as_ref()).map_or(0, |agent| agent.state.urgency())
        });
        if !events.is_empty() {
            return Ok(Waited::Happened(events));
        }
        if !(waiting.iter()).any(|(one, seen)| seen.may_work(one.machine.state)) {
            return Ok(Waited::NothingWorks(newest));
        }
        let left = ends.map(|ends| ends.saturating_duration_since(Instant::now()));
        if left.is_some_and(|left| left.is_zero()) {
            return Ok(Waited::TimeIsUp);
        }
        tokio::time::sleep(left.map_or(every, |left| every.min(left))).await;
    }
}

fn event_on(one: &One<'_, '_>, agent: Option<AgentStatus>, problem: Option<String>) -> Event {
    Event {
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
) -> (One<'b, 'a>, Seen, Vec<Event>) {
    if one.machine.state == MachineState::Running {
        match look::look(one.provider, &one.machine, At::Agents, limit).await {
            Ok(look) => {
                seen.unanswered = 0;
                seen.problem = None;
                let agents = seen.take(&look);
                let events = agents
                    .into_iter()
                    .map(|agent| event_on(&one, Some(agent), None));
                let events = events.collect();
                return (one, seen, events);
            }
            Err(problem) => seen.problem = Some(problem),
        }
    }
    seen.unanswered += 1;
    // Services count requests.
    if seen.unanswered % LOOKS_PER_QUESTION != 1 {
        return (one, seen, Vec::new());
    }
    let now = one.provider.look_up(&one.machine.id).await;
    let state = match now {
        Ok(Some(machine)) => {
            one.machine = machine;
            status(&one.machine)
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
    let events = if ended && seen.works() {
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
            AgentState::Silent { .. } | AgentState::UsageLimit { .. }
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

//! Starts that wait for a place, and those that no command works on any more: what the background
//! does with them, and the commands that the user has for them.
use super::{
    By, Create, Made, Outcome, Queue, QueueOptions, SetUp, Settings, Untaken, WAITS, Wares, equip,
    note_end, now, packed, printable, printable_lines, queue_start, start_task, start_with, unpack,
    wait, wanted_layers,
};
use crate::{
    carry::{self, keep_work},
    config::AgentConfig,
    layers,
    placement::{
        self,
        limits::Later,
        starts::{
            CANCELLED, Held, Ledger, MOST_CUTS, MOST_TRIES, Order, Start, Starts, State, Waits,
            free_name,
        },
        told,
    },
    providers::{Provider, Providers},
    record,
    work::local_time,
};
use bcode_client::BcodeClient;
use bcode_machine_models::{
    MACHINES_QUEUE_VERSION, Machine, MachinesQueue, QueuedFor, QueuedReason, QueuedStart,
    QueuedState,
};
use futures_util::{
    future::BoxFuture,
    stream::{FuturesUnordered, StreamExt as _},
};
use std::{collections::BTreeSet, fmt::Write as _, time::Duration};
use tokio::sync::oneshot;

/// What nobody may be surprised by.
const ONLY_WHILE: &str =
    "While this computer is off, or after it started and before Bcode was used, nothing begins.";

/// See to all starts that no command works on: finish those whose machine is there, and begin those
/// that waited, where that is possible now.
///
/// They are decided about one after the other, in their order, and then made all at once.
pub(super) async fn look(client: &BcodeClient, providers: &Providers<'_>, settings: &Settings) {
    let starts = Starts::here();
    starts.end_waiting(settings.placement.waits_for(), now());
    let mut running: FuturesUnordered<BoxFuture<'_, ()>> = FuturesUnordered::new();
    for held in starts.left_behind(now()) {
        running.push(Box::pin(finish(client, providers, settings, held)));
    }
    if let Some(deciding) = starts.deciding() {
        let due = starts.due(now());
        let waits = due.iter().filter_map(|held| held.start.waits.as_ref());
        ask_anew(settings, waits);
        for held in due {
            let (tell, mut decided) = oneshot::channel();
            running.push(Box::pin(begin(client, providers, settings, held, tell)));
            loop {
                tokio::select! {
                    // It ended without a place when nobody tells it any more.
                    _ = &mut decided => break,
                    Some(()) = running.next() => {}
                }
            }
        }
        drop(deciding);
    }
    while running.next().await.is_some() {}
}

/// What services told of their places before is not good enough for those that wait for one.
fn ask_anew<'w>(settings: &Settings, waits: impl Iterator<Item = &'w Waits>) {
    let at = waits.flat_map(|waits| &waits.at);
    let targets = &settings.placement.targets;
    let providers: BTreeSet<_> = at
        .filter(|one| one.later == Later::Place)
        .map(|one| {
            let target = targets.get(&one.target);
            target.map_or(&*one.target, |target| &*target.provider)
        })
        .collect();
    for provider in providers {
        told::forget_room(provider);
    }
}

/// Begin one that waited, if there is a place for it by now.
async fn begin(
    client: &BcodeClient,
    providers: &Providers<'_>,
    settings: &Settings,
    held: Held,
    decided: oneshot::Sender<()>,
) {
    let name = held.start.name.clone();
    let wanted = held.start.wanted.clone().unwrap_or_default();
    let asked = Create::clone(&wanted);
    let mut held = Some(held);
    let begun = start_with(client, providers, settings, asked, &mut held, Some(decided));
    match Box::pin(begun).await {
        Ok(Outcome::Waits) => {}
        Ok(Outcome::Made(mut made)) => {
            if let Err(failure) = hand_over(client, settings, &mut made, &wanted).await {
                eprintln!("{name}: {}", printable_lines(&failure.text));
                if let Some(held) = made.held {
                    note(held, &name, failure);
                }
            }
        }
        Err(error) => {
            eprintln!("{name}: {}", printable_lines(&error));
            if let Some(held) = held {
                note(held, &name, error.into());
            }
        }
    }
}

/// Note why a start failed in the background, so that it goes on from where it is.
fn note(mut held: Held, name: &str, failure: Untaken) {
    let has_machine = held.start.machine.is_some();
    let noted = match held.start.state {
        // What became of it is found out elsewhere, or it is tried once more.
        State::Asked | State::Done | State::Cancelled => Ok(()),
        _ if !failure.is_certain => {
            // The user is told, and nobody sends it again.
            held.start.note = Some(failure.text);
            held.finish()
        }
        State::Made | State::Giving if has_machine => {
            held.start.note = Some(failure.text);
            if failure.is_cut_off {
                held.start.cuts += 1;
            } else {
                held.start.cuts = 0;
                held.start.tries += 1;
            }
            if held.start.cuts >= MOST_CUTS {
                held.start.tries = MOST_TRIES;
                let note = held.start.note.get_or_insert_default();
                *note += "\nIt was cut off four times in a row, by a stop of the machine, the end of \
                          the connection or something that killed all of it, which a lack of memory \
                          can do. It is not tried again by itself.";
            }
            held.start.tried = now();
            held.turn(State::Made)
        }
        // Nothing was made for it, so that it waits on.
        _ => {
            name.clone_into(&mut held.start.name);
            let waits = held.start.waits.get_or_insert_default();
            let problem = Some(failure.text);
            waits.go_on(Vec::new(), problem, told::settings_changed(), now());
            held.wait_again()
        }
    };
    if let Err(error) = noted {
        eprintln!("{name}: {error}");
    }
}

async fn finish(client: &BcodeClient, providers: &Providers<'_>, settings: &Settings, held: Held) {
    let name = held.start.name.clone();
    if let Err(error) = go_on(client, providers, settings, held).await {
        eprintln!("{name}: {}", printable_lines(&error));
    }
}

/// Go on with one whose machine is there, and note why it fails.
async fn go_on(
    client: &BcodeClient,
    providers: &Providers<'_>,
    settings: &Settings,
    held: Held,
) -> Result<(), String> {
    let name = held.start.name.clone();
    let mut held = Some(held);
    let done = Box::pin(finish_one(client, providers, settings, &mut held)).await;
    let Err(failure) = done else {
        return Ok(());
    };
    let text = failure.text.clone();
    if let Some(held) = held {
        note(held, &name, failure);
    }
    Err(text)
}

/// Set a machine up that was made for a command that ended, and give its task to an agent. All but
/// the last can be repeated. What fails leaves the start in `slot`.
async fn finish_one(
    client: &BcodeClient,
    providers: &Providers<'_>,
    settings: &Settings,
    slot: &mut Option<Held>,
) -> Result<(), Untaken> {
    let nobody = || "nobody knows what it was made for".to_owned();
    let held = slot.as_mut().ok_or_else(nobody)?;
    let wanted = held.start.wanted.clone().ok_or_else(nobody)?;
    let provider = providers.named(&held.start.commitment.provider).await?;
    let id = held.start.machine.clone().unwrap_or_default();
    let Some(machine) = provider.look_up(&id).await? else {
        Starts::here().is_gone(&provider.info.provider_id, &id, now())?;
        held.start.note = Some("its machine was gone before it was ready".to_owned());
        return Ok(held.finish()?);
    };
    let machine = wait(provider, machine).await?;
    note_end(&Starts::here(), &provider.info.provider_id, &machine);
    let set_up = held.start.set_up.clone().unwrap_or_default();
    Box::pin(set_up_again(
        client, settings, provider, &machine, &wanted, set_up,
    ))
    .await?;
    let claim = record::claim(&provider.info.provider_id, &machine.id);
    let mut made = Made {
        provider,
        machine,
        claim,
        is_again: false,
        keeps: false,
        held: slot.take(),
    };
    let done = hand_over(client, settings, &mut made, &wanted).await;
    *slot = made.held;
    done
}

/// Do what is left once a machine is ready: bring the project, and give the task to an agent.
async fn hand_over(
    client: &BcodeClient,
    settings: &Settings,
    made: &mut Made<'_, '_>,
    wanted: &Create,
) -> Result<(), Untaken> {
    let chosen = wanted.fresh.agent.clone();
    let cancelled = made.held.as_ref().is_some_and(Held::is_cancelled);
    let agent = match &wanted.here {
        Some(here) if !cancelled => made.bring(client, settings, here, chosen).await?,
        _ => {
            made.keep(client, settings).await;
            AgentConfig::default()
        }
    };
    let (provider, is_again) = (made.provider, made.is_again);
    let name = made.machine.name.clone();
    let Some(held) = &mut made.held else {
        return Ok(());
    };
    // That may have been another machine than the one that was to be made.
    if is_again {
        held.start.name.clone_from(&name);
    }
    let Some(task) = &wanted.task else {
        if held.start.moves.is_some() {
            // Whoever sees to the old one goes on from here.
            held.start.note = None;
            return Ok(held.finish()?);
        }
        held.start.note = Some("it is ready, though its command had ended".to_owned());
        return Ok(held.finish()?);
    };
    if let Err(error) = held.gives() {
        // Only the user has a machine deleted, and not a file that cannot be written.
        if held.is_cancelled() {
            held.clear_up(Some(provider)).await?;
        }
        return Err(error.into());
    }
    let file = wanted.task_file.as_deref();
    start_task(settings, provider, &made.machine, agent, task, file).await?;
    held.start.note = Some(format!(
        "its agent has the task. Look at it with `bcode machine open {name}`"
    ));
    Ok(held.finish()?)
}

/// Do the setup as the command would have, from its beginning.
async fn set_up_again(
    client: &BcodeClient,
    settings: &Settings,
    provider: &Provider<'_>,
    machine: &Machine,
    wanted: &Create,
    set_up: SetUp,
) -> Result<(), Untaken> {
    let Some(record) = set_up.record else {
        return Ok(());
    };
    let profile = record.profile.clone();
    let with = wanted.fresh.with.clone();
    let (names, layers) = wanted_layers(settings, profile.as_deref(), with)?;
    // A credential that is missing shows before anything changes.
    let wares = Wares::read_new(settings, provider, record, None, set_up.is_elsewhere).await?;
    let has_begun = || layers::have_begun(provider, machine, &layers);
    if set_up.unpacks
        && !has_begun().await.map_err(Untaken::cut_off)?
        && let Some(packs) = packed(client, settings, &layers).await
    {
        unpack(&packs, provider, machine).await;
    }
    let next = queue_start(&machine.name);
    equip(provider, machine, wares, &layers, &names, &next).await?;
    keep_work(client, settings, provider, machine).await;
    Ok(())
}

/// Let those that wait and may be possible now go first, for a moment.
pub(super) async fn let_others_begin(settings: &Settings, order: &Order) {
    const POLL: Duration = Duration::from_millis(300);
    let starts = Starts::here();
    starts.end_waiting(settings.placement.waits_for(), now());
    let is_due = || starts.is_due_before(order, now());
    if !is_due() || !carry::look_now() {
        return;
    }
    for _ in 0..100 {
        tokio::time::sleep(POLL).await;
        if !is_due() {
            return;
        }
    }
}

/// Wait in the terminal until it may be possible for this start. ctrl+c ends the process, and with
/// that gives its place up.
///
/// # Errors
/// When somebody gave it up, or it waited for too long.
pub(super) async fn wait_for_turn(settings: &Settings, held: &mut Held) -> Result<(), String> {
    const POLL: Duration = Duration::from_secs(if cfg!(test) { 0 } else { 2 });
    let starts = Starts::here();
    // One that comes before and never gets its turn does not hold this one up for ever.
    let mut others = 0;
    loop {
        tokio::time::sleep(POLL.max(Duration::from_millis(20))).await;
        // The user may have moved it.
        let ledger = starts.read();
        let Some(own) = ledger.starts.iter().find(|it| it.id == held.start.id) else {
            return Err(CANCELLED.to_owned());
        };
        if own.cancels {
            held.clear_up(None).await?;
            return Err(format!("{}: {CANCELLED}", held.start.name));
        }
        let now = now();
        if own.waits_since() > now {
            // The clock was set back since.
            held.start.waits.get_or_insert_default().from = now;
            held.save()?;
        } else if (own.waits_since()).saturating_add(settings.placement.waits_for()) <= now {
            held.clear_up(None).await?;
            return Err(format!(
                "{}: it waited for {} hours, which is the most (`wait_hours`), and is given up",
                held.start.name,
                settings.placement.waits_for().div_ceil(3600)
            ));
        }
        if !ledger.due(now).iter().any(|start| start.id == own.id) {
            continue;
        }
        if others < 30 && starts.is_due_before(&own.order(), now) {
            others += 1;
            continue;
        }
        held.start.waits.clone_from(&own.waits);
        ask_anew(settings, own.waits.iter());
        return Ok(());
    }
}

const fn milliseconds(seconds: u64) -> u64 {
    seconds.saturating_mul(1000)
}

/// What waits and what is not done, as programs get it.
pub(super) fn view(ledger: &Ledger, now: u64) -> MachinesQueue {
    let others = ledger.starts.iter().filter(|start| match start.state {
        State::Chosen | State::Giving => true,
        State::Asked => start.may_exist(now),
        State::Made => start.wanted.is_some() && !start.is_deleted(),
        State::Waiting => start.is_over(),
        State::Done | State::Refused | State::Cancelled => false,
    });
    let starts = ledger.queue().into_iter().chain(others);
    MachinesQueue {
        version: MACHINES_QUEUE_VERSION,
        observed_at_ms: milliseconds(now),
        starts: starts.map(|start| one(ledger, start, now)).collect(),
    }
}

fn one(ledger: &Ledger, start: &Start, now: u64) -> QueuedStart {
    let unknown = Waits::default();
    let waits = start.waits.as_ref().unwrap_or(&unknown);
    let is_waiting = start.state == State::Waiting && !start.is_over();
    let mut expected: Option<(u64, Option<String>)> = None;
    let at = waits.at.iter().filter(|_| is_waiting);
    let waits_for = at.map(|one| {
        let (kind, until) = match one.later {
            Later::Place => (QueuedFor::Place, None),
            Later::Period { until } => (QueuedFor::Period, Some(until)),
            Later::Plan { until } => (QueuedFor::Plan, Some(until)),
        };
        let passes = until.map(|until| (until, None));
        let passes = passes.or_else(|| next_to_end(ledger, &one.target, now));
        if let Some(passes) = passes
            && expected.as_ref().is_none_or(|(at, _)| passes.0 < *at)
        {
            expected = Some(passes);
        }
        QueuedReason {
            target: one.target.clone(),
            why: one.why.clone(),
            waits_for: kind,
            until_ms: until.map(milliseconds),
        }
    });
    let waits_for = waits_for.collect();
    let state = match start.state {
        State::Waiting if start.is_over() => QueuedState::Expired,
        State::Waiting => QueuedState::Waiting,
        State::Made if start.tries >= MOST_TRIES => QueuedState::NeedsUser,
        State::Asked if start.unclear.is_some() => QueuedState::Unclear,
        _ => QueuedState::Starting,
    };
    let task = start
        .wanted
        .as_ref()
        .and_then(|wanted| wanted.task.as_ref());
    let task = task.and_then(|task| task.lines().find(|line| !line.trim().is_empty()));
    let (expected_at, expected_after) = expected.unzip();
    QueuedStart {
        id: start.id.clone(),
        name: start.name.clone(),
        state,
        since_ms: milliseconds(start.at),
        urgent: waits.urgent,
        moves_on_from: start.moves.as_ref().map(|moves| moves.name.clone()),
        attended: is_waiting && waits.is_attended,
        repository: start.repository.clone(),
        task: task.map(|line| line.trim().chars().take(80).collect()),
        waits_for,
        expected_at_ms: expected_at.map(milliseconds),
        expected_after: expected_after.flatten(),
        problem: match state {
            QueuedState::Waiting => waits.problem.clone(),
            QueuedState::Unclear => Some(what_then(start)),
            QueuedState::Expired => Some(start.told_over()),
            QueuedState::Starting | QueuedState::NeedsUser => start.note.clone(),
        },
    }
}

/// Why nobody knows whether a machine was made, and what happens then.
pub(super) fn what_then(start: &Start) -> String {
    let (name, on) = (&start.name, &start.commitment.provider);
    let why = start.unclear.as_deref().unwrap_or_default();
    let then = if start.tries_again() {
        format!(
            "It is tried once more when {on} lists no machine of this name, ten minutes after it \
             was asked at the earliest."
        )
    } else if start.may_try_again() {
        format!(
            "It is not tried again by itself. `bcode machine queue start {name}` does that, and \
             `bcode machine queue cancel {name}` gives it up."
        )
    } else {
        "Nothing is left to do for it.".to_owned()
    };
    format!(
        "{why}\n{then}\nLimits count it until `bcode machine queue release {name}`. Look for it with \
         `bcode machine list`."
    )
}

/// The machine of this computer at this target that ends first, with when it does.
fn next_to_end(ledger: &Ledger, target: &str, now: u64) -> Option<(u64, Option<String>)> {
    let is_there = |start: &&Start| {
        let of = &start.commitment;
        start.may_exist(now)
            && of.is_awake(now)
            && (of.target.as_deref() == Some(target) || of.provider == target)
    };
    let there = ledger.starts.iter().filter(is_there);
    let first = there.min_by_key(|start| start.commitment.ends())?;
    Some((first.commitment.ends(), Some(first.name.clone())))
}

/// What a queue looks like for people. One that is only being started is told where `all` are.
pub(super) fn shown(queue: &MachinesQueue, all: bool) -> String {
    let mut text = String::new();
    let mut waiting = 0;
    for start in &queue.starts {
        let name = printable(&start.name);
        let _ = match start.state {
            QueuedState::Waiting => {
                waiting += 1;
                let since = local_time(start.since_ms / 1000);
                let mut more = String::new();
                if let Some(before) = &start.moves_on_from {
                    let _ = write!(more, ", for the work of {}", printable(before));
                }
                if start.urgent {
                    more.push_str(", urgent");
                }
                if start.attended {
                    more.push_str(", for a command in a terminal");
                }
                writeln!(text, "{waiting}. {name}\twaits since {since}{more}")
            }
            QueuedState::Starting if all => match &start.moves_on_from {
                Some(before) => {
                    let before = printable(before);
                    writeln!(text, "{name}\tis being started for the work of {before}")
                }
                None => writeln!(text, "{name}\tis being started"),
            },
            QueuedState::Starting => continue,
            QueuedState::NeedsUser => writeln!(
                text,
                "{name}\tis there, but not ready: go on with `bcode machine queue start {name}`"
            ),
            QueuedState::Expired => {
                let since = local_time(start.since_ms / 1000);
                writeln!(
                    text,
                    "{name}\twanted since {since}, and does not begin any more"
                )
            }
            QueuedState::Unclear => {
                let of = start.moves_on_from.as_ref().map_or_else(String::new, |of| {
                    format!(", for the work of {}", printable(of))
                });
                writeln!(text, "{name}\tmay have been made{of}: nobody knows")
            }
        };
        if let Some(task) = start.task.as_ref().filter(|_| all) {
            let _ = writeln!(text, "   “{}”", printable(task));
        }
        for one in &start.waits_for {
            let until = one.until_ms.map_or_else(String::new, |until| {
                format!(", until {}", local_time(until / 1000))
            });
            let why = printable(&one.why);
            let _ = writeln!(text, "   {}: {why}{until}", printable(&one.target));
        }
        if let Some(at) = start
            .expected_at_ms
            .filter(|_| start.waits_for.len() > 1 || start.expected_after.is_some())
        {
            let after = start.expected_after.as_ref();
            let after = after.map_or_else(String::new, |machine| {
                format!(", when {} ends", printable(machine))
            });
            let at = local_time(at / 1000);
            let _ = writeln!(text, "   expected by {at}{after}, or earlier");
        }
        if let Some(problem) = &start.problem {
            let problem = printable_lines(problem).replace('\n', "\n   ");
            let _ = writeln!(text, "   {problem}");
            if start.state == QueuedState::Waiting {
                let _ = writeln!(
                    text,
                    "   `bcode machine queue start {name}` tries it in your terminal"
                );
            }
        }
    }
    if waiting > 0 {
        let _ = writeln!(text, "{ONLY_WHILE}");
    }
    text
}

/// What the user reads when a start has to wait.
pub(super) fn told(start: &Start) -> String {
    let ledger = Starts::here().read();
    let place = ledger.queue().iter().position(|it| it.id == start.id);
    let place = match place.unwrap_or_default() {
        0 => "the first".to_owned(),
        at => format!("number {}", at + 1),
    };
    let mut text = String::new();
    let waits = start.waits.iter().flat_map(|waits| &waits.at);
    for one in waits {
        let _ = writeln!(text, "{}: {}", one.target, one.why);
    }
    let name = &start.name;
    let is_attended = (start.waits.as_ref()).is_some_and(|waits| waits.is_attended);
    let then = if is_attended {
        "It begins here once there is a place, and ctrl+c gives that up.".to_owned()
    } else {
        format!(
            "It begins by itself. {ONLY_WHILE} See `bcode machine queue`, or give it up with `bcode \
             machine queue cancel {name}`."
        )
    };
    let _ = write!(text, "{name} waits, {place} in the queue. {then}");
    text
}

/// The commands for starts. Returns the exit status.
pub(super) async fn run(
    client: &BcodeClient,
    providers: &Providers<'_>,
    settings: &Settings,
    options: QueueOptions,
) -> Result<u8, String> {
    let starts = Starts::here();
    let is_agent = placement::is_agent();
    match options.command {
        None => {
            // What commands left behind that ended is no longer in it.
            starts.settle(providers, false).await;
            starts.end_waiting(settings.placement.waits_for(), now());
            let queue = view(&starts.read(), now());
            if options.json {
                let text = serde_json::to_string_pretty(&queue);
                println!("{}", text.map_err(|error| error.to_string())?);
            } else if queue.starts.is_empty() {
                println!("Nothing waits.");
            } else {
                print!("{}", shown(&queue, true));
            }
        }
        Some(Queue::Move { .. }) if is_agent => {
            return Err("only you can move a start to the front, and not an agent".to_owned());
        }
        Some(Queue::Move { name, .. }) => {
            starts.move_first(&name, now())?;
            println!("{name}: it is the first in the queue");
        }
        Some(Queue::Start { name }) => {
            if let Some(held) = starts.waiting(&name) {
                return Box::pin(start_now(client, providers, settings, held)).await;
            }
            if let Some(held) = starts.unclear_one(&name) {
                let held = once_more(providers, held).await?;
                return Box::pin(start_now(client, providers, settings, held)).await;
            }
            let mut held = starts.left(&name).ok_or_else(|| {
                format!("nothing called {name} waits, unless a command works on it just now")
            })?;
            // Whoever is here sees what goes wrong.
            held.start.tries = MOST_TRIES;
            let name = held.start.name.clone();
            Box::pin(go_on(client, providers, settings, held)).await?;
            // That is told already.
            starts.notes();
            println!("{name}");
        }
        Some(Queue::Cancel { name }) => {
            starts.cancel(&name)?;
            starts.settle(providers, false).await;
            println!("{name}: cancelled");
            if starts.unclear(now()).iter().any(|start| start.name == name) {
                println!(
                    "Nobody knows whether its machine was made: look for it with `bcode machine \
                     list`. Limits count it until `bcode machine queue release {name}`."
                );
            }
        }
        // It needs no provider first.
        Some(Queue::Release { .. }) => {}
    }
    Ok(0)
}

/// The start that tries again what is unclear, once it is certain that no other machine has its name.
async fn once_more(providers: &Providers<'_>, mut held: Held) -> Result<Held, String> {
    free_name(providers, &mut held).await?;
    if !held.start.name_is_free {
        return Err(format!("{}: {}", held.start.name, what_then(&held.start)));
    }
    let id = held.try_again()?;
    drop(held);
    let new = Starts::here().waiting(&id);
    new.ok_or_else(|| "it begins in the background just now".to_owned())
}

/// Begin one that waits now, also past a limit unless an agent says so. Returns the exit status.
async fn start_now(
    client: &BcodeClient,
    providers: &Providers<'_>,
    settings: &Settings,
    mut held: Held,
) -> Result<u8, String> {
    // It may wait for as long again.
    let waits = held.start.waits.get_or_insert_default();
    (waits.from, waits.over) = (now(), None);
    held.start.note = None;
    let wanted = held.start.wanted.clone().unwrap_or_default();
    let name = held.start.name.clone();
    let asked = Create {
        by: By {
            is_agent: wanted.by.is_agent || placement::is_agent(),
            insists: true,
            never_waits: false,
        },
        // It goes on waiting in the background.
        wait: false,
        ..Create::clone(&wanted)
    };
    let mut held = Some(held);
    let begun = start_with(client, providers, settings, asked, &mut held, None);
    let failure = match Box::pin(begun).await {
        Ok(Outcome::Waits) => {
            if let Some(held) = &held {
                eprintln!("{}", printable_lines(&told(&held.start)));
            }
            return Ok(WAITS);
        }
        Ok(Outcome::Made(mut made)) => {
            let done = hand_over(client, settings, &mut made, &wanted).await;
            held = made.held;
            match done {
                Ok(()) => {
                    // That is told already.
                    if let Some(mut held) = held {
                        held.start.note = None;
                        held.save()?;
                    }
                    println!("{}", made.machine.name);
                    return Ok(0);
                }
                Err(failure) => failure,
            }
        }
        Err(error) => error.into(),
    };
    let text = failure.text.clone();
    if let Some(held) = held {
        note(held, &name, failure);
    }
    Err(text)
}

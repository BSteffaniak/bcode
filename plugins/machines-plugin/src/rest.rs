//! Machines on which nothing happens, which are off meanwhile.
//!
//! While every agent there waits for a usage limit, that is until the limit is reset: then the
//! machine starts again. One that keeps nothing when it is off saves its work, which moves on to a
//! new machine after the reset. A machine that nobody has used for a while (see `idle`) is off until
//! somebody does.
//!
//! The process that moves work on (see `carry`) looks at each machine now and then. What the
//! sessions wait for is known to the Bcode there, which also goes on with them.
use crate::{
    cli::{settings_of, start_again, stopped, wait},
    config::{MachinesConfig, Settings},
    idle::{self, Idle},
    next,
    placement::{
        going::{self, For, Moment},
        starts::Starts,
    },
    providers::{Provider, Providers},
    record::{self, Known, Locked, Record},
    sizing::{self, Sizer, Sizing},
    work::{self, InUse, Limited, LookedOver, USUAL_LIFE},
};
use bcode_client::BcodeClient;
use bcode_machine_models::{Ability, Machine, MachineState};
use futures_util::future::BoxFuture;
use serde::{Deserialize, Serialize};
use std::{
    fs::{File, OpenOptions, TryLockError},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

/// Seconds between two looks at a machine that runs.
pub const LOOK: u64 = 5 * 60;
/// The least time to stop a machine for, in seconds. It takes a while to stop and start one.
const WORTH_IT: u64 = 10 * 60;
/// Seconds after the reset in which a machine still starts by itself, as for work that moves on.
const LATE: u64 = 24 * 60 * 60;
/// How long something may take to stop using a machine.
const MOMENT: Duration = Duration::from_millis(200);
/// How often something that is about to use a machine looks whether it may.
const AGAIN: Duration = Duration::from_millis(50);
/// What takes no longer than this is not told.
const SOON: Duration = Duration::from_secs(1);
/// Seconds for which a machine that nobody uses is watched once more before it stops.
const PAUSE: u64 = if cfg!(test) { 0 } else { 5 };

/// A machine that is off until a usage limit is reset.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default)]
pub struct Resting {
    /// UNIX-seconds time at which the first session goes on.
    pub until: u64,
    /// What waits there.
    pub sessions: Vec<Limited>,
    /// The provider did not confirm that it stops.
    pub unconfirmed: bool,
}

/// When the first session goes on, if sessions wait for a usage limit and nothing else happens.
/// Nobody may be looking at one either.
fn waits_until(in_use: &InUse) -> Option<u64> {
    if !in_use.working.is_empty() || in_use.shown.is_some() {
        return None;
    }
    let first = in_use.limited.iter().map(|limited| limited.until).min()?;
    // Sooner than any other, so nobody can tell how long.
    (first != 0).then_some(first)
}

/// How long this work can wait elsewhere, if all of it waits for a limit that is not reset yet.
pub fn until_reset(in_use: &InUse, now: u64) -> Option<Resting> {
    let until = waits_until(in_use).filter(|until| now < *until)?;
    Some(Resting {
        until,
        sessions: in_use.limited.clone(),
        unconfirmed: false,
    })
}

/// The rest a machine with these sessions may take now.
fn rest_of(in_use: &InUse, now: u64) -> Option<Resting> {
    until_reset(in_use, now).filter(|resting| now + WORTH_IT <= resting.until)
}

/// Whether its size is being changed, and not only once it starts. Work that moves on for that is seen to
/// where work moves on, and its machine is one like any other until then.
fn grows_now(record: &Record) -> bool {
    let is_begun = record.sizing.moves().is_some() && record.work.is_some();
    (record.sizing.doing.as_ref()).is_some_and(|doing| !doing.is_off) && !is_begun
}

/// Whether the process that waits has to look at this machine. Work that moves on is not for this.
pub fn is_watched(record: &Record, now: u64) -> bool {
    if record.moving.is_some() || record.left.is_some() || record.plugin.is_none() {
        return false;
    }
    if grows_now(record) || record.tells.is_some() {
        return true;
    }
    let end = (record.resting.as_ref()).map(|resting| resting.until + LATE);
    end.or(record.may_rest_until).is_some_and(|end| now < end)
}

/// When to look at it next, after it was looked at at `last`.
pub fn due(record: &Record, last: Option<u64>) -> u64 {
    let pause = if grows_now(record) || record.tells.is_some() {
        sizing::AGAIN
    } else {
        LOOK
    };
    let next = last.map_or(0, |last| last + pause);
    match &record.resting {
        Some(resting) if resting.unconfirmed => resting.until.min(next),
        Some(resting) => resting.until,
        None => next,
    }
}

fn ends(machine: &Machine, now: u64) -> u64 {
    machine.stops_at.unwrap_or(now + USUAL_LIFE)
}

/// Whether a machine may rest, as the user has it now.
fn rests(provider: &Provider<'_>, record: &Record, config: &MachinesConfig) -> bool {
    if provider.info.existing {
        false
    } else if provider.info.disposable {
        // Its work has to go on elsewhere by itself.
        config.delete_for_limits == Some(true) && record.moves_on
    } else {
        config.stop_for_limits != Some(false)
    }
}

/// Seconds without use after which a machine stops, as the user has it now. Nothing when it does not.
fn unused_limit(provider: &Provider<'_>, record: &Record, config: &MachinesConfig) -> Option<u64> {
    // One that keeps nothing would lose what is only there.
    let keeps_nothing = provider.info.disposable;
    // One that sleeps by itself does so sooner.
    if provider.info.existing || keeps_nothing || provider.lets_sleep() || record.stays_on {
        return None;
    }
    let minutes = config.idle_minutes.unwrap_or(idle::USUAL_MINUTES);
    (minutes != 0).then(|| minutes.saturating_mul(60))
}

/// Seconds for which a command that runs there counts as use, if not for as long as it runs.
fn command_limit(config: &MachinesConfig) -> Option<u64> {
    let minutes = config.command_minutes.filter(|minutes| *minutes != 0)?;
    Some(minutes.saturating_mul(60))
}

/// Which commands keep a machine from being stopped for want of use, and for how long, if any do.
pub fn kept_on(provider: &Provider<'_>, machine: &Machine, commands: &[u64]) -> Option<String> {
    let longest = commands.iter().max()?;
    let (record, config) = settings_of(&Settings::load().ok()?, provider, machine).ok()?;
    unused_limit(provider, &record?, &config).filter(|_| is_harmless(provider))?;
    kept_by(commands, *longest, command_limit(&config))
}

fn kept_by(commands: &[u64], longest: u64, limit: Option<u64>) -> Option<String> {
    let span = |seconds: u64| crate::overview::span(seconds.saturating_mul(1000));
    let until = match limit {
        None => "until its hours are over".to_owned(),
        Some(limit) => {
            let left = commands
                .iter()
                .map(|ran| limit.saturating_sub(*ran))
                .max()?;
            (left > 0).then(|| format!("for {} more at most", span(left)))?
        }
    };
    let ran = span(longest);
    Some(match commands.len() {
        1 => format!("a command that has run for {ran} keeps it on {until}"),
        count => format!("{count} commands, the first for {ran}, keep it on {until}"),
    })
}

/// Whether nothing is lost when a machine is off and on again without anybody being asked.
fn is_harmless(provider: &Provider<'_>) -> bool {
    let harmless =
        |ability| provider.able(ability, None).is_ok() && provider.loses(ability).is_none();
    provider.info.disposable || harmless(Ability::Stop) && harmless(Ability::Start)
}

/// Remember whether a machine that was just started, or got more time, is looked at: to stop when nothing
/// happens there, or to have more memory or disk when it lacks that. Returns whether it is.
pub fn note(
    settings: &Settings,
    provider: &Provider<'_>,
    machine: &Machine,
    now: u64,
) -> Result<bool, String> {
    let (record, config) = settings_of(settings, provider, machine)?;
    let Some(mut record) = record else {
        return Ok(false);
    };
    let rests =
        rests(provider, &record, &config) || unused_limit(provider, &record, &config).is_some();
    let rests = rests || sizing::is_wanted(provider, &config);
    record.may_rest_until = rests.then(|| ends(machine, now));
    record.resting = None;
    record.unused_since = None;
    record::save(provider, machine, &record)?;
    Idle::forget(&provider.info.provider_id, &machine.id);
    Ok(rests)
}

/// The user stopped the machine, so it stays off.
pub fn stays_off(provider: &Provider<'_>, machine: &Machine) -> Result<(), String> {
    let Some(mut record) = record::load(&provider.info.provider_id, machine) else {
        return Ok(());
    };
    if record.resting.is_none()
        && record.may_rest_until.is_none()
        && record.unused_since.is_none()
        && *record.sizing == Sizing::default()
    {
        return Ok(());
    }
    sizing::is_over(&provider.info.provider_id, &machine.id, &mut record);
    record.resting = None;
    record.unused_since = None;
    record.may_rest_until = None;
    record::save(provider, machine, &record)
}

/// Note whether the user wants a machine to stay on without being used, if they said so.
pub fn stay_on(
    provider: &Provider<'_>,
    machine: &Machine,
    stays_on: Option<bool>,
) -> Result<(), String> {
    let Some(stays_on) = stays_on else {
        return Ok(());
    };
    let mut record = record::load(&provider.info.provider_id, machine).unwrap_or_default();
    record.stays_on = stays_on;
    record::save(provider, machine, &record)
}

/// Whether a machine is stopped, or soon is.
pub const fn is_off(machine: &Machine) -> bool {
    matches!(
        machine.state,
        MachineState::Stopped | MachineState::Stopping
    )
}

/// Why a machine is off, when that is for a usage limit.
pub fn of(provider: &Provider<'_>, machine: &Machine) -> Option<Resting> {
    if !is_off(machine) {
        return None;
    }
    record::load(&provider.info.provider_id, machine)?.resting
}

/// Since when nobody has used a machine that is off for that, in UNIX seconds.
pub fn unused_since(provider: &Provider<'_>, machine: &Machine) -> Option<u64> {
    if !is_off(machine) || provider.is_asleep(machine) {
        return None;
    }
    record::load(&provider.info.provider_id, machine)?.unused_since
}

/// Held while this computer uses a machine, which must not stop meanwhile.
pub struct Used {
    _file: Option<Locked>,
    /// It is reached past its end.
    moment: Option<Moment>,
}

impl Used {
    /// Whether it is reserved again and again while it is used.
    pub const fn is_a_moment(&self) -> bool {
        self.moment.is_some()
    }

    /// Returns when a rule forbids that it is used any longer.
    pub async fn is_over(&self) {
        match &self.moment {
            Some(moment) => moment.is_over().await,
            None => std::future::pending().await,
        }
    }
}

fn use_file(provider: &str, id: &str) -> std::io::Result<File> {
    std::fs::create_dir_all(record::directory())?;
    OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(record::use_file(provider, id))
}

/// Tell that this computer uses a machine. Without that it is only used less safely. While Bcode finds
/// out whether it is still needed, and stops or deletes it otherwise, this waits, and what is done with
/// other machines goes on.
pub async fn using(provider: &str, id: &str, name: &str) -> Option<Used> {
    let file = use_file(provider, id).ok()?;
    let began = Instant::now();
    let mut is_told = false;
    while let Err(error) = file.try_lock_shared() {
        if matches!(error, TryLockError::Error(_)) {
            return None;
        }
        if !is_told && began.elapsed() >= SOON {
            eprintln!("{name}: waiting, as Bcode finds out whether it is still needed");
            is_told = true;
        }
        tokio::time::sleep(AGAIN).await;
    }
    let _ = file.set_modified(SystemTime::now());
    Some(Used {
        _file: Some(Locked::new(file)),
        moment: None,
    })
}

/// When this computer last began to use a machine, in UNIX seconds, or 0.
fn used_at(provider: &str, id: &str) -> u64 {
    std::fs::metadata(record::use_file(provider, id))
        .and_then(|file| file.modified())
        .ok()
        .and_then(|at| at.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |at| at.as_secs())
}

/// Use a machine that runs, or that wakes when it is used, for as long as the first value lives: it
/// does not stop by itself meanwhile. It is looked up again, since it may have just done so. One that
/// is off because nobody used it starts again, and one that is starting is waited for, with the reason
/// told. Whatever goes on past its end reserves that here.
pub async fn keep_running(
    provider: &Provider<'_>,
    machine: &Machine,
    reached_for: For,
) -> Result<(Used, Machine), String> {
    Box::pin(keep_for(provider, machine, reached_for, false)).await
}

/// A running agent can take an answer while the provider still copies the disk.
pub async fn for_answer(
    provider: &Provider<'_>,
    machine: &Machine,
) -> Result<(Used, Machine), String> {
    keep_for(provider, machine, For::Agent, true).await
}

async fn keep_for(
    provider: &Provider<'_>,
    machine: &Machine,
    reached_for: For,
    answering: bool,
) -> Result<(Used, Machine), String> {
    let name = &machine.name;
    let used = using(&provider.info.provider_id, &machine.id, name).await;
    let machine =
        (provider.look_up(&machine.id).await?).ok_or_else(|| format!("{name} is gone"))?;
    let (moment, machine) = if answering && machine.state == MachineState::Starting {
        (
            Box::pin(going::go_on(provider, &machine, reached_for)).await?,
            machine,
        )
    } else {
        let ready = if unused_since(provider, &machine).is_some() {
            start_off(
                provider,
                machine,
                "starting it, as it was off while nobody used it",
            )
            .await?
        } else {
            awaited(provider, machine).await?
        };
        reach(provider, ready, reached_for).await?
    };
    let mut used = used.unwrap_or(Used {
        _file: None,
        moment: None,
    });
    used.moment = moment;
    Ok((used, machine))
}

/// Reach a machine that runs or wakes for that, and reserve that where it is past its end.
async fn reach(
    provider: &Provider<'_>,
    machine: Machine,
    reached_for: For,
) -> Result<(Option<Moment>, Machine), String> {
    let machine = provider.usable(machine)?;
    let moment = Box::pin(going::go_on(provider, &machine, reached_for)).await?;
    Ok((moment, machine))
}

/// Reach a machine only to look at it. This is no use of it, so that it stops as if nobody had looked.
pub async fn reach_to_look(
    provider: &Provider<'_>,
    machine: &Machine,
) -> Result<(Option<Moment>, Machine), String> {
    let name = &machine.name;
    let machine =
        (provider.look_up(&machine.id).await?).ok_or_else(|| format!("{name} is gone"))?;
    let machine = awaited(provider, machine).await?;
    reach(provider, machine, For::Moment).await
}

/// Wait for a machine that is starting. It may answer before its provider calls it ready, but what is
/// used before that may still be missing. Any other is returned as it is.
pub async fn awaited(provider: &Provider<'_>, machine: Machine) -> Result<Machine, String> {
    if machine.state != MachineState::Starting {
        return Ok(machine);
    }
    eprintln!("{}: waiting until it is ready", machine.name);
    // This tells what it does until then.
    wait(provider, machine).await
}

/// Start a machine again that the user names while it is still stopping, and wait for one that is
/// starting. One that is off already is started only by `start`, and one that waits for a usage limit
/// only for that.
pub async fn start_if_stopping(provider: &Provider<'_>, machine: &Machine) -> Result<(), String> {
    if machine.state == MachineState::Starting {
        return awaited(provider, machine.clone()).await.map(drop);
    }
    let is_free =
        provider.able(Ability::Start, None).is_ok() && provider.loses(Ability::Start).is_none();
    if machine.state != MachineState::Stopping
        || !is_free
        || provider.info.disposable
        || of(provider, machine).is_some()
    {
        return Ok(());
    }
    let _used = using(&provider.info.provider_id, &machine.id, &machine.name).await;
    let why = "starting it again, as it was just stopped";
    start_off(provider, machine.clone(), why).await.map(drop)
}

/// Start a machine that is off, or about to be, unless somebody is faster. `why` is told.
fn start_off<'a>(
    provider: &'a Provider<'_>,
    machine: Machine,
    why: &'a str,
) -> BoxFuture<'a, Result<Machine, String>> {
    Box::pin(async move {
        let machine = stopped(provider, machine).await?;
        if machine.state != MachineState::Stopped {
            return wait(provider, machine).await;
        }
        eprintln!("{}: {why}", machine.name);
        let client = BcodeClient::default_endpoint_without_runtime_context();
        let settings = Settings::load()?;
        let hours =
            record::load(&provider.info.provider_id, &machine).and_then(|record| record.hours);
        let started = start_again(&client, &settings, provider, &machine, hours, false).await;
        let Err(error) = started else {
            return started;
        };
        match provider.look_up(&machine.id).await? {
            Some(machine)
                if matches!(
                    machine.state,
                    MachineState::Starting | MachineState::Running
                ) =>
            {
                wait(provider, machine).await
            }
            _ => Err(error),
        }
    })
}

/// Whether nothing on this computer uses the machine. Held, nothing begins to.
pub fn unused(provider: &str, id: &str) -> Option<Used> {
    let file = use_file(provider, id).ok()?;
    file.try_lock().ok()?;
    Some(Used {
        _file: Some(Locked::new(file)),
        moment: None,
    })
}

/// Look at one machine: stop it if every agent there waits for a usage limit or if nobody has used it
/// for a while, or start it again after the reset.
pub async fn look(
    client: &BcodeClient,
    providers: &Providers<'_>,
    settings: &Settings,
    plugin: &str,
    id: &str,
    now: u64,
) -> Result<(), String> {
    let found = record::known_all()
        .into_iter()
        .find(|(known, _)| known.id == id && known.plugin.as_deref() == Some(plugin));
    let Some((known, mut record)) = found else {
        return Ok(());
    };
    let provider = providers
        .of(plugin)
        .await
        .ok_or_else(|| format!("{plugin} is not enabled"))?;
    if let Some(problem) = provider.problem() {
        return Err(problem);
    }
    let Some(machine) = provider.look_up(id).await? else {
        return gone(&known, &record);
    };
    if record.tells.is_some() {
        return Box::pin(crate::next::tell_all(provider, &machine, now)).await;
    }
    // What waits for the next start of a machine does not start it.
    let waited = (record.sizing.doing.as_ref()).is_some_and(|doing| doing.is_off);
    if grows_now(&record) || waited && !is_off(&machine) {
        let sizer = Sizer {
            client,
            settings,
            provider,
        };
        return sizer.go_on(machine, now).await.map(drop);
    }
    if let Some(resting) = &record.resting {
        if resting.until <= now {
            return Box::pin(wake_up(client, settings, provider, machine, record, now)).await;
        }
        if !resting.unconfirmed {
            return Ok(());
        }
    }
    if machine.state != MachineState::Running {
        return Ok(());
    }
    // It may run for longer than was known, or without an end.
    let lasts = record
        .may_rest_until
        .is_some_and(|end| end + LOOK < ends(&machine, now));
    // It was to stop as nobody used it, but runs.
    if lasts || record.unused_since.is_some() {
        // The user may have changed something meanwhile.
        record = record::load(&provider.info.provider_id, &machine).unwrap_or(record);
        record.unused_since = None;
        if lasts {
            record.may_rest_until = Some(ends(&machine, now));
        }
        record::save(provider, &machine, &record)?;
    }
    let (_, config) = settings_of(settings, provider, &machine)?;
    let is_harmless = is_harmless(provider);
    let rests = is_harmless && rests(provider, &record, &config);
    let limit = unused_limit(provider, &record, &config).filter(|_| is_harmless);
    let grows = sizing::is_wanted(provider, &config);
    if !rests && limit.is_none() && !grows {
        return Ok(());
    }
    // A look could keep it on, which costs what its provider cannot answer for.
    if provider.left_alone(id).await?.is_some() {
        return Ok(());
    }
    let does = async {
        let mut looked = work::look_over(provider, &machine, None).await?;
        let counts = command_limit(&config);
        looked.forget_commands(counts);
        if rests && may_rest(&looked, now) {
            return stop_for_limit(client, providers, settings, provider, &machine, now).await;
        }
        if let Some(limit) = limit
            && stop_unused(provider, &machine, &looked, (limit, counts), now).await?
        {
            return Ok(());
        }
        let sizer = Sizer {
            client,
            settings,
            provider,
        };
        Box::pin(sizer.see(&machine, &looked, now)).await
    };
    let done = does.await;
    // The connection could keep it awake.
    provider.leave(id);
    done
}

/// Note what a look told, and stop the machine if nobody has used it for so many seconds. Commands count as
/// use for as long as the second number says. Returns whether it did.
async fn stop_unused(
    provider: &Provider<'_>,
    machine: &Machine,
    looked: &LookedOver,
    (limit, counts): (u64, Option<u64>),
    now: u64,
) -> Result<bool, String> {
    let (on, id) = (&provider.info.provider_id, &machine.id);
    // A command of this computer that is still connected uses it now, whenever it began.
    let used = if unused(on, id).is_some() {
        used_at(on, id)
    } else {
        now
    };
    let idle = Idle::after(Idle::load(on, id).as_ref(), looked, used, now);
    idle.save(on, id)?;
    if now - idle.since < limit {
        return Ok(false);
    }
    let Some(_unused) = unused(on, id) else {
        return Ok(false);
    };
    // Somebody may have come since, also from another computer.
    let mut looked = work::look_over(provider, machine, Some(PAUSE)).await?;
    looked.forget_commands(counts);
    if !idle.goes_on(&looked, PAUSE) || used_at(on, id) != used {
        return Ok(false);
    }
    eprintln!(
        "{}: stopping, as nobody has used it for {} minutes",
        machine.name,
        (now - idle.since) / 60
    );
    let mut record = record::load(on, machine).unwrap_or_default();
    if record.stays_on {
        return Ok(false);
    }
    // Noted before it stops, so that it starts when it is used whatever happens here. If it runs on,
    // the next look forgets that and tries again.
    record.unused_since = Some(idle.since);
    record::save(provider, machine, &record)?;
    provider.stop(id).await?;
    Idle::forget(on, id);
    Ok(true)
}

/// Stop a machine again that was off as nobody had used it since then, and was started only to look at
/// it. One that somebody uses meanwhile runs on. When its provider says that it is off, it may still
/// come up after a start that took long, so it is stopped all the same, and looked at like any other.
pub async fn stop_again(provider: &Provider<'_>, id: &str, since: u64) -> Result<(), String> {
    let on = &provider.info.provider_id;
    let Some(_unused) = unused(on, id) else {
        return Ok(());
    };
    let Some(machine) = provider.look_up(id).await? else {
        return Ok(());
    };
    let now = crate::cli::now();
    let mut record = record::load(on, &machine).unwrap_or_default();
    record.unused_since = Some(since);
    record.may_rest_until = Some(ends(&machine, now).max(now + USUAL_LIFE));
    record::save(provider, &machine, &record)?;
    let stopped = provider.stop(id).await;
    Idle::forget(on, id);
    // A provider may refuse to stop what is off.
    if is_off(&machine) {
        return Ok(());
    }
    stopped.map(drop)
}

/// Stop a machine whose time is over, where its provider does not say that it does so.
pub async fn end(
    providers: &Providers<'_>,
    provider: &str,
    id: &str,
    now: u64,
) -> Result<(), String> {
    let starts = Starts::here();
    let is_due = || {
        let mut all = starts.to_end(now).into_iter();
        all.any(|one| one.provider == provider && one.machine == id && one.at <= now)
    };
    let owner = providers.named(provider).await?;
    // Who uses it from here reserved its time, or is told that it is over.
    let Some(_unused) = unused(provider, id).filter(|_| is_due()) else {
        return Ok(());
    };
    let Some(machine) = owner.look_up(id).await? else {
        return starts.is_missing(provider, id, Some(now));
    };
    if machine.state != MachineState::Running {
        return starts.is_off(provider, id, now);
    }
    // One that keeps nothing would lose its work with that.
    if owner.info.disposable || owner.able(Ability::Stop, None).is_err() {
        let note = format!(
            "its time is over, but {} cannot stop it without losing its work, so it goes on and \
             costs money. `bcode machine delete {}` ends it.",
            owner.info.display_name, machine.name
        );
        eprintln!("{}: {note}", machine.name);
        return starts.runs_past(provider, id, &note);
    }
    eprintln!(
        "{0}: its time is over, so it stops. `bcode machine start {0}` goes on.",
        machine.name
    );
    owner.stop(id).await?;
    Idle::forget(provider, id);
    Ok(())
}

async fn stop_for_limit(
    client: &BcodeClient,
    providers: &Providers<'_>,
    settings: &Settings,
    provider: &Provider<'_>,
    machine: &Machine,
    now: u64,
) -> Result<(), String> {
    let Some(_unused) = unused(&provider.info.provider_id, &machine.id) else {
        return Ok(());
    };
    // Somebody may have come since.
    tokio::time::sleep(MOMENT).await;
    let looked = work::look_over(provider, machine, None).await?;
    if !may_rest(&looked, now) {
        return Ok(());
    }
    let in_use = looked.in_use;
    if provider.info.disposable {
        let id = &provider.info.provider_id;
        let rests = Some(in_use);
        let moves = next::hand_over(client, providers, settings, id, &machine.id, rests, now);
        return Box::pin(moves).await;
    }
    rest(provider, machine, until_reset(&in_use, now)).await
}

/// It ended without us. What it saved is not for this.
fn gone(known: &Known, record: &Record) -> Result<(), String> {
    if record.work.is_some() {
        return Ok(());
    }
    record::forget(&known.provider, &known.id)
}

/// Whether all that happens on a machine waits for a usage limit, and nobody uses it either.
fn may_rest(looked: &LookedOver, now: u64) -> bool {
    !looked.has_terminal && looked.commands.is_empty() && rest_of(&looked.in_use, now).is_some()
}

async fn rest(
    provider: &Provider<'_>,
    machine: &Machine,
    resting: Option<Resting>,
) -> Result<(), String> {
    eprintln!(
        "{}: stopping until its agents' usage limit is reset",
        machine.name
    );
    let mut record = record::load(&provider.info.provider_id, machine).unwrap_or_default();
    // Noted before it stops, so that it is started again whatever happens here.
    record.resting = resting;
    record::save(provider, machine, &record)?;
    if let Err(error) = provider.stop(&machine.id).await {
        // It may stop all the same, and is started again then. If it runs on, the next look stops it.
        if let Some(resting) = &mut record.resting {
            resting.unconfirmed = true;
        }
        record::save(provider, machine, &record)?;
        return Err(error);
    }
    Ok(())
}

async fn wake_up(
    client: &BcodeClient,
    settings: &Settings,
    provider: &Provider<'_>,
    machine: Machine,
    record: Record,
    now: u64,
) -> Result<(), String> {
    let machine = stopped(provider, machine).await?;
    if machine.state == MachineState::Stopped && of(provider, &machine).is_none() {
        // Somebody stopped it for good meanwhile.
        return Ok(());
    }
    // Unless somebody was faster.
    let machine = if machine.state == MachineState::Stopped {
        eprintln!("{}: starting it again after the usage limit", machine.name);
        start_again(client, settings, provider, &machine, record.hours, false).await?
    } else if matches!(machine.state, MachineState::Running) {
        note(settings, provider, &machine, now)?;
        machine
    } else {
        return Err(format!("{} cannot start now", machine.name));
    };
    // The Bcode there goes on with its sessions as soon as it runs.
    work::start_bcode(provider, &machine).await
}

#[cfg(test)]
#[path = "rest_tests.rs"]
mod tests;

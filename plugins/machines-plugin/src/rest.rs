//! Machines on which every agent waits for a usage limit. Nothing happens there until the limit is
//! reset, so such a machine stops meanwhile and starts again after it. One that keeps nothing when
//! it is off saves its work, which moves on to a new machine after the reset.
//!
//! The process that moves work on (see `carry`) looks at each machine now and then. What the
//! sessions wait for is known to the Bcode there, which also goes on with them.
use crate::{
    carry,
    cli::{settings_of, start_again, stopped},
    config::{MachinesConfig, Settings},
    providers::{Provider, Providers},
    record::{self, Known, Record},
    work::{self, InUse, Limited, USUAL_LIFE},
};
use bcode_client::BcodeClient;
use bcode_machine_models::{Ability, Machine, MachineState};
use serde::{Deserialize, Serialize};
use std::{
    fs::{File, OpenOptions},
    time::Duration,
};

/// Seconds between two looks at a machine that runs.
pub const LOOK: u64 = 5 * 60;
/// The least time to stop a machine for, in seconds. It takes a while to stop and start one.
const WORTH_IT: u64 = 10 * 60;
/// Seconds after the reset in which a machine still starts by itself, as for work that moves on.
const LATE: u64 = 24 * 60 * 60;
/// How long something may take to stop using a machine.
const MOMENT: Duration = Duration::from_millis(200);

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

/// Whether the process that waits has to look at this machine. Work that moves on is not for this.
pub fn is_watched(record: &Record, now: u64) -> bool {
    if record.moving.is_some() || record.plugin.is_none() {
        return false;
    }
    let end = (record.resting.as_ref()).map(|resting| resting.until + LATE);
    end.or(record.may_rest_until).is_some_and(|end| now < end)
}

/// When to look at it next, after it was looked at at `last`.
pub fn due(record: &Record, last: Option<u64>) -> u64 {
    let next = last.map_or(0, |last| last + LOOK);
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

/// Whether nothing is lost when a machine is off and on again without anybody being asked.
fn is_harmless(provider: &Provider<'_>) -> bool {
    let harmless =
        |ability| provider.able(ability, None).is_ok() && provider.loses(ability).is_none();
    provider.info.disposable || harmless(Ability::Stop) && harmless(Ability::Start)
}

/// Remember whether a machine that was just started, or got more time, stops for usage limits.
/// Returns whether it does.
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
    let rests = rests(provider, &record, &config);
    record.may_rest_until = rests.then(|| ends(machine, now));
    record.resting = None;
    record::save(provider, machine, &record)?;
    Ok(rests)
}

/// The user stopped the machine, so it stays off.
pub fn stays_off(provider: &Provider<'_>, machine: &Machine) -> Result<(), String> {
    let Some(mut record) = record::load(&provider.info.provider_id, machine) else {
        return Ok(());
    };
    if record.resting.is_none() && record.may_rest_until.is_none() {
        return Ok(());
    }
    record.resting = None;
    record.may_rest_until = None;
    record::save(provider, machine, &record)
}

/// Why a machine is off, when that is for a usage limit.
pub fn of(provider: &Provider<'_>, machine: &Machine) -> Option<Resting> {
    if !matches!(
        machine.state,
        MachineState::Stopped | MachineState::Stopping
    ) {
        return None;
    }
    record::load(&provider.info.provider_id, machine)?.resting
}

/// Held while this computer uses a machine, which must not stop meanwhile.
pub struct Used {
    _file: File,
}

fn use_file(provider: &str, id: &str) -> std::io::Result<File> {
    std::fs::create_dir_all(record::directory())?;
    OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(record::use_file(provider, id))
}

/// Tell that this computer uses a machine. Without that it is only used less safely.
pub fn using(provider: &str, id: &str) -> Option<Used> {
    let file = use_file(provider, id).ok()?;
    file.lock_shared().ok()?;
    Some(Used { _file: file })
}

/// Use a machine that runs, or that wakes when it is used, for as long as the first value lives: it does not stop for a usage limit
/// meanwhile. It is looked up again, since it may have just done so.
pub async fn keep_running(
    provider: &Provider<'_>,
    machine: &Machine,
) -> Result<(Option<Used>, Machine), String> {
    let used = using(&provider.info.provider_id, &machine.id);
    let name = &machine.name;
    let machine =
        (provider.look_up(&machine.id).await?).ok_or_else(|| format!("{name} is gone"))?;
    Ok((used, provider.usable(machine)?))
}

/// Whether nothing on this computer uses the machine. Held, nothing begins to.
fn unused(provider: &str, id: &str) -> Option<Used> {
    let file = use_file(provider, id).ok()?;
    file.try_lock().ok()?;
    Some(Used { _file: file })
}

/// Look at one machine: stop it if every agent there waits for a usage limit, or start it again
/// after the reset.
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
    if let Some(resting) = &record.resting {
        if resting.until <= now {
            return wake_up(client, settings, provider, machine, record, now).await;
        }
        if !resting.unconfirmed {
            return Ok(());
        }
    }
    if machine.state != MachineState::Running {
        return Ok(());
    }
    // It may run for longer than was known, or without an end.
    if record
        .may_rest_until
        .is_some_and(|end| end + LOOK < ends(&machine, now))
    {
        record.may_rest_until = Some(ends(&machine, now));
        record::save(provider, &machine, &record)?;
    }
    let (_, config) = settings_of(settings, provider, &machine)?;
    if !rests(provider, &record, &config) || !is_harmless(provider) {
        return Ok(());
    }
    let resting = stop_for_limit(client, providers, settings, provider, &machine, now).await;
    // The connection could keep it awake.
    provider.leave(id);
    resting
}

async fn stop_for_limit(
    client: &BcodeClient,
    providers: &Providers<'_>,
    settings: &Settings,
    provider: &Provider<'_>,
    machine: &Machine,
    now: u64,
) -> Result<(), String> {
    if may_rest(provider, machine, now).await?.is_none() {
        return Ok(());
    }
    let Some(_unused) = unused(&provider.info.provider_id, &machine.id) else {
        return Ok(());
    };
    // Somebody may have come since.
    tokio::time::sleep(MOMENT).await;
    let Some(in_use) = may_rest(provider, machine, now).await? else {
        return Ok(());
    };
    if provider.info.disposable {
        let id = &provider.info.provider_id;
        let rests = Some(in_use);
        return carry::hand_over(client, providers, settings, id, &machine.id, rests, now).await;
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

/// What waits on a machine that can rest now, because nobody uses it either.
async fn may_rest(
    provider: &Provider<'_>,
    machine: &Machine,
    now: u64,
) -> Result<Option<InUse>, String> {
    let (in_use, has_terminal) = work::in_use_and_terminals(provider, machine).await?;
    let rests = !has_terminal && rest_of(&in_use, now).is_some();
    Ok(rests.then_some(in_use))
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
        start_again(client, settings, provider, &machine, record.hours).await?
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

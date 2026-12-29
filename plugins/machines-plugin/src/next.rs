//! The machine that work moves on to when its own ends.
//!
//! It is chosen, made and set up while the agents work on, as a start like any other: what is
//! written of it survives a restart, and one that waits for a place is before all others. Only then
//! is the work saved and put there. The old machine has its name until the new one has the work.
use crate::{
    carry::{all_saved, allowed_copies, forget_work, lacking, like, put_back},
    cli::{Continue, able_to_replace, printable, refresh_unused, settings_of},
    config::Settings,
    find::find,
    placement::{
        going::For,
        starts::{Moves, Next, Start, Starts, State, Undeleted},
    },
    providers::{Provider, Providers, seconds},
    record::{self, Known, Record, Refused, TookOver},
    rest, setup, sizing, stores, unsaved,
    work::{self, InUse, Work},
};
use bcode_client::BcodeClient;
use bcode_machine_models::{Machine, MachineState};
use bcode_session_models::SessionId;
use std::{
    fmt::Write as _,
    time::{Duration, Instant},
};

/// Seconds before the end of a machine at which the one after it is chosen.
const CHOOSE: u64 = 15 * 60;
/// Seconds before its end at which its work is saved, whether or not the next one is ready. Saving a
/// large one takes a while.
const EARLY: u64 = 4 * 60;
/// How many times in a row the next machine may not be right for the work, which takes over an hour.
const MOST_REFUSED: u32 = 10;
/// How often and after which pause a session is told to go on that did not hear it.
const MOST_TOLD: u32 = 3;
const TOLD_AGAIN: Duration = Duration::from_secs(if cfg!(test) { 0 } else { 10 });
/// How long it may take to find out whether somebody uses the next machine.
const LOOK_WITHIN: Duration = Duration::from_mins(2);
/// How long the start of one that is off may take with all that follows it, such as sending it what
/// changed. That is longer than any machine is waited for, so that only what hangs ends with it.
const START_WITHIN: Duration = Duration::from_secs(if cfg!(test) { 10 } else { 30 * 60 });
/// How many tries to delete one that is off may fail.
const MOST_DELETIONS: u32 = 10;
/// How long it may take to bring the next machine up to date. One that hangs is tried again.
const UP_TO_DATE_WITHIN: Duration = Duration::from_secs(if cfg!(test) { 10 } else { 10 * 60 });

/// When there is something to do for work that moves on.
pub fn moves_at(work: &Work, record: &Record, next: &Next, clock: u64) -> u64 {
    // What left its machine because of a usage limit goes on after the reset.
    let resting = record.resting.as_ref().map_or(0, |resting| resting.until);
    let early = work.ends.saturating_sub(EARLY);
    if let Some(doing) = record.sizing.moves() {
        // It has time, and only waits until the new one is ready.
        let at = match next {
            Next::Waits(None) | Next::Starting => u64::MAX,
            Next::Unclear(_) => doing.is_given_up(),
            _ => resting,
        };
        // It may also end by itself, as without that.
        if !record.moves_on || clock < early && at != u64::MAX {
            return at;
        }
    }
    match (next, &record.moving) {
        // It is saved then, however long the pause after a failure is, and whatever failed.
        (Next::Ready(_), None) if resting == 0 && clock >= early => early,
        (Next::Unasked, None) => work.ends.saturating_sub(CHOOSE),
        (Next::Unasked, Some(_)) | (Next::Ready(_) | Next::Gone, _) => resting,
        (_, None) => early,
        // The new machine is seen to elsewhere.
        (_, Some(_)) => u64::MAX,
    }
}

/// A name for the new machine at its provider, which takes each name once.
fn free_name(name: &str, is_taken: impl Fn(&str) -> bool) -> String {
    // Room for the number. Providers may allow less than Bcode does.
    let base: String = name.chars().take(40).collect();
    let mut number = 2_u64;
    loop {
        let new = format!("{base}-m{number}");
        if !is_taken(&new) {
            return new;
        }
        number += 1;
    }
}

/// Ask for a machine that this work moves on to. The background makes it.
pub fn ask_for(
    settings: &Settings,
    work: &Work,
    record: &mut Record,
    now: u64,
) -> Result<(), String> {
    // What was wrong with one before is not held against this one.
    if record.refused.take().is_some() {
        record::save_for(work, record)?;
    }
    let starts = Starts::here();
    let ledger = starts.read();
    let old = ledger.of(&work.provider, &work.machine);
    let known = record::known_all();
    let is_taken = |name: &str| {
        let mut starts = ledger.starts.iter();
        starts.any(|start| start.name == name && start.has_name(now))
            || known.iter().any(|(_, record)| {
                record.its_name() == Some(name) || record.there.as_deref() == Some(name)
            })
    };
    let name = free_name(&work.name, is_taken);
    let sized = record.sizing.moves();
    let asked = Continue {
        // Whoever has work saved wants it to go on, and nobody is there to ask.
        yes: true,
        // What the user agreed to, and nothing else.
        size: sized.map(|doing| doing.to.clone()),
        stays_there: sized.is_some(),
        most: sized.map(|doing| doing.costs.clone()),
        ..Continue::default()
    };
    let wanted = like(settings, record, work, asked, name.clone());
    let start = Start {
        repository: (wanted.origin.as_deref()).and_then(crate::placement::repository),
        profile: record.profile.clone(),
        need: old.map_or_default(|old| old.need.clone()),
        is_unnamed: old.is_some_and(|old| old.is_unnamed),
        moves: Some(Moves {
            provider: work.provider.clone(),
            machine: work.machine.clone(),
            name: work.name.clone(),
            is_unnamed: old.is_some_and(|old| old.is_unnamed),
        }),
        wanted: Some(Box::new(wanted)),
        ..Start::new(&name, now)
    };
    starts.move_on(start)?;
    eprintln!(
        "{}: its work moves on to a new machine, which gets ready while this one runs",
        work.name
    );
    Ok(())
}

/// What the user chose for the old machine holds for the new one: its profile, which decides about
/// sign-ins too, the sign-ins themselves, and the settings that were given to it alone.
fn take_choices(new: &mut Record, old: &Record) {
    new.profile.clone_from(&old.profile);
    if old.layer.is_some() {
        new.layer.clone_from(&old.layer);
    }
    new.claude = old.claude;
    new.ways.clone_from(&old.ways);
    new.may_copy.extend(allowed_copies(old));
    new.no_copy.extend(old.no_copy.iter().cloned());
}

/// Why nobody may delete a machine that was made for work to move on to: something is there that would
/// be lost. Fails when that cannot be found out. Unless the caller holds [`rest::unused`], somebody may
/// use it right after that.
async fn in_the_way(
    owner: &Provider<'_>,
    machine: &Machine,
    ready: &Start,
) -> Result<Option<&'static str>, String> {
    let look = async {
        let (_moment, machine) = rest::reach_to_look(owner, machine).await?;
        let looked = work::look_over(owner, &machine, None).await?;
        // A copy of another machine has the sessions of that one, which are older.
        let own_since = ready.copied.unwrap_or(ready.at);
        let has_sessions = looked.changed >= own_since || !looked.in_use.is_empty();
        if has_sessions {
            return Ok(Some("there are sessions on it"));
        }
        if looked.has_terminal {
            return Ok(Some("somebody has a terminal open there"));
        }
        if !looked.is_known {
            return Err("Bcode there does not tell its sessions".to_owned());
        }
        if ready.copied.is_some() {
            // Its checkouts are those of the other one too, as they were then.
            let changed = unsaved::since_restored(owner, &machine).await?;
            return Ok(changed.then_some("there is work in its checkouts"));
        }
        let unsaved = unsaved::on(owner, &machine).await?;
        Ok((!unsaved.is_empty()).then_some("there is work in its checkouts"))
    };
    let found = tokio::time::timeout(LOOK_WITHIN, Box::pin(look)).await;
    // The connection could keep it awake.
    owner.leave(&machine.id);
    found.unwrap_or_else(|_| Err(format!("it did not answer within {}", seconds(LOOK_WITHIN))))
}

/// The work of a machine does not move on, so that nobody needs the one after it. That one stays when
/// somebody used it already. When this fails, it is tried again, and the user can see that until then.
pub async fn give_up(
    client: &BcodeClient,
    settings: &Settings,
    providers: &Providers<'_>,
    provider: &str,
    id: &str,
) -> Result<(), String> {
    let starts = Starts::here();
    let Some(ready) = starts.stays(provider, id)? else {
        return Ok(());
    };
    let done = delete_unless_used(client, settings, providers, &ready).await;
    if let Err(error) = &done {
        let name = &ready.name;
        let why = format!(
            "nothing moves on to it, but it is still there: {error}. That is tried again; \
             `bcode machine delete {name}` ends it"
        );
        starts.is_kept(&ready, &why, true)?;
    }
    done
}

/// Why a machine stays on which an agent has something to do, whatever a look at it tells.
const GOT_TASK: &str = "an agent got a task there";

/// A machine that was made for work to move on to is one like any other from now on.
fn stays(ready: &Start, name: &str, why: &str) -> Result<(), String> {
    eprintln!("{name}: nothing moves on to it, but it is not deleted: {why}");
    let note = format!("it was made for other work, and stays, since {why}");
    Starts::here().is_kept(ready, &note, false)
}

/// Delete the machine that was made for work to move on to, unless somebody used it already. One that is
/// off is started for that once. When that does not tell it, it is off again and stays. Each later
/// try to delete one that nobody used looks again, as only this computer's use of it is known here.
async fn delete_unless_used(
    client: &BcodeClient,
    settings: &Settings,
    providers: &Providers<'_>,
    ready: &Start,
) -> Result<(), String> {
    let owner = providers.named(&ready.commitment.provider).await?;
    let id = ready.machine.as_deref().unwrap_or_default();
    let machine = owner.look_up(id).await?;
    let is_off = |machine: &&Machine| rest::is_off(machine) || owner.is_asleep(machine);
    let Some(machine) = machine.as_ref().filter(is_off) else {
        return delete_if_unused(client, settings, owner, ready, false).await;
    };
    let name = &machine.name;
    if ready.tasks > 0 {
        return stays(ready, name, GOT_TASK);
    }
    let before = ready.undeleted.as_ref();
    if let Some(before) = before.filter(|before| before.tries >= MOST_DELETIONS) {
        let why = format!(
            "it could not be deleted: {}. `bcode machine delete {name}` tries that again",
            before.why
        );
        return stays(ready, name, &why);
    }
    // Its provider ended one that is off for another reason, and it did not answer before that.
    let was_ended = rest::unused_since(owner, machine).is_none() && !owner.is_asleep(machine);
    if ready.woken.is_some() || was_ended {
        let why = format!(
            "it is off, and nobody could tell whether it is used. `bcode machine delete {name}` \
             deletes it"
        );
        return stays(ready, name, &why);
    }
    Starts::here().is_woken(&owner.info.provider_id, id, crate::cli::now())?;
    // One that sleeps wakes when it is reached, and falls asleep by itself.
    let Some(since) = rest::unused_since(owner, machine) else {
        return delete_if_unused(client, settings, owner, ready, true).await;
    };
    let starts = Box::pin(rest::keep_running(owner, machine, For::Moment));
    let started = tokio::time::timeout(START_WITHIN, starts).await;
    let started = started.unwrap_or_else(|_| {
        let limit = seconds(START_WITHIN);
        Err(format!("{name} was not ready within {limit}"))
    });
    let done = match started.map(drop) {
        Ok(()) => delete_if_unused(client, settings, owner, ready, true).await,
        Err(error) => Err(error),
    };
    let Err(error) = done else {
        return Ok(());
    };
    match rest::stop_again(owner, id, since).await {
        Ok(()) => Err(error),
        Err(runs) => Err(format!(
            "{error}. It was started for that and runs on: {runs}"
        )),
    }
}

/// The same for one that can be looked at. `was_off` tells that it was started or woken for that.
async fn delete_if_unused(
    client: &BcodeClient,
    settings: &Settings,
    owner: &Provider<'_>,
    ready: &Start,
    was_off: bool,
) -> Result<(), String> {
    let starts = Starts::here();
    let id = ready.machine.clone().unwrap_or_default();
    let own = &*owner.info.provider_id;
    if let Some(machine) = owner.look_up(&id).await? {
        let name = &machine.name;
        // Held until it is deleted, so that no task begins there after the look.
        let unused = rest::unused(own, &id);
        // Whoever used it until now may have put something there.
        let now = starts.of_machine(own, &id);
        let Some(ready) = now.as_ref().filter(|now| now.moves == ready.moves) else {
            return Ok(());
        };
        if ready.tasks > 0 {
            return stays(ready, name, GOT_TASK);
        }
        // Also while a command uses it: once a shell is closed, nothing tells that it was there.
        let looked = in_the_way(owner, &machine, ready).await;
        if let Ok(Some(why)) = looked {
            return stays(ready, name, why);
        }
        if unused.is_none() {
            return Err(format!(
                "{name} is not deleted, as a command of this computer uses it"
            ));
        }
        looked.map_err(|error| {
            format!("{name} is not deleted, as nobody can tell whether it is used: {error}")
        })?;
        if let Err(error) = delete(client, settings, owner, &machine).await {
            let before = ready.undeleted.as_ref().map_or(0, |before| before.tries);
            let now = Undeleted {
                // One that runs is looked at each time, and stops when nobody uses it.
                tries: before + u32::from(was_off),
                why: error.clone(),
            };
            starts.is_undeleted(own, &id, &now)?;
            return Err(error);
        }
        eprintln!("{name}: nothing moves on to it, so it is deleted");
    }
    starts.is_gone(&owner.info.provider_id, &id, crate::cli::now())?;
    starts.took_over(ready, None, None)
}

/// Delete a machine and what is known of it here.
async fn delete(
    client: &BcodeClient,
    settings: &Settings,
    owner: &Provider<'_>,
    machine: &Machine,
) -> Result<(), String> {
    let (record, config) = settings_of(settings, owner, machine)?;
    if let Some(note) = setup::disconnect_for_good(owner, machine, &config).await {
        eprintln!("{}: {note}", machine.name);
    }
    owner.delete(&machine.id).await?;
    match record.and_then(|record| record.work) {
        Some(work) => forget_work(client, settings, &work).await,
        None => record::forget(&owner.info.provider_id, &machine.id),
    }
}

/// Who is busy on a machine that runs, if anyone is. `rests` tells what waits there when that is
/// known.
async fn in_use_there(
    owner: &Provider<'_>,
    machine: &Machine,
    record: &Record,
    rests: Option<InUse>,
) -> Result<Option<InUse>, String> {
    if machine.state != MachineState::Running {
        return Ok(None);
    }
    let in_use = match (&record.moving, rests) {
        (Some(before), _) => before.clone(),
        (None, Some(rests)) => rests,
        (None, None) => work::in_use(owner, machine).await?,
    };
    // Someone may still begin before it ends.
    Ok((!in_use.is_empty()).then_some(in_use))
}

/// Have a machine on which these are busy save its work and end what they do. Returns whether it did,
/// so that nothing is lost with it. One that could not save everything stays until its provider ends
/// it.
pub async fn leave(
    (owner, machine): (&Provider<'_>, &Machine),
    record: &mut Record,
    in_use: InUse,
    for_limit: bool,
    now: u64,
) -> Result<bool, String> {
    let name = &machine.name;
    let kept = || {
        format!(
            "{name} is not deleted, since not all of its work is saved. It moves on once it is, or \
             after {name} ended"
        )
    };
    owner.has_no_broker(&machine.id).await?;
    // First while everything goes on: agents are not interrupted for a machine that stays.
    if record.moving.is_none() && !all_saved(owner, machine, record).await? {
        return if for_limit { Ok(false) } else { Err(kept()) };
    }
    let waits = rest::until_reset(&in_use, now).is_some();
    if waits {
        eprintln!("{name}: saving its work until the usage limit is reset");
    } else {
        eprintln!("{name}: saving its work, which moves on to a new machine");
    }
    let stops = in_use.shown.is_none() && !in_use.limited.is_empty();
    // Noted before anything changes, so that another attempt goes on from here.
    record.moving = Some(in_use);
    record::save(owner, machine, record)?;
    work::pause(owner, machine, stops).await?;
    if !all_saved(owner, machine, record).await? {
        if waits {
            // Nothing was interrupted, so it waits there as before.
            record.moving = None;
            record::save(owner, machine, record)?;
            work::start_bcode(owner, machine).await?;
        }
        return Err(kept());
    }
    Ok(true)
}

/// Delete a machine whose work is saved or elsewhere.
async fn end(
    settings: &Settings,
    (owner, machine): (&Provider<'_>, &Machine),
) -> Result<(), String> {
    let (_, config) = settings_of(settings, owner, machine)?;
    if let Some(note) = setup::disconnect_for_good(owner, machine, &config).await {
        eprintln!("{}: {note}", machine.name);
    }
    owner.delete(&machine.id).await
}

/// Move the work of a machine on, if someone or something is busy there. When all of it waits for a
/// usage limit, it is saved now and goes on after the reset. With `rests`, which tells what waits
/// there, that is why it moves.
///
/// The background calls this again whenever something may have changed.
pub async fn hand_over(
    client: &BcodeClient,
    providers: &Providers<'_>,
    settings: &Settings,
    provider: &str,
    id: &str,
    rests: Option<InUse>,
    now: u64,
) -> Result<(), String> {
    let began = Instant::now();
    let look = look_at(
        client,
        providers,
        settings,
        (provider, id),
        rests,
        now,
        false,
    );
    if look.await? == Look::Over {
        return Ok(());
    }
    // Much may have changed while the new machine was made right.
    let now = now + began.elapsed().as_secs();
    look_at(client, providers, settings, (provider, id), None, now, true)
        .await
        .map(drop)
}

/// What comes after a look at a machine whose work may move on.
#[derive(Debug, Eq, PartialEq)]
pub enum Look {
    Over,
    /// The new machine is right for the work now, which goes on meanwhile.
    Again,
}

/// `is_right` tells that the new machine was just brought up to date.
async fn look_at(
    client: &BcodeClient,
    providers: &Providers<'_>,
    settings: &Settings,
    (provider, id): (&str, &str),
    rests: Option<InUse>,
    now: u64,
    is_right: bool,
) -> Result<Look, String> {
    let of_it = |(work, _): &(Work, Record)| work.provider == provider && work.machine == id;
    let Some((work, mut record)) = record::with_work().into_iter().find(of_it) else {
        return (give_up(client, settings, providers, provider, id).await).map(|()| Look::Over);
    };
    let is_for_size = record.sizing.moves().is_some();
    if !(record.moves_on || is_for_size) && rests.is_none() && record::after(provider, id).is_none()
    {
        // It does not any more, so what was made for that is not needed.
        return (give_up(client, settings, providers, provider, id).await).map(|()| Look::Over);
    }
    let recorded = match &record.plugin {
        Some(plugin) => providers.of(plugin).await,
        None => None,
    };
    let owner = match recorded {
        Some(owner) => owner,
        None => (providers.all().await.into_iter())
            .find(|owner| owner.info.provider_id == provider)
            .ok_or_else(|| format!("{provider} is not enabled"))?,
    };
    if let Some(problem) = &owner.info.problem {
        return Err(format!("{provider} is not ready: {problem}"));
    }
    let moving = Moving {
        client,
        providers,
        settings,
        work: &work,
    };
    let old = owner.look_up(id).await?;
    if let Some((known, _)) = record::after(provider, id) {
        let old = old.as_ref().map(|machine| (owner, machine));
        return (moving.finish(record, old, &known, now).await).map(|()| Look::Over);
    }
    if let Some(machine) = &old {
        let there = (owner, machine);
        // It moves on all the same when it ends or rests, and goes on to that machine then.
        if is_for_size && !moving.hurries(&record, now) && rests.is_none() {
            return Box::pin(sizing::moves(&moving, there, record, now, is_right)).await;
        }
        if is_for_size && let Some(why) = moving.has_none() {
            let why = format!("there was no machine of that size before this one ends: {why}");
            return (sizing::stays(&moving, there, &why, now).await).map(|()| Look::Over);
        }
        if !is_right && let Some(next) = moving.next_to_check(&record, rests.as_ref(), now) {
            return moving.check(there, &record, &next, now).await;
        }
        let done = moving.before_its_end(there, record, rests, now);
        return Box::pin(done).await.map(|()| Look::Over);
    }
    if is_for_size && (moving.has_none().is_some() || record.moving.is_none() && !record.moves_on) {
        // What was wanted cannot be had, and the work goes on without it, unless nobody was to move it.
        record.sizing.doing = None;
        record.moves_on |= record.moving.is_some();
        record::save_for(&work, &record)?;
        let gives_up = give_up(client, settings, providers, provider, id);
        return gives_up.await.map(|()| Look::Over);
    }
    if record.moving.is_none() {
        // It ended while this computer was off.
        let store = stores::choose(client, settings.store.as_deref())
            .await?
            .ok_or("saved work is in a store, and none is ready")?;
        let in_use = work::were_in_use(&store, &work).await?;
        // It is still there for `continue`.
        record.moves_on = !in_use.is_empty();
        record.moving = (!in_use.is_empty()).then_some(in_use);
        record::save_for(&work, &record)?;
        if record.moving.is_none() {
            let gives_up = give_up(client, settings, providers, provider, id);
            return gives_up.await.map(|()| Look::Over);
        }
    }
    (moving.after_its_end(record, now).await).map(|()| Look::Over)
}

/// Work that moves on.
pub struct Moving<'m, 'a> {
    pub client: &'m BcodeClient,
    providers: &'m Providers<'a>,
    pub settings: &'m Settings,
    pub work: &'m Work,
}

impl Moving<'_, '_> {
    pub fn next(&self) -> Next {
        let ledger = Starts::here().read();
        ledger.next_of(&self.work.provider, &self.work.machine)
    }

    pub async fn give_up(&self) -> Result<(), String> {
        let Work {
            provider, machine, ..
        } = self.work;
        give_up(
            self.client,
            self.settings,
            self.providers,
            provider,
            machine,
        )
        .await
    }

    /// Whether the machine ends so soon that its work has to move on now, whatever its size.
    const fn hurries(&self, record: &Record, now: u64) -> bool {
        record.moves_on && now + CHOOSE + 60 >= self.work.ends
    }

    /// Why there is no new machine and will be none without the user.
    fn has_none(&self) -> Option<String> {
        match self.next() {
            Next::Waits(Some(why)) | Next::Unclear(why) | Next::NeedsUser(why) => Some(why),
            Next::Gone => Some(sizing::GIVEN_UP.to_owned()),
            _ => None,
        }
    }

    /// All of it waits for a usage limit, so that it needs no machine until then.
    async fn rest(&self, record: &mut Record, resting: rest::Resting) -> Result<(), String> {
        self.give_up().await?;
        eprintln!(
            "{}: its work goes on at {}, after the usage limit",
            self.work.name,
            work::local_time(resting.until)
        );
        // The process that waits asks again then.
        record.resting = Some(resting);
        record::save_for(self.work, record)
    }

    /// The new machine, if the work would move there now and nobody was interrupted for that yet.
    /// In the last minutes the work is saved first.
    fn next_to_check(&self, record: &Record, rests: Option<&InUse>, now: u64) -> Option<Start> {
        let ends = self.work.ends;
        let is_time = now + CHOOSE + 60 >= ends && now + EARLY < ends;
        let moves = rests.is_none() && record.moving.is_none();
        match self.next() {
            Next::Ready(next) if moves && is_time => Some(*next),
            _ => None,
        }
    }

    /// Bring the new machine up to date while everything goes on. When that fails, the work stays.
    /// Whatever hangs there, this is over when the work has to be saved.
    pub async fn check(
        &self,
        there: (&Provider<'_>, &Machine),
        record: &Record,
        next: &Start,
        now: u64,
    ) -> Result<Look, String> {
        let (owner, machine) = there;
        let checked = async {
            let in_use = in_use_there(owner, machine, record, None).await?;
            let stays = in_use.is_none_or(|in_use| rest::until_reset(&in_use, now).is_some());
            if stays && record.sizing.moves().is_none() {
                // It does not move there.
                return Ok(());
            }
            let reached = async {
                let (provider, machine) = self.new_machine(next).await?;
                let (used, machine) = rest::keep_running(provider, &machine, For::Agent).await?;
                if record.sizing.moves().is_some() {
                    // When nothing changed since it was made, nobody else would find out that it does
                    // not answer before the agents are interrupted.
                    let look = Box::pin(work::look_over(provider, &machine, None));
                    tokio::time::timeout(LOOK_WITHIN, look)
                        .await
                        .map_err(|_| format!("{} does not answer", machine.name))??;
                }
                Ok((provider, machine, used))
            };
            let (provider, machine, used) = match reached.await {
                Ok(reached) => reached,
                Err(error) => return Err(self.not_yet(record, error, now)?),
            };
            (self
                .bring_up_to_date(record, provider, &machine, used)
                .await)
                .map(drop)
        };
        let left = if record.moves_on {
            Duration::from_secs(self.work.ends.saturating_sub(now + EARLY))
        } else {
            // It does not end for good.
            UP_TO_DATE_WITHIN * 2
        };
        let checked = tokio::time::timeout(left, Box::pin(checked)).await;
        let done = match checked {
            Ok(done) => done,
            // Without an answer by then, no time is left to find out more.
            Err(_) if self.hurries(record, now) => Ok(()),
            Err(_) => {
                let why = format!("the new machine of {} does not answer", self.work.name);
                Err(self.not_yet(record, why, now)?)
            }
        };
        done.map(|()| Look::Again)
    }

    /// The new machine cannot have the work now, whatever it is that fails. While the old one goes on,
    /// that is counted, as both cost until one of them ends. Otherwise the end of the old one is near,
    /// and it is tried until then.
    pub fn not_yet(&self, record: &Record, why: String, now: u64) -> Result<String, String> {
        if record.sizing.moves().is_some() && !self.hurries(record, now) {
            self.count(&why)?;
        }
        Ok(why)
    }

    /// Note once more that the new machine is not right for the work, and why.
    fn count(&self, why: &str) -> Result<(), String> {
        let Some(mut record) = self.recorded() else {
            return Ok(());
        };
        let tries = record.refused.as_ref().map_or(0, |it| it.tries) + 1;
        record.refused = Some(Refused {
            tries,
            why: why.to_owned(),
        });
        record::save_for(self.work, &record)
    }

    /// Whether the new machine was not right for the work too many times.
    pub fn is_refused(&self) -> bool {
        let refused = self.recorded().and_then(|record| record.refused);
        refused.is_some_and(|refused| refused.tries >= MOST_REFUSED)
    }

    /// What is noted of the old machine now.
    fn recorded(&self) -> Option<Record> {
        let work = self.work;
        let mut all = record::with_work().into_iter();
        let its = all.find(|(it, _)| it.provider == work.provider && it.machine == work.machine);
        its.map(|(_, record)| record)
    }

    /// Note that the new machine is not right for the work, and why. After too many times, its work
    /// does not move on by itself any more.
    async fn refused(&self, why: String) -> Result<String, String> {
        let Some(mut record) = self.recorded() else {
            return Ok(why);
        };
        let tries = record.refused.as_ref().map_or(0, |it| it.tries) + 1;
        let is_last = tries >= MOST_REFUSED;
        if record.sizing.moves().is_some() && !self.hurries(&record, crate::cli::now()) {
            // The machine goes on, and whoever wants the other size gives that up.
            return self.count(&why).map(|()| why);
        }
        let why = if is_last {
            let name = &self.work.name;
            format!(
                "{why}\nThat failed {tries} times, so the work of {name} does not move on by itself. \
                 `bcode machine continue {name}` does that once it ended"
            )
        } else {
            why
        };
        record.refused = Some(Refused {
            tries,
            why: why.clone(),
        });
        record.moves_on &= !is_last;
        record.sizing.doing.take_if(|doing| is_last && doing.moves);
        record::save_for(self.work, &record)?;
        if is_last && let Err(error) = self.give_up().await {
            let why = format!("{why}\n{error}");
            record.refused = Some(Refused {
                tries,
                why: why.clone(),
            });
            record::save_for(self.work, &record)?;
            return Ok(why);
        }
        Ok(why)
    }

    /// What is done while the old machine is there.
    async fn before_its_end(
        &self,
        there: (&Provider<'_>, &Machine),
        mut record: Record,
        rests: Option<InUse>,
        now: u64,
    ) -> Result<(), String> {
        let work = self.work;
        let (owner, machine) = there;
        let for_limit = rests.is_some();
        let has_time = record.moving.is_none() && now + EARLY < work.ends;
        let next = self.next();
        let in_use = in_use_there(owner, machine, &record, rests).await?;
        // It was given more time, or nobody is busy there any more.
        let is_over = !for_limit && record.moving.is_none() && now + CHOOSE + 60 < work.ends;
        let Some(in_use) = in_use.filter(|_| !is_over) else {
            if !matches!(next, Next::Unasked) && (is_over || !has_time) {
                return self.give_up().await;
            }
            return Ok(());
        };
        let resting = rest::until_reset(&in_use, now);
        if for_limit || resting.is_some() {
            if has_time && !for_limit {
                return Ok(());
            }
            // Until it ends, its work is better there than nowhere.
            let Self {
                client,
                providers,
                settings,
                ..
            } = self;
            able_to_replace(client, providers, settings, owner, &record).await?;
            if !leave(there, &mut record, in_use, for_limit, now).await? {
                return Ok(());
            }
            end(settings, there).await?;
            return match resting {
                Some(resting) => self.rest(&mut record, resting).await,
                None => ask_for(settings, work, &mut record, now),
            };
        }
        let name = &work.name;
        let stays = |why: &str| {
            Err(format!(
                "{name} goes on until it ends, as its new machine cannot be made: {why}"
            ))
        };
        match next {
            Next::Unasked => ask_for(self.settings, work, &mut record, now),
            Next::Ready(next) => {
                leave(there, &mut record, in_use, false, now).await?;
                Box::pin(self.onto(record, Some(there), &next, now)).await
            }
            Next::Gone => self.stops(record),
            _ if has_time => Ok(()),
            // It may never be made, and then this would be all there is.
            Next::Waits(Some(why)) | Next::Unclear(why) | Next::NeedsUser(why) => stays(&why),
            Next::Waits(None) | Next::Starting => {
                leave(there, &mut record, in_use, false, now).await?;
                end(self.settings, there).await?;
                eprintln!(
                    "{name}: its work is saved, and goes on once its new machine is ready. See \
                     `bcode machine queue`"
                );
                Ok(())
            }
        }
    }

    /// What is done once the old machine is gone.
    async fn after_its_end(&self, mut record: Record, now: u64) -> Result<(), String> {
        let moving = record.moving.as_ref();
        if let Some(resting) = moving.and_then(|in_use| rest::until_reset(in_use, now)) {
            return self.rest(&mut record, resting).await;
        }
        match self.next() {
            Next::Unasked => ask_for(self.settings, self.work, &mut record, now),
            Next::Ready(next) => Box::pin(self.onto(record, None, &next, now)).await,
            Next::Gone => self.stops(record),
            Next::Waits(_) | Next::Starting | Next::Unclear(_) | Next::NeedsUser(_) => Ok(()),
        }
    }

    /// The user gave the new machine up, or it is gone, so that nothing moves by itself.
    fn stops(&self, mut record: Record) -> Result<(), String> {
        let name = &self.work.name;
        eprintln!(
            "{name}: its new machine was given up, so its work does not move on by itself. \
             `bcode machine continue {name}` does that once it ended"
        );
        record.moves_on = false;
        record::save_for(self.work, &record)
    }

    /// `used` is held for as long as the new machine is right for the work.
    ///
    /// The new machine was made while the old one was in use. Since then the user may have chosen other
    /// sign-ins or another profile for that one, changed the settings, or used another agent there.
    async fn bring_up_to_date(
        &self,
        old: &Record,
        provider: &Provider<'_>,
        machine: &Machine,
        used: rest::Used,
    ) -> Result<rest::Used, String> {
        let own = &provider.info.provider_id;
        if let Some(mut new) = record::load(own, machine) {
            take_choices(&mut new, old);
            record::save(provider, machine, &new)?;
        }
        let harnesses = old.harnesses.iter().map(String::as_str);
        let refreshed = refresh_unused(self.client, self.settings, provider, machine, harnesses);
        let done = tokio::time::timeout(UP_TO_DATE_WITHIN, Box::pin(refreshed)).await;
        let done = done.unwrap_or_else(|_| {
            let limit = seconds(UP_TO_DATE_WITHIN);
            let name = &machine.name;
            Err(format!("{name} was not brought up to date within {limit}"))
        });
        if let Err(error) = done {
            // It may be given up now, which nobody does while it is used.
            drop(used);
            return Err(self.refused(error).await?);
        }
        if let Some(mut record) = self.recorded().filter(|it| it.refused.is_some()) {
            record.refused = None;
            record::save_for(self.work, &record)?;
        }
        Ok(used)
    }

    async fn new_machine(&self, next: &Start) -> Result<(&Provider<'_>, Machine), String> {
        let provider = self.providers.named(&next.commitment.provider).await?;
        let own = &*provider.info.provider_id;
        let id = next.machine.as_deref().unwrap_or_default();
        if let Some(machine) = provider.look_up(id).await? {
            return Ok((provider, machine));
        }
        Starts::here().is_gone(own, id, crate::cli::now())?;
        Err(format!("the new machine of {} is gone", self.work.name))
    }

    /// Put the work onto the new machine, which has the name of the old one from then on.
    pub async fn onto(
        &self,
        record: Record,
        old: Option<(&Provider<'_>, &Machine)>,
        next: &Start,
        now: u64,
    ) -> Result<(), String> {
        let work = self.work;
        let (provider, machine) = self.new_machine(next).await?;
        let own = &*provider.info.provider_id;
        let store = stores::choose(self.client, self.settings.store.as_deref())
            .await?
            .ok_or("saved work is in a store, and none is ready")?;
        let (used, machine) = rest::keep_running(provider, &machine, For::Agent).await?;
        let _used = (self.bring_up_to_date(&record, provider, &machine, used)).await?;
        // What is there from now on is here too, so that it can be deleted when this fails. Not so when
        // somebody did something there already. When nobody can tell, nothing is put there.
        let starts = Starts::here();
        let used = Box::pin(in_the_way(provider, &machine, next)).await?;
        let is_unused = used.is_none();
        starts.gets_copy(own, &machine.id, is_unused.then(crate::cli::now))?;
        let failed = match put_back(&store, work, (provider, &machine), &work.name).await {
            Ok(failed) => failed,
            Err(error) => {
                if is_unused {
                    starts.gets_copy(own, &machine.id, Some(crate::cli::now() + 1))?;
                }
                return Err(error);
            }
        };
        let in_use = record.moving.clone().unwrap_or_default();
        let mut new = record::load(own, &machine).unwrap_or_default();
        take_choices(&mut new, &record);
        new.there = Some(machine.name.clone());
        new.called = Some(work.name.clone());
        if let Some(its) = &mut new.work {
            its.name.clone_from(&work.name);
        }
        new.shown = in_use.shown;
        new.reuse = record.reuse;
        new.stays_on = record.stays_on;
        new.took_over = Some(Box::new(TookOver {
            provider: work.provider.clone(),
            machine: work.machine.clone(),
            untold: in_use.working,
            stuck: None,
            lacks: failed,
        }));
        let machine = Machine {
            name: work.name.clone(),
            ..machine
        };
        // From here on the name means the new one.
        record::save(provider, &machine, &new)?;
        let known = Known {
            provider: own.to_owned(),
            id: machine.id,
            plugin: Some(provider.plugin_id().to_owned()),
        };
        self.finish(record, old, &known, now).await
    }

    /// The new machine has the work: tell its agents to go on, and leave nothing of the old one.
    async fn finish(
        &self,
        mut old_record: Record,
        old: Option<(&Provider<'_>, &Machine)>,
        known: &Known,
        now: u64,
    ) -> Result<(), String> {
        let work = self.work;
        let name = &work.name;
        let plugin = known.plugin.as_deref().unwrap_or_default();
        let provider = self.providers.of(plugin).await;
        let provider = provider.ok_or_else(|| format!("{plugin} is not enabled"))?;
        let own = &*provider.info.provider_id;
        let Some(machine) = provider.look_up(&known.id).await? else {
            // Its work is still saved, for another one.
            return record::forget(own, &known.id);
        };
        let untold = Box::pin(agents_go_on(&old_record, provider, &machine, now)).await?;
        let mut new = record::load(own, &machine).unwrap_or_default();
        let limited = old_record.moving.as_ref().map(|it| it.limited.is_empty());
        if limited == Some(false) {
            // It goes on with these by itself.
            work::start_bcode(provider, &machine).await?;
        }
        if let Some(there) = old {
            end(self.settings, there).await?;
        }
        let starts = Starts::here();
        let ledger = starts.read();
        let next = ledger.of(own, &machine.id);
        if let Some(next) = next.filter(|next| next.moves.is_some()) {
            let before = ledger.of(&work.provider, &work.machine);
            let mut note = format!("its work went on from {} to {}", work.provider, next.why);
            let lacks = new.took_over.iter().flat_map(|it| &it.lacks);
            let lacks: Vec<_> = lacks.cloned().collect();
            if !lacks.is_empty() {
                note = format!("{note}\n{}", lacking(name, &lacks));
            }
            starts.took_over(next, before, Some(&note))?;
        }
        if let Some(why) = untold {
            // Its work is there, so that the user and the other agents go on, and only one costs.
            return Err(format!("{name}: {why}"));
        }
        // The new machine has saved the same before this is gone.
        let has_all = new.took_over.as_ref().is_none_or(|it| it.lacks.is_empty());
        if has_all && all_saved(provider, &machine, &mut new).await? {
            return forget_work(self.client, self.settings, work).await;
        }
        // It went on, so it does not again by itself.
        old_record.moves_on = false;
        old_record.sizing.doing = None;
        old_record.moving = None;
        old_record.resting = None;
        record::save_for(work, &old_record)?;
        eprintln!("{name}: what it saved before is kept too");
        Ok(())
    }
}

/// Tell the agents whose work is on this machine now to go on. Bcode there may take a while until it
/// answers, so returns why some have to be told later. After an hour the user is told instead.
async fn agents_go_on(
    old: &Record,
    provider: &Provider<'_>,
    machine: &Machine,
    now: u64,
) -> Result<Option<String>, String> {
    let own = &provider.info.provider_id;
    let record = || record::load(own, machine).unwrap_or_default();
    // The user may change something of it meanwhile.
    let note = |change: &dyn Fn(&mut Record, TookOver) -> TookOver| {
        let mut record = record();
        let Some(took_over) = record.took_over.take() else {
            return Ok(());
        };
        record.took_over = Some(Box::new(change(&mut record, *took_over)));
        record::save(provider, machine, &record)
    };
    let took_over = *record().took_over.unwrap_or_default();
    let mut failed = None;
    for session in took_over.untold {
        let told = sizing::told_after_move(old, session);
        let text = told.as_deref().unwrap_or(work::GO_ON);
        let mut tries = 1;
        let done = loop {
            let done = work::tell(provider, machine, session, text, false).await;
            if done.is_ok() || tries == MOST_TOLD {
                break done;
            }
            tries += 1;
            tokio::time::sleep(TOLD_AGAIN).await;
        };
        match done {
            Ok(()) => note(&|_, mut it| {
                it.untold.retain(|id| *id != session);
                it
            })?,
            Err(error) => {
                failed = Some(printable(&format!(
                    "could not tell session {session} to go on: {error}"
                )));
            }
        }
    }
    let since = took_over.stuck.as_ref().map_or(now, |stuck| stuck.since);
    let Some(why) = failed else {
        if took_over.stuck.is_some() {
            note(&|_, it| TookOver { stuck: None, ..it })?;
        }
        return Ok(None);
    };
    if now < since + sizing::TOLD {
        let stuck = Some(sizing::Stuck {
            since,
            why: why.clone(),
        });
        note(&|_, it| TookOver {
            stuck: stuck.clone(),
            ..it
        })?;
        return Ok(Some(why));
    }
    eprintln!("{}: {why}", machine.name);
    note(&|record, it| {
        let problem = format!("it has the work of another machine, but not all is done: {why}");
        record.sizing.problem = Some(problem);
        record.sizing.quiet_until = now + sizing::QUIET;
        TookOver {
            untold: Vec::new(),
            stuck: None,
            ..it
        }
    })?;
    Ok(None)
}

/// The machine that a terminal goes on with.
#[derive(Debug, Eq, PartialEq)]
pub struct Followed {
    /// With its provider.
    pub name: String,
    /// The session that was shown.
    pub shown: Option<SessionId>,
}

/// After a connection ended: wait for the machine that this one's work moves on to. Returns nothing
/// when the work does not move on.
pub async fn follow(
    providers: &Providers<'_>,
    provider: &Provider<'_>,
    machine: &Machine,
) -> Result<Option<Followed>, String> {
    let id = &provider.info.provider_id;
    let mut told = None;
    loop {
        if let Some((known, record)) = record::after(id, &machine.id)
            && let Some(plugin) = &known.plugin
            && let Some(owner) = providers.of(plugin).await
        {
            // It may be with another provider.
            providers.mean_only(None);
            let name = record.its_name().unwrap_or(&machine.name);
            return Ok(Some(Followed {
                name: format!("{}/{name}", owner.info.provider_id),
                shown: record.shown,
            }));
        }
        match record::load(id, machine) {
            Some(Record {
                moves_on: false,
                refused: Some(refused),
                ..
            }) => return Err(refused.why),
            Some(Record {
                moving: Some(InUse { .. }),
                refused,
                ..
            }) => {
                let mut now = waits_for(id, &machine.id);
                if let Some(refused) = refused {
                    let _ = write!(
                        now,
                        "\nThat fails so far, and is tried again: {}",
                        refused.why
                    );
                }
                if told.as_ref() != Some(&now) {
                    eprintln!(
                        "{} reached its time limit. Its work moves on to a new machine, which \
                         opens here when it is ready.{now}",
                        machine.name
                    );
                    told = Some(now);
                }
            }
            Some(_) => return Ok(None),
            // Forgotten once the new one has everything.
            None => {
                // The user went on with it by hand. Others may have one of the same name.
                providers.mean_only(None);
                let (owner, new) = find(providers, &format!("{id}/{}", machine.name)).await?;
                if new.id == machine.id {
                    return Ok(None);
                }
                let id = &owner.info.provider_id;
                return Ok(Some(Followed {
                    name: format!("{id}/{}", new.name),
                    shown: record::load(id, &new).and_then(|record| record.shown),
                }));
            }
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}

/// What the new machine waits for, if it does, one line each, or what is unclear about it.
fn waits_for(provider: &str, id: &str) -> String {
    let ledger = Starts::here().read();
    if let Next::Unclear(why) = ledger.next_of(provider, id) {
        return format!(
            "\nNobody knows yet whether that was made: {why}. See `bcode machine queue`"
        );
    }
    let starts = ledger.starts;
    let waits = starts.iter().filter(|start| {
        let moves = start.moves.as_ref();
        start.state == State::Waiting && moves.is_some_and(|moves| moves.is_from(provider, id))
    });
    let waits = waits.filter_map(|start| start.waits.as_ref());
    let mut text = String::new();
    for one in waits.flat_map(|waits| &waits.at) {
        let _ = write!(text, "\nIt waits for a place. {}: {}", one.target, one.why);
    }
    text
}

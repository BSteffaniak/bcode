//! Going on with the work of machines that end, by itself or when asked.
//!
//! A machine saves its work alone. Moving it on takes the user's sign-ins, so that is for this
//! computer: a process in the background waits until a machine is about to end. When this computer
//! was off then, it goes on with what the machine saved last.
use crate::{
    cli::{Continue, Create, all_machines, create, find, now, settings_of, status},
    config::Settings,
    providers::Provider,
    record::{self, Record},
    setup, stores,
    work::{self, InUse, Work},
};
use bcode_client::BcodeClient;
use bcode_machine_models::{Machine, MachineState};
use bcode_session_models::SessionId;
use std::{
    collections::BTreeMap,
    fs::{File, OpenOptions},
    process::Stdio,
    time::Duration,
};

/// How long the work of a machine that ended is kept, in seconds.
const ENDED_LAST: u64 = 30 * 24 * 60 * 60;
/// Seconds before its end at which a machine's work moves on. Saving a large one takes a while.
const EARLY: u64 = 4 * 60;
/// Seconds after its end in which work still moves on by itself. Later it would be a surprise.
const LATE: u64 = 24 * 60 * 60;
/// Set for the process that waits, and for what it starts.
const WATCHED: &str = "BCODE_MACHINE_WATCH";
const POLL: Duration = Duration::from_secs(20);
/// Longest pause between attempts that fail, in seconds.
const LONGEST_PAUSE: u64 = 15 * 60;

/// Have the machine save its work from now on, if it should. It is used without that when it
/// fails, so that is only told.
pub async fn keep_work(
    client: &BcodeClient,
    settings: &Settings,
    provider: &Provider<'_>,
    machine: &Machine,
) {
    if let Err(error) = try_to_keep(client, settings, provider, machine).await {
        eprintln!(
            "{}: its work is not saved for when it ends: {error}",
            machine.name
        );
    }
}

async fn try_to_keep(
    client: &BcodeClient,
    settings: &Settings,
    provider: &Provider<'_>,
    machine: &Machine,
) -> Result<(), String> {
    let info = &provider.info;
    let (record, config) = settings_of(settings, provider, machine)?;
    let Some(mut record) = record else {
        return Ok(());
    };
    if info.existing || !config.save_work.unwrap_or(info.disposable) {
        return Ok(());
    }
    let store = stores::choose(client, settings.store.as_deref())
        .await?
        .ok_or("that needs a store, such as `bcode s3-store login` sets up")?;
    record.work = Some(work::keep(&store, provider, machine).await?);
    // One that can start again has its work.
    record.moves_on = info.disposable && config.auto_continue != Some(false);
    record::save(&info.provider_id, machine, &record)?;
    if record.moves_on {
        start_watch()?;
    }
    let old = now().saturating_sub(ENDED_LAST);
    for (work, _) in record::with_work() {
        if work.provider == info.provider_id && work.ends < old {
            forget_work(client, settings, &work).await?;
        }
    }
    Ok(())
}

/// Delete saved work and what this computer remembers of its machine.
pub async fn forget_work(
    client: &BcodeClient,
    settings: &Settings,
    work: &Work,
) -> Result<(), String> {
    if let Some(store) = stores::choose(client, settings.store.as_deref()).await? {
        store
            .delete(vec![work.file.clone(), work.in_use_file()])
            .await?;
    }
    record::forget(&work.provider, &work.machine)
}

/// The machines that ended and left saved work, the last to end first. One whose provider cannot
/// be asked may still be there.
pub fn ended(
    providers: &[Provider<'_>],
    known: &[(&Provider<'_>, Machine)],
) -> Vec<(Work, Record)> {
    record::with_work()
        .into_iter()
        .filter(|(work, _)| {
            providers.iter().any(|provider| {
                provider.info.provider_id == work.provider && provider.info.problem.is_none()
            }) && !known.iter().any(|(provider, machine)| {
                provider.info.provider_id == work.provider && machine.id == work.machine
            })
        })
        .collect()
}

/// Continue the work of one machine on another.
pub async fn go_on(
    client: &BcodeClient,
    providers: &[Provider<'_>],
    settings: &Settings,
    arguments: Continue,
) -> Result<(), String> {
    let store = stores::choose(client, settings.store.as_deref())
        .await?
        .ok_or("saved work is in a store, and none is ready")?;
    let name = &arguments.name;
    let known = all_machines(providers).await?;
    let gone = ended(providers, &known)
        .into_iter()
        .find(|(work, _)| work.name == *name);
    let has_ended = gone.is_some();
    let (work, record) = match gone {
        Some(gone) => gone,
        None => running(providers, name, arguments.target.is_some()).await?,
    };
    let target = arguments.target.clone().unwrap_or_else(|| name.clone());
    let mut there = false;
    for (owner, machine) in &known {
        if machine.name != target {
            continue;
        }
        there = true;
        // An attempt to move this work on failed before the new machine was set up.
        if record.moving.is_some()
            && owner.info.disposable
            && record::load(&owner.info.provider_id, machine).is_none()
        {
            owner.delete(&machine.id).await?;
            there = false;
        }
    }
    if !there {
        let new = like(&record, &work, arguments.clone(), target.clone());
        Box::pin(create(client, providers, settings, new)).await?;
    }
    let (owner, machine) = find(providers, &target).await?;
    if machine.state != MachineState::Running {
        return Err(format!("{target} is {}", status(&machine)));
    }
    let restored = work::restore(&store, &work, owner, &machine)
        .await
        .map_err(|error| {
            format!(
                "{target} did not get the work of {name}, which is still saved: {error}\n\
                 Try again with `bcode machine continue {name} --as {target}`."
            )
        })?;
    for path in &restored.checkouts {
        eprintln!("{target}: ~/{path} is as it was");
    }
    if let Some(home) = &restored.missing_home {
        eprintln!("{target}: sessions will not find their directories, which were in {home}");
    }
    if !restored.failed.is_empty() {
        return Err(format!(
            "{target}: could not put back {}. What was saved of it is there in ~/unrestored.",
            restored.failed.join(", ")
        ));
    }
    if has_ended {
        if let Some(in_use) = &record.moving {
            let provider = &owner.info.provider_id;
            let mut new = record::load(provider, &machine).unwrap_or_default();
            new.shown = in_use.shown;
            record::save(provider, &machine, &new)?;
            work::resume(owner, &machine, &in_use.working).await?;
        }
        // The new machine has saved the same before this is gone.
        work::save_now(owner, &machine).await?;
        forget_work(client, settings, &work).await?;
    }
    eprintln!("{target}: see its sessions with `bcode machine sessions {target}`");
    Ok(())
}

/// The work of a machine that is still there, saved just now.
async fn running(
    providers: &[Provider<'_>],
    name: &str,
    has_target: bool,
) -> Result<(Work, Record), String> {
    let (owner, machine) = find(providers, name).await?;
    let record = record::load(&owner.info.provider_id, &machine).unwrap_or_default();
    let Some(work) = record.work.clone() else {
        return Err(format!("{name} does not save its work"));
    };
    if machine.state != MachineState::Running {
        return Err(format!("{name} is {}", status(&machine)));
    }
    if !has_target {
        return Err(format!(
            "{name} is still there; name the new machine with --as"
        ));
    }
    work::save_now(owner, &machine).await?;
    Ok((work, record))
}

/// What makes a machine like the one that was recorded, but for what is asked for.
fn like(record: &Record, work: &Work, asked: Continue, name: String) -> Create {
    Create {
        name,
        profile: record.profile.clone(),
        with: record.with.clone(),
        copy_of: None,
        plain: record.plain,
        // A size or project of one provider is not for another.
        size: asked.size,
        project: asked
            .project
            .or_else(|| record.project.clone().filter(|_| asked.provider.is_none())),
        provider: asked.provider.or_else(|| Some(work.provider.clone())),
        hours: asked.hours.or(record.hours),
        claude: record.claude,
        instructions: Vec::new(),
        told: record.instructions.clone(),
        agent: record.agent.clone(),
        task: None,
        task_file: None,
        no_setup: false,
        origin: record.origin.clone(),
    }
}

/// Whether work waits that moves on by itself.
fn is_waiting(work: &Work, record: &Record) -> bool {
    record.moves_on && now() < work.ends + LATE
}

/// Start the process that moves work on when there is some to wait for. It may have ended since,
/// as with this computer.
pub fn wake() {
    let waits = || {
        record::with_work()
            .iter()
            .any(|(work, record)| is_waiting(work, record))
    };
    // What that process starts must not start another one.
    if std::env::var_os(WATCHED).is_none()
        && waits()
        && let Err(error) = start_watch()
    {
        eprintln!("{error}");
    }
}

/// Start the process that moves work on, unless it runs.
fn start_watch() -> Result<(), String> {
    use std::os::unix::process::CommandExt as _;
    let start = || {
        let log = record::directory().join("watch.log");
        let log = OpenOptions::new().create(true).append(true).open(log)?;
        std::process::Command::new(std::env::current_exe()?)
            .args(["machine", "watch"])
            .env(WATCHED, "1")
            .current_dir("/")
            // Closing the terminal does not end it.
            .process_group(0)
            .stdin(Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log)
            .spawn()
            .map(drop)
    };
    start().map_err(|error: std::io::Error| format!("its work will not move on by itself: {error}"))
}

/// Move the work of every machine on that is about to end. Returns when there is none.
pub async fn watch() -> Result<(), String> {
    let error = |error: std::io::Error| error.to_string();
    let lock = File::create(record::directory().join("watch.lock")).map_err(error)?;
    if lock.try_lock().is_err() {
        return Ok(());
    }
    let program = std::env::current_exe().map_err(error)?;
    // When to try again after a failure, and how long to wait after another one.
    let mut failed: BTreeMap<String, (u64, u64)> = BTreeMap::new();
    loop {
        let waiting: Vec<_> = record::with_work()
            .into_iter()
            .filter(|(work, record)| is_waiting(work, record))
            .map(|(work, _)| work)
            .collect();
        // An update replaced the program: the next one started takes over.
        if waiting.is_empty() || !program.exists() {
            return Ok(());
        }
        for work in waiting {
            // Time goes on while this computer sleeps, so this looks at the clock.
            let due = work.ends.saturating_sub(EARLY);
            let again = failed.get(&work.machine).map_or(0, |(again, _)| *again);
            if now() < due.max(again) {
                continue;
            }
            // A process of its own starts the daemon when needed.
            let moved = tokio::process::Command::new(&program)
                .args(["machine", "hand-over", &work.provider, &work.machine])
                .status()
                .await
                .is_ok_and(|status| status.success());
            if moved {
                failed.remove(&work.machine);
            } else {
                let pause = failed
                    .get(&work.machine)
                    .map_or(30, |(_, pause)| (pause * 2).min(LONGEST_PAUSE));
                failed.insert(work.machine, (now() + pause, pause));
            }
        }
        tokio::time::sleep(POLL).await;
    }
}

/// Move the work of a machine on, if someone or something is busy there.
pub async fn hand_over(
    client: &BcodeClient,
    providers: &[Provider<'_>],
    settings: &Settings,
    provider: &str,
    id: &str,
) -> Result<(), String> {
    let Some((work, mut record)) = record::with_work()
        .into_iter()
        .find(|(work, _)| work.provider == provider && work.machine == id)
    else {
        return Ok(());
    };
    let owner = providers
        .iter()
        .find(|owner| owner.info.provider_id == provider)
        .ok_or_else(|| format!("{provider} is not enabled"))?;
    if let Some(problem) = &owner.info.problem {
        return Err(format!("{provider} is not ready: {problem}"));
    }
    let machines = owner.machines().await?;
    if let Some(machine) = machines.into_iter().find(|machine| machine.id == id) {
        if machine.state != MachineState::Running {
            return Ok(());
        }
        let in_use = match &record.moving {
            Some(before) => before.clone(),
            None => work::in_use(owner, &machine).await?,
        };
        if in_use.is_empty() {
            // Someone may still begin before it ends.
            return Ok(());
        }
        eprintln!("{}: moving on to a new machine", work.name);
        // Noted before anything changes, so that another attempt goes on from here.
        record.moving = Some(in_use);
        record::save(provider, &machine, &record)?;
        work::pause(owner, &machine).await?;
        work::save_now(owner, &machine).await?;
        let (_, config) = settings_of(settings, owner, &machine)?;
        setup::disconnect(&machine, &config).await?;
        owner.delete(id).await?;
    } else if record.moving.is_none() {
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
            return Ok(());
        }
    }
    let arguments = Continue {
        name: work.name,
        ..Continue::default()
    };
    go_on(client, providers, settings, arguments).await
}

/// After a connection ended: wait for the machine that this one's work moves on to. Returns the
/// session that was shown, or nothing when the work does not move on.
pub async fn follow(
    providers: &[Provider<'_>],
    provider: &Provider<'_>,
    machine: &Machine,
) -> Result<Option<Option<SessionId>>, String> {
    let id = &provider.info.provider_id;
    let mut told = false;
    loop {
        match record::load(id, machine) {
            Some(Record {
                moving: Some(InUse { .. }),
                ..
            }) => {
                if !told {
                    eprintln!(
                        "{} reached its time limit. Its work moves on to a new machine, which \
                         opens here when it is ready.",
                        machine.name
                    );
                    told = true;
                }
            }
            Some(_) => return Ok(None),
            // Forgotten once the new one has everything.
            None => {
                let (owner, new) = find(providers, &machine.name).await?;
                if new.id == machine.id {
                    return Ok(None);
                }
                let shown =
                    record::load(&owner.info.provider_id, &new).and_then(|record| record.shown);
                return Ok(Some(shown));
            }
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::AgentConfig;

    #[test]
    fn a_machine_that_takes_over_is_like_the_one_before_it() {
        let record = Record {
            profile: Some("docs".to_owned()),
            with: vec!["tools".to_owned()],
            instructions: vec!["Told on the command line.".to_owned()],
            agent: AgentConfig {
                harness: Some("tool".to_owned()),
                ..AgentConfig::default()
            },
            ..Record::default()
        };
        let work = Work {
            provider: "one".to_owned(),
            ..Work::default()
        };
        let next = like(&record, &work, Continue::default(), "next".to_owned());
        assert_eq!(next.profile, record.profile);
        assert_eq!(next.with, record.with);
        assert_eq!(next.told, record.instructions);
        assert_eq!(next.agent, record.agent);
        assert!(next.task.is_none(), "its sessions go on instead");
        assert_eq!(next.provider.as_deref(), Some("one"));
    }
}

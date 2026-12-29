//! What a machine needs in its life besides being turned on and off: another name, being brought
//! back, copies of its disk, and what became of it.
use crate::{
    choose::{LOOKS_AT_ONCE, Which, at_once, choose},
    cli::{check_name, printable, settings_of, status, unused},
    config::Settings,
    ending::{self, Lost},
    find::{Looked, Purpose, find, look_up, missing},
    look,
    providers::{Provider, Providers},
    record::{self, Claim, Named},
    rest,
    setup::{self, remote_within},
};
use bcode_machine_models::{
    Ability, Ending, Losses, Machine, MachineAmount, MachineState, Snapshot, SnapshotState,
};
use bcode_session_models::current_unix_timestamp_ms;
use clap::Subcommand;
use futures_util::future::{BoxFuture, join_all};
use std::time::{Duration, Instant};

#[derive(Debug, Subcommand)]
pub enum Snapshots {
    /// Show the snapshots of every provider.
    List {
        #[arg(long)]
        json: bool,
    },
    /// Keep a machine's disk as it is now, for as long as you want.
    ///
    /// The snapshot holds everything on it, sign-ins too. `create --snapshot` makes machines of it.
    Save {
        /// The machine.
        machine: String,
        /// What to call the snapshot [default: as the machine].
        name: Option<String>,
        /// Do not ask, should the provider say that something is lost with it.
        #[arg(long, short)]
        yes: bool,
    },
    /// Delete a snapshot. Machines that were created from it stay.
    Delete {
        /// The snapshot, which may follow its provider and a slash.
        name: String,
        /// Do not ask.
        #[arg(long, short)]
        yes: bool,
    },
}

/// Bring back machines that do not answer. One that the user named may answer in part.
pub async fn recover(providers: &Providers<'_>, which: &Which, yes: bool) -> Result<(), String> {
    let broken = [MachineState::Running, MachineState::Failed];
    let chosen = choose(providers, which).await.found()?.rented();
    let mut chosen = chosen.in_state(which, &broken).await;
    if let [one] = &chosen.machines[..]
        && one.named
    {
        // Before somebody is asked about what cannot be done.
        recoverable(one.provider, &one.machine)?;
    }
    let mut looks: Vec<BoxFuture<'_, bool>> = Vec::new();
    for one in &chosen.machines {
        looks.push(Box::pin(async move {
            one.named
                || recoverable(one.provider, &one.machine).is_ok()
                    && (one.machine.state == MachineState::Failed
                        || !answers(one.provider, &one.machine).await)
        }));
    }
    let mut broken = at_once(LOOKS_AT_ONCE, looks).await.into_iter();
    chosen.machines.retain(|_| broken.next().unwrap_or(false));
    if chosen.machines.is_empty() && chosen.problems.is_empty() {
        return Err("every machine answers, so there is none to bring back".to_owned());
    }
    // Those that cannot be brought back fail with their reason later, and lose nothing.
    let able: Vec<_> = (chosen.machines.iter())
        .filter(|one| recoverable(one.provider, &one.machine).is_ok())
        .cloned()
        .collect();
    ending::agree_ending(Ending::Recover, &able, yes).await?;
    chosen
        .each(|provider, machine| {
            Box::pin(async move {
                recoverable(provider, &machine)?;
                let _used =
                    rest::using(&provider.info.provider_id, &machine.id, &machine.name).await;
                let machine = provider.recover(&machine.id).await?;
                Ok(format!("is being brought back, {}", status(&machine)))
            })
        })
        .await
}

/// Whether a machine that should run does what it is told.
async fn answers(provider: &Provider<'_>, machine: &Machine) -> bool {
    let answer = remote_within(provider, machine, "true", look::LIMIT).await;
    provider.leave(&machine.id);
    matches!(answer, Ok((_, None)))
}

/// Fails when there is nothing to bring back, or no way to.
fn recoverable(provider: &Provider<'_>, machine: &Machine) -> Result<(), String> {
    provider.able(Ability::Recover, None)?;
    if machine.state == MachineState::Stopped {
        let name = &machine.name;
        return Err(format!(
            "{name} is {}; turn it on with `bcode machine start {name}`",
            provider.status(machine)
        ));
    }
    Ok(())
}

/// Give a machine another name, at its provider and in what this computer remembers.
pub async fn rename(
    providers: &Providers<'_>,
    settings: &Settings,
    name: &str,
    new: &str,
    yes: bool,
) -> Result<(), String> {
    check_name(new)?;
    let (provider, machine) = find(providers, name).await?;
    provider.able(Ability::Rename, None)?;
    if machine.name == new {
        return Ok(());
    }
    unused(provider, new).await?;
    let words = ("Rename", "renamed");
    ending::agree_told(&[Ability::Rename], words, &[(provider, &machine.name)], yes)?;
    let (_, config) = settings_of(settings, provider, &machine)?;
    // Its record changes places, which a move of its work, or a look at it, must not undo.
    let _stays = stays(provider, &machine).await?;
    let _used = rest::using(&provider.info.provider_id, &machine.id, &machine.name).await;
    let renamed = provider.rename(&machine.id, new).await?;
    let is_known = record::rename(provider, &machine, &renamed)?;
    println!("{}: is now {}", machine.name, renamed.name);
    if let Err(error) = provider.tell_broker(&machine.id, &renamed).await {
        eprintln!(
            "Your auth broker does not know of the new name ({error}). If the broker runs there, or \
             {new} uses it, rename it back to {} and try again.",
            machine.name
        );
    }
    if is_known || renamed.id == machine.id {
        return Ok(());
    }
    // It was never set up to its end, so that nobody could tell later under which name it got
    // access, if it did.
    let Some(access) = record::broker_name(&provider.info.provider_id, &machine) else {
        return Ok(());
    };
    let later = setup::end_access(provider, &access, &config)
        .await
        .map_err(|error| {
            format!(
                "{new} may still have access at the broker as {access}, which could not be ended: \
             {error}"
            )
        })?;
    if let Some(note) = later {
        eprintln!("{new}: {note}");
    }
    Ok(())
}

/// Have the work of a machine stay where it is for as long as this is held. A look at it is soon over,
/// while a move may take minutes.
async fn stays(provider: &Provider<'_>, machine: &Machine) -> Result<Vec<Claim>, String> {
    let began = Instant::now();
    loop {
        if let Some(claims) = record::claim_name(&provider.info.provider_id, machine)? {
            return Ok(claims);
        }
        if began.elapsed() >= MOVES_WITHIN {
            return Err(format!(
                "{0} keeps its name for now, as its work moves to another machine. Try again in a few \
                 minutes; {0} is the new one then",
                machine.name
            ));
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

/// How long a new name waits for a look at the machine.
const MOVES_WITHIN: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 20 });

pub async fn usage(providers: &Providers<'_>, which: &Which) -> Result<(), String> {
    choose(providers, which)
        .await
        .found()?
        .rented()
        .each(|provider, machine| {
            Box::pin(async move {
                let usage = provider.usage(&machine.id).await?;
                let used = amounts(&usage.used);
                Ok(if usage.per_hour.is_empty() {
                    format!("used {used}")
                } else {
                    let each = amounts(&usage.per_hour);
                    format!("used {used}; {each} for each hour that it runs")
                })
            })
        })
        .await
}

pub fn amounts(amounts: &[MachineAmount]) -> String {
    let each = amounts.iter();
    let each: Vec<_> = each
        .map(|one| format!("{:.2} {}", one.amount, one.unit))
        .collect();
    if each.is_empty() {
        "nothing".to_owned()
    } else {
        each.join(", ")
    }
}

/// What the service wrote down about a machine, also about one that ended.
pub async fn logs(providers: &Providers<'_>, name: &str, lines: u32) -> Result<(), String> {
    let (provider, ids) = match look_up(providers, name, Purpose::Use).await? {
        Looked::Found(provider, machine) => (provider, vec![machine.id]),
        Looked::Missing(answers) => {
            let known = record::all_named(Named::new(name))?;
            let mut found: Option<(&Provider<'_>, Vec<String>)> = None;
            for provider in providers.all().await {
                let known = known.iter().filter(|(known, _)| known.is_of(provider));
                let ids: Vec<_> = known.map(|(known, _)| known.id.clone()).collect();
                if !ids.is_empty() {
                    found = Some((provider, ids));
                }
            }
            match found {
                Some(found) => found,
                None => return Err(missing(name, &answers).await),
            }
        }
    };
    let is_alone = ids.len() == 1;
    for id in ids {
        if !is_alone {
            println!("{id}:");
        }
        for line in provider.logs(&id, lines).await? {
            println!("{}", printable(&line));
        }
    }
    Ok(())
}

pub async fn snapshots(providers: &Providers<'_>, command: Snapshots) -> Result<(), String> {
    match command {
        Snapshots::List { json } => list(providers, json).await,
        Snapshots::Save { machine, name, yes } => {
            let (provider, machine) = find(providers, &machine).await?;
            provider.able(Ability::Snapshots, None)?;
            let name = name.unwrap_or_else(|| machine.name.clone());
            check_name(&name)?;
            let words = ("Save", "saved");
            ending::agree_told(
                &[Ability::Snapshots],
                words,
                &[(provider, &machine.name)],
                yes,
            )?;
            eprintln!("{}: saving, which may take minutes", machine.name);
            let saved = provider.save_snapshot(&machine.id, &name).await?;
            println!("{}: {}", printable(&saved.name), printable(&state(&saved)));
            if saved.state == SnapshotState::Failed {
                return Err("the snapshot was not saved".to_owned());
            }
            Ok(())
        }
        Snapshots::Delete { name, yes } => {
            let (provider, snapshot) = snapshot(providers, &name).await?;
            let lost = Lost {
                name: snapshot.name.clone(),
                losses: Losses::default()
                    .and(Some("the copy of the disk with everything on it"))
                    .and(provider.loses(Ability::Snapshots).as_deref()),
            };
            ending::agree_to(("Delete the snapshot", "deleted"), &[lost], yes)?;
            provider.agree(Ability::Snapshots);
            provider.delete_snapshot(&snapshot.name).await?;
            println!("{}: deleted", printable(&snapshot.name));
            Ok(())
        }
    }
}

/// The snapshots of every provider that keeps some, and why others' are missing.
pub async fn all<'b, 'a>(
    providers: &'b Providers<'a>,
) -> (Vec<(&'b Provider<'a>, Snapshot)>, Vec<String>) {
    let keep = providers.all().await.into_iter();
    let keep: Vec<_> = keep
        .filter(|provider| {
            provider.problem().is_none() && provider.offered().can(Ability::Snapshots)
        })
        .collect();
    let lists = join_all(keep.iter().map(|provider| provider.snapshots())).await;
    let mut found = Vec::new();
    let mut problems = Vec::new();
    for (provider, list) in keep.into_iter().zip(lists) {
        match list {
            Ok(list) => found.extend(list.into_iter().map(|one| (provider, one))),
            Err(problem) => problems.push(problem),
        }
    }
    (found, problems)
}

/// The only snapshot of this name.
pub async fn snapshot<'b, 'a>(
    providers: &'b Providers<'a>,
    name: &str,
) -> Result<(&'b Provider<'a>, Snapshot), String> {
    let named = Named::new(name);
    let (mut found, problems) = all(providers).await;
    found.retain(|(provider, one)| named.is(&provider.info.provider_id, &one.name));
    if found.len() > 1 {
        return Err(format!(
            "several providers have a snapshot called {name}; write PROVIDER/{name}"
        ));
    }
    found.pop().ok_or_else(|| {
        let missing = format!("there is no snapshot called {name}");
        let lines = std::iter::once(missing).chain(problems);
        lines.collect::<Vec<_>>().join("\n")
    })
}

async fn list(providers: &Providers<'_>, json: bool) -> Result<(), String> {
    let (found, problems) = all(providers).await;
    if json {
        let found: Vec<_> = found
            .iter()
            .map(|(provider, one)| {
                serde_json::json!({"provider": provider.info.provider_id, "snapshot": one})
            })
            .collect();
        let text = serde_json::to_string_pretty(&found).map_err(|error| error.to_string())?;
        println!("{text}");
    } else {
        for (provider, one) in found {
            println!(
                "{}\t{}\t{}",
                printable(&one.name),
                provider.info.provider_id,
                printable(&state(&one))
            );
        }
    }
    if problems.is_empty() {
        Ok(())
    } else {
        Err(problems.join("\n"))
    }
}

pub fn state(snapshot: &Snapshot) -> String {
    let mut words = vec![
        match snapshot.state {
            SnapshotState::Saving => "still being saved",
            SnapshotState::Ready => "saved",
            SnapshotState::Failed => "failed",
        }
        .to_owned(),
    ];
    words.extend(snapshot.detail.clone());
    if let Some(made_at) = snapshot.made_at {
        let hours = (current_unix_timestamp_ms() / 1000).saturating_sub(made_at) / 3600;
        words.push(match hours {
            0..48 => format!("{hours} hours ago"),
            _ => format!("{} days ago", hours / 24),
        });
    }
    if let Some(bytes) = snapshot.bytes {
        words.push(format!("{} MB", bytes / 1_000_000));
    }
    words.join(", ")
}

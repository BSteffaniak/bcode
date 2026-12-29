//! One sign-in for all of the user's private machines, taken from the one on which it was made.
//!
//! It is off until the user says yes. Then this computer keeps the file of the agent, which only its
//! user can read, and it is copied to machines by the same rules as a sign-in of this computer. Its
//! text comes from a machine, so that the plugin of the agent has to know it before it is kept.
use super::{
    consent,
    found::{Found, is_name},
    packing::{self, Private},
    place,
    rules::Way,
    there::exits_with,
};
use crate::{
    claude::write_private,
    cli::printable,
    credentials::Secret,
    ending, find,
    providers::{Provider, Providers},
    record,
    setup::{login, remote_within},
};
use bcode_machine_models::{
    Machine, MachineState,
    agent::{FoundSignIn, PackRequest, SignInOffer, SignInWay},
    agent_share::SignInShare,
};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeSet, io::ErrorKind, path::Path, path::PathBuf, time::Duration};

/// The name of the file for `pack`.
const PACKED: &str = "shared";
/// Around an answer, as a login shell may print something too.
const BEGIN: &str = "--- shared sign-in: ";
const END: &str = "--- end of the sign-in ---";
/// How long a machine may take to send the file.
const LIMIT: Duration = Duration::from_secs(20);
/// The most that is ever taken, whatever a plugin says.
const MOST: u64 = 256 * 1024;

/// What is known here of one.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Shared {
    /// The user was not asked.
    #[default]
    Never,
    /// This computer keeps it for machines.
    Kept,
    /// The user does not want that, or not any more.
    Refused,
}

/// What this computer keeps. It has no `Debug`, as it holds the secret.
#[derive(Deserialize, Serialize)]
struct Kept {
    /// The plugin that it is for.
    plugin: String,
    /// What the user was told of it.
    risk: String,
    /// Absent when the user does not want it.
    text: Option<String>,
}

fn file(name: &str) -> PathBuf {
    let directory = record::directory().join("credentials");
    directory.join(format!("shared-{name}.json"))
}

fn read(name: &str) -> Result<Option<Kept>, String> {
    let path = file(name);
    match std::fs::read(&path) {
        Ok(text) => serde_json::from_slice(&text)
            .map(Some)
            // Without the reason, which may quote it.
            .map_err(|_| format!("{} is damaged", path.display())),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!("{}: {error}", path.display())),
    }
}

fn write(name: &str, kept: &Kept) -> Result<(), String> {
    let text = serde_json::to_string(kept).map_err(|_| "it cannot be saved".to_owned())?;
    let path = file(name);
    write_private(&path, &text).map_err(|error| format!("{}: {error}", path.display()))
}

/// Have a sign-in tell that it can be copied, if this computer keeps it.
///
/// # Errors
/// When that is not known.
pub fn apply(plugin: &str, told: &mut FoundSignIn) -> Result<Shared, String> {
    let Some(kept) = read(&told.name)?.filter(|kept| kept.plugin == plugin) else {
        return Ok(Shared::Never);
    };
    let Some(text) = &kept.text else {
        return Ok(Shared::Refused);
    };
    told.fingerprint = Some(Secret::new(text).fingerprint());
    told.ways.retain(|offer| offer.way != SignInWay::Copy);
    told.ways.push(SignInOffer {
        way: SignInWay::Copy,
        risk: Some(kept.risk),
        exclusive: false,
        missing: None,
        fix: None,
        credential: None,
    });
    Ok(Shared::Kept)
}

/// Put the one that is kept where its plugin packs it from.
///
/// # Errors
/// When there is none, or it cannot be written.
pub fn put(name: &str, directory: &Path) -> Result<(), String> {
    let kept = read(name)?.and_then(|kept| kept.text);
    put_text(&kept.ok_or("it is not kept here any more")?, directory)
}

fn put_text(text: &str, directory: &Path) -> Result<(), String> {
    write_private(&directory.join(PACKED), text)
        .map_err(|error| format!("could not write a private file: {error}"))
}

/// Whether this computer keeps it for machines.
pub fn is_kept(name: &str) -> bool {
    read(name).is_ok_and(|kept| kept.is_some_and(|kept| kept.text.is_some()))
}

/// Whether no machine should have it from here any more.
pub fn is_refused(name: &str) -> bool {
    read(name).is_ok_and(|kept| kept.is_some_and(|kept| kept.text.is_none()))
}

/// The command that says yes later.
fn command(machine: &str, name: &str) -> String {
    format!("bcode machine sign-in {machine} {name} --share")
}

/// Ask whether the user's other private machines may use the sign-in that was just made on this one,
/// and keep it then. It is asked once, unless it is `wanted`.
///
/// # Errors
/// When it is wanted and cannot be used elsewhere, or when it could not be kept.
pub async fn offer(
    provider: &Provider<'_>,
    machine: &Machine,
    found: &Found,
    is_private: bool,
    wanted: bool,
) -> Result<(), String> {
    let (name, title) = (&machine.name, &found.told.title);
    let Some(share) = found.share(provider).await? else {
        return refuse(wanted, format!("{title} cannot be used on other machines"));
    };
    if !is_private {
        let why = "others may get at it, so what is made there is used on no other machine";
        return refuse(wanted, format!("{name}: {why}"));
    }
    let before = read(&found.told.name)?;
    let is_kept = before.as_ref().is_some_and(|kept| kept.text.is_some());
    if before.is_some() && !is_kept && !wanted {
        return Ok(());
    }
    // An old file may lie beside the one that is used.
    if let Some(in_file) = found.in_file(provider).await?
        && exits_with(provider, machine, &in_file).await? != "0"
    {
        eprintln!(
            "{name}: it is not certain that {title} is used from its file there, as when a password store \
             has another one. So nothing is shared with other machines"
        );
        return Ok(());
    }
    let (instead, whose) = if is_kept {
        (
            ", in the place of the one that they share now",
            " Bcode cannot tell whether it is of the same account.",
        )
    } else {
        ("", "")
    };
    let question = format!(
        "{name}: may your other private machines use this sign-in too{instead}? Whoever gets at one of \
         them can then use it until it is ended. {}.{whose}",
        share.risk
    );
    let mut kept = Kept {
        plugin: found.plugin().to_owned(),
        risk: share.risk.clone(),
        text: None,
    };
    if !ending::decide(&question, false)? {
        if !is_kept {
            write(&found.told.name, &kept)?;
        }
        eprintln!(
            "{name}: it stays there. `{}` asks again",
            command(name, &found.told.name)
        );
        return Ok(());
    }
    let Some(text) = fetch(provider, machine, &share).await? else {
        eprintln!(
            "{name}: {title} is not in a file there, as when a password store has it, so it cannot be \
             used on other machines. Nothing else changes"
        );
        return Ok(());
    };
    knows(provider, found, &text).await?;
    kept.text = Some(text);
    write(&found.told.name, &kept)?;
    // That was the question.
    consent::allow([found.told.name.clone()])?;
    eprintln!(
        "{name}: your other private machines get it when they are used next. `bcode accounts forget {}` \
         takes it back",
        found.told.name
    );
    Ok(())
}

fn refuse(wanted: bool, why: String) -> Result<(), String> {
    if wanted { Err(why) } else { Ok(()) }
}

/// Read the file on the machine, if it is there.
async fn fetch(
    provider: &Provider<'_>,
    machine: &Machine,
    share: &SignInShare,
) -> Result<Option<String>, String> {
    let most = share.most.min(MOST);
    let command = format!(
        "f=\"{}\"\n\
         if [ ! -e \"$f\" ] && [ ! -L \"$f\" ]; then s=none\n\
         elif [ -L \"$f\" ] || [ ! -f \"$f\" ] || [ ! -O \"$f\" ] || [ \"$(wc -c <\"$f\")\" -gt {most} ]\n\
         then s=other\n\
         else s=file; fi\n\
         echo \"{BEGIN}$s\"\n\
         if [ $s = file ]; then head -c {} \"$f\"; fi\n\
         echo; echo '{END}'",
        share.file,
        most + 1
    );
    let (answer, problem) = remote_within(provider, machine, &login(&command), LIMIT).await?;
    let unexpected = || problem.unwrap_or_else(|| "unexpected output from the machine".to_owned());
    let (_, answer) = answer.split_once(BEGIN).ok_or_else(unexpected)?;
    let text = answer.rsplit_once(END).and_then(|(text, _)| {
        let (state, text) = text.split_once('\n')?;
        Some((state.trim(), text.strip_suffix('\n')?))
    });
    match text {
        Some(("none", _)) => Ok(None),
        Some(("file", text)) if text.len() as u64 <= most => Ok(Some(text.to_owned())),
        _ => Err(format!(
            "{}: what is in the place of the sign-in there is no file of yours that can be one, so it \
             was not taken",
            machine.name
        )),
    }
}

/// Have the plugin tell whether this is what its agent writes.
async fn knows(provider: &Provider<'_>, found: &Found, text: &str) -> Result<(), String> {
    let directory = Private::new().map_err(|error| error.to_string())?;
    put_text(text, directory.path())?;
    let request = PackRequest {
        name: found.told.name.clone(),
        way: SignInWay::Copy,
        directory: directory.path().display().to_string(),
        broker: None,
    };
    let packed = found.pack(provider.sign_ins().0, request).await;
    packed
        .map(drop)
        .map_err(|error| format!("it was not kept: {error}"))
}

/// `bcode accounts forget`: keep it no longer, and take the copies off the machines that run. The
/// others lose theirs when they are used next.
///
/// # Errors
/// When none was kept, or when a machine that runs or cannot be asked for may still have it.
pub async fn forget(providers: &Providers<'_>, name: &str) -> Result<(), String> {
    let nothing = || {
        format!(
            "no sign-in called {} was made on a machine and kept for the others",
            printable(name)
        )
    };
    if !is_name(name) || !file(name).exists() {
        return Err(nothing());
    }
    // One that is damaged goes as well.
    let before = read(name).ok().flatten();
    let kept = Kept {
        plugin: before.map_or_else(String::new, |kept| kept.plugin),
        risk: String::new(),
        text: None,
    };
    write(name, &kept)?;
    consent::forbid(name)?;
    // A command that was killed may have left one where it was packed.
    let mut failed = match packing::sweep() {
        Ok((_, stays)) => stays,
        Err(error) => vec![error.to_string()],
    };
    for error in &mut failed {
        *error = format!("a private file of this computer may still have it: {error}");
    }
    println!("{name} is not kept here any more. It stays valid until you end it at its service");
    // Also those whose name nobody noted.
    let mut have: Vec<_> = record::all_still_there()
        .into_iter()
        .filter(|(_, record)| {
            let placed = record.sign_ins.get(name);
            placed.is_some_and(|placed| placed.way == Some(Way::Copy))
        })
        .collect();
    if !have.is_empty() {
        println!("A snapshot of a machine that had it still has it");
    }
    let answers = find::asked(providers).await;
    for problem in answers.problems() {
        eprintln!("{problem}");
    }
    let mut later = BTreeSet::new();
    for (provider, machine) in &answers.machines {
        let has = |(known, _): &(record::Known, _)| known.is_of(provider) && known.id == machine.id;
        let Some(at) = have.iter().position(has) else {
            continue;
        };
        let (_, mut record) = have.remove(at);
        if machine.state != MachineState::Running || provider.is_asleep(machine) {
            later.insert(printable(&machine.name));
            continue;
        }
        let removed = match place::remove(provider, machine, name).await {
            Ok(taken) => {
                record::note_sign_in(provider, machine, &mut record, name, None).map(|()| taken)
            }
            Err(error) => Err(error),
        };
        match removed {
            Ok(taken) => println!("{}: {}", machine.name, taken.told(name)),
            Err(error) => failed.push(format!(
                "{}: {name} may still be there: {error}",
                machine.name
            )),
        }
        provider.leave(&machine.id);
    }
    let (gone, unknown): (Vec<_>, Vec<_>) = have.iter().partition(|(known, _)| {
        let mut asked = answers.providers.iter();
        asked.any(|provider| known.is_of(provider) && answers.is_whole(provider))
    });
    let names = |these: &[&(record::Known, record::Record)]| {
        let names = these.iter();
        let names = names.map(|(known, record)| record.its_name().unwrap_or(&known.id));
        names.map(printable).collect::<BTreeSet<_>>()
    };
    let joined = |names: BTreeSet<String>| names.into_iter().collect::<Vec<_>>().join(", ");
    if !later.is_empty() {
        println!(
            "These do not run, and lose it when they are used next: {}",
            joined(later)
        );
    }
    if !gone.is_empty() {
        println!("These are not there any more: {}", joined(names(&gone)));
    }
    if !unknown.is_empty() {
        failed.push(format!(
            "These could not be asked and may still have it: {}. Run `bcode accounts forget {name}` again \
             when their providers answer",
            joined(names(&unknown))
        ));
    }
    if failed.is_empty() {
        Ok(())
    } else {
        Err(failed.join("\n"))
    }
}

#[cfg(all(test, unix))]
#[path = "shared_tests.rs"]
mod tests;

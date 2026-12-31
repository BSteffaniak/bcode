//! Signing in on a machine itself, where a sign-in cannot be brought there.
//!
//! The user signs in at the agent's own program there, in this terminal. Nothing here reads what that
//! shows or what is typed, and nothing is noted of it: it is the user's, so that it is neither replaced
//! nor taken back, and only the machine knows whether somebody is signed in.
use super::{
    bring::{self, install},
    found::{self, Found},
    place,
    plan::Planned,
    rules::Way,
    shared,
};
use crate::{
    cli::{connect_with, printable, printable_lines},
    config::Settings,
    ending,
    find::find,
    held::limits_of,
    placement::going::For,
    providers::{Provider, Providers},
    record,
    rest::{self, keep_running},
    setup::{login, remote_within},
};
use bcode_machine_models::Machine;
use std::{process::Stdio, time::Duration};

/// Separates an answer from what a login shell prints first.
const MARK: &str = "--- signed in: ";
/// How long a machine may take to say whether somebody is signed in.
const LIMIT: Duration = Duration::from_secs(20);

/// What a machine says of a sign-in that is made there.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Signed {
    In,
    Out,
    /// Its plugin has no check, or the program there does not say, as one that is missing.
    Unknown,
}

/// One that nobody made there yet.
#[derive(Clone, Debug)]
pub struct ToOffer {
    pub found: Found,
    /// What it is and why it is not brought there.
    pub lacks: String,
    /// The file there that is somebody's own and in the place of the one that machines share.
    pub own: Option<String>,
    /// Whether nobody but the user can get at the machine.
    pub is_private: bool,
}

/// What `bcode machine sign-in` is told.
#[derive(Debug, clap::Args)]
pub struct SigningIn {
    pub name: String,
    /// The agent, such as `codex`, or the sign-in as `bcode accounts` shows it.
    pub agent: String,
    /// Also ask whether your other private machines may use that sign-in, whatever you said before.
    /// Whoever gets at one of them can then use it until it is ended.
    #[arg(long)]
    pub share: bool,
}

/// The command of this computer that signs in on a machine.
pub fn command(machine: &str, sign_in: &str) -> String {
    format!("bcode machine sign-in {machine} {sign_in}")
}

/// Ask the machine whether somebody is signed in there.
///
/// # Errors
/// When it or the plugin does not answer.
pub async fn signed(
    provider: &Provider<'_>,
    machine: &Machine,
    found: &Found,
) -> Result<Signed, String> {
    let Some(check) = found.check(provider).await? else {
        return Ok(Signed::Unknown);
    };
    Ok(match &*exits_with(provider, machine, &check).await? {
        "0" => Signed::In,
        "1" => Signed::Out,
        _ => Signed::Unknown,
    })
}

/// What a script of a plugin exits with on the machine.
///
/// # Errors
/// When the machine does not answer.
pub async fn exits_with(
    provider: &Provider<'_>,
    machine: &Machine,
    script: &str,
) -> Result<String, String> {
    let command = format!("(\n{script}\n) >/dev/null 2>&1 </dev/null; echo '{MARK}'\"$?\"");
    let (answer, problem) = remote_within(provider, machine, &login(&command), LIMIT).await?;
    if let Some(problem) = problem {
        return Err(problem);
    }
    let status = answer.rsplit_once(MARK);
    status
        .map(|(_, status)| status.trim().to_owned())
        .ok_or_else(|| "unexpected output from the machine".to_owned())
}

/// Run the agent's own sign-in on the machine, with this terminal.
///
/// # Errors
/// When nobody is signed in afterwards, with the command that tries it again.
async fn sign_in(provider: &Provider<'_>, machine: &Machine, found: &Found) -> Result<(), String> {
    let told = &found.told;
    let there = told.sign_in_there.as_deref().unwrap_or_default();
    // What `create` prints for scripts stays apart from what the program there shows.
    let output = Stdio::from(std::io::stderr());
    let command_there = login(there);
    let reached_for = For::Moment;
    let ended = connect_with(
        provider,
        machine,
        true,
        Some(&command_there),
        reached_for,
        output,
    );
    let ended = Box::pin(ended).await;
    let is_in = match signed(provider, machine, found).await {
        Ok(Signed::In) => {
            if let Err(error) = is_theirs_now(provider, machine, &told.name).await {
                eprintln!("{}: {error}", machine.name);
            }
            true
        }
        Ok(Signed::Out) => false,
        // Only the program itself can tell.
        Ok(Signed::Unknown) | Err(_) => ended.is_ok(),
    };
    if is_in {
        eprintln!("{}: signed in ({})", machine.name, told.title);
        return Ok(());
    }
    let why = ended.map_or_else(|why| format!(": {why}"), |()| String::new());
    Err(format!(
        "{}: nobody was signed in ({}){why}. Try again with `{}`",
        machine.name,
        told.title,
        command(&machine.name, &told.name)
    ))
}

/// Note that what a machine had of a sign-in from here is somebody's own there now.
async fn is_theirs_now(
    provider: &Provider<'_>,
    machine: &Machine,
    name: &str,
) -> Result<(), String> {
    let Some(mut record) = record::load(&provider.info.provider_id, machine) else {
        return Ok(());
    };
    let placed = record.sign_ins.get(name);
    if placed.is_none_or(|placed| placed.way != Some(Way::Copy)) {
        return Ok(());
    }
    place::let_go(provider, machine, name).await?;
    record::note_sign_in(provider, machine, &mut record, name, None)
}

/// Ask whether the sign-in that machines share takes the place of the machine's own, in the file `own`,
/// which does not work any more. Returns whether somebody is signed in with it then.
async fn replace(
    provider: &Provider<'_>,
    machine: &Machine,
    found: &Found,
    own: &str,
) -> Result<bool, String> {
    let name = &machine.name;
    let question = format!(
        "{name}: use the one that your private machines share there, in the place of its own? The old \
         file stays beside it, as {}.before-bcode",
        printable(own)
    );
    if !ending::decide(&question, true)? {
        return Ok(false);
    }
    let mut record = record::load(&provider.info.provider_id, machine).unwrap_or_default();
    let aside = place::set_aside(provider, machine, own).await?;
    let planned = Planned {
        found: found.clone(),
        way: Way::Copy,
        broker: None,
    };
    if let Err(error) = bring::give(provider, machine, &mut record, &planned).await {
        let back = place::put_back(provider, machine, &aside, own).await;
        return Err(match back {
            Ok(()) => format!("{error}. Its own file is in its place again"),
            Err(_) => format!("{error}. Its own file is now {}", printable(&aside)),
        });
    }
    let is_in = signed(provider, machine, found).await? == Signed::In;
    if is_in {
        eprintln!("{name}: signed in ({})", found.told.title);
    } else {
        eprintln!("{name}: that one does not work there either");
    }
    Ok(is_in)
}

/// Offer the sign-ins that bringing this machine up to date found missing there. Only a command that
/// offers them has any.
///
/// # Errors
/// When the user wanted to sign in and nobody is signed in now, or when they did not say.
pub async fn offer(provider: &Provider<'_>, machine: &Machine) -> Result<(), String> {
    let name = &machine.name;
    for one in provider.take_to_offer(&machine.id).into_values() {
        let ToOffer { found, lacks, .. } = &one;
        let told = &found.told;
        eprintln!("{name}: {}", printable_lines(lacks));
        if let Some(own) = &one.own {
            match replace(provider, machine, found, own).await {
                Ok(true) => continue,
                Ok(false) => {}
                Err(error) => eprintln!("{name}: {error}"),
            }
        }
        let there = told.sign_in_there.as_deref().unwrap_or_default();
        let question = format!(
            "{name}: sign in there now? That is needed once for this machine, and runs `{there}` \
             there, in this terminal"
        );
        if ending::decide(&question, true)? {
            sign_in(provider, machine, found).await?;
            // The machine is of use without that.
            let shared = shared::offer(provider, machine, found, one.is_private, false);
            if let Err(error) = shared.await {
                eprintln!("{name}: {error}");
            }
            continue;
        }
        if let Some(mut record) = record::load(&provider.info.provider_id, machine) {
            record.not_there.insert(told.name.clone());
            // They are only asked again then.
            if let Err(error) = record::save(provider, machine, &record) {
                eprintln!("{name}: {error}");
            }
        }
        eprintln!(
            "{name}: nobody is signed in there. `{}` does that later",
            command(name, &told.name)
        );
    }
    Ok(())
}

/// The same for a machine that is of use without it.
pub async fn offer_beside(provider: &Provider<'_>, machine: &Machine) {
    if let Err(error) = offer(provider, machine).await {
        eprintln!("{error}");
    }
}

/// `bcode machine sign-in`: sign in on one machine, for an agent or by the name of the sign-in. With
/// `share`, ask whether the user's other private machines may use it, whatever they said before.
///
/// # Errors
/// When there is no such sign-in or no user, or when nobody is signed in afterwards.
pub async fn run(
    providers: &Providers<'_>,
    settings: &Settings,
    options: SigningIn,
) -> Result<(), String> {
    let SigningIn { name, agent, share } = options;
    // An agent's commands have a terminal too, and it would read the code.
    if !providers.lets_sign_in {
        return Err(format!(
            "only you can sign in there, so run `{}` in a terminal of your own",
            command(&name, &agent)
        ));
    }
    let (provider, machine) = find(providers, &name).await?;
    let (host, plugins) = providers.sign_ins();
    let all = found::ask(host, plugins).await;
    let found = all.made_there(&agent)?;
    provider.gives_terminals()?;
    rest::start_if_stopping(provider, &machine).await?;
    let (_used, machine) = keep_running(provider, &machine, For::Moment).await?;
    let harnesses = found.told.harnesses.iter();
    for program in harnesses.filter_map(|harness| all.program(harness)) {
        install(provider, &machine, program).await?;
    }
    let is_private = match limits_of(settings, provider, &machine).await {
        Ok(limits) => limits.is_private(),
        Err(error) if share => return Err(error),
        Err(_) => false,
    };
    let elsewhere = shared::offer(provider, &machine, found, is_private, share);
    // A machine that does not say so is no reason not to sign in.
    if signed(provider, &machine, found).await == Ok(Signed::In) {
        if share {
            return elsewhere.await;
        }
        let there = found.told.sign_in_there.as_deref().unwrap_or_default();
        println!(
            "{0}: somebody is signed in there already ({1}). For another account, run `{there}` in \
             `bcode machine shell {0}`",
            machine.name, found.told.title
        );
        return Ok(());
    }
    sign_in(provider, &machine, found).await?;
    match elsewhere.await {
        // The machine is of use without that.
        Err(error) if !share => eprintln!("{}: {error}", machine.name),
        done => return done,
    }
    Ok(())
}

/// Make sure that nobody is signed in on a machine that others are copied from.
///
/// # Errors
/// When somebody is, or when a plugin or the machine does not answer. Of what else cannot be told, the
/// user is.
pub async fn none_is_in(provider: &Provider<'_>, machine: &Machine) -> Result<(), String> {
    check_after_sign_out(provider, machine, false).await
}

/// After setup has removed shared credentials, require proof that every sign-in that
/// can also be made on the machine itself is signed out before publishing a layer.
pub async fn ready_to_publish(provider: &Provider<'_>, machine: &Machine) -> Result<(), String> {
    place::check_removed(provider, machine).await?;
    check_after_sign_out(provider, machine, true).await
}

async fn check_after_sign_out(
    provider: &Provider<'_>,
    machine: &Machine,
    publishing: bool,
) -> Result<(), String> {
    let (host, plugins) = provider.sign_ins();
    let all = found::ask(host, plugins).await;
    if !all.problems.is_empty() {
        return Err(all.problems.join("; "));
    }
    let (mut still, mut untold) = (Vec::new(), Vec::new());
    for found in all.sign_ins {
        // The check contract covers sign-ins made there, not local accounts. A sign-in
        // that also supports sharing still needs its check, regardless of the chosen way.
        if found.told.sign_in_there.is_none() {
            continue;
        }
        match signed(provider, machine, &found).await? {
            Signed::In => still.push(found.told.title),
            Signed::Out => {}
            Signed::Unknown => untold.push(found.told.title),
        }
    }
    if publishing && !untold.is_empty() {
        return Err(format!(
            "could not confirm sign-out on {}: {}",
            machine.name,
            untold.join(", ")
        ));
    }
    if !untold.is_empty() {
        eprintln!(
            "{}: it could not be told whether somebody signed in there: {}. Whoever did has to sign out",
            machine.name,
            untold.join(", ")
        );
    }
    if still.is_empty() {
        return Ok(());
    }
    Err(format!(
        "somebody signed in there ({}). Sign out there too, as in `bcode machine shell {}`, and \
         continue with the same command",
        still.join(", "),
        machine.name
    ))
}

#[cfg(all(test, unix))]
#[path = "there_tests.rs"]
mod tests;

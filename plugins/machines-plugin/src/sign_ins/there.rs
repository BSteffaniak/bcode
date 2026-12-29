//! Signing in on a machine itself, where a sign-in cannot be brought there.
//!
//! The user signs in at the agent's own program there, in this terminal. Nothing here reads what that
//! shows or what is typed, and nothing is noted of it: it is the user's, so that it is neither replaced
//! nor taken back, and only the machine knows whether somebody is signed in.
use super::{
    bring::install,
    found::{self, Found},
};
use crate::{
    cli::{connect_with, printable_lines},
    ending,
    find::find,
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
    let command = format!("(\n{check}\n) >/dev/null 2>&1 </dev/null; echo '{MARK}'\"$?\"");
    let (answer, problem) = remote_within(provider, machine, &login(&command), LIMIT).await?;
    match answer.rsplit_once(MARK).map(|(_, status)| status.trim()) {
        Some("0") => Ok(Signed::In),
        Some("1") => Ok(Signed::Out),
        Some(_) => Ok(Signed::Unknown),
        None => Err(problem.unwrap_or_else(|| "unexpected output from the machine".to_owned())),
    }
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
        Ok(Signed::In) => true,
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

/// Offer the sign-ins that bringing this machine up to date found missing there. Only a command that
/// offers them has any.
///
/// # Errors
/// When the user wanted to sign in and nobody is signed in now, or when they did not say.
pub async fn offer(provider: &Provider<'_>, machine: &Machine) -> Result<(), String> {
    let name = &machine.name;
    for ToOffer { found, lacks } in provider.take_to_offer(&machine.id).into_values() {
        let told = &found.told;
        eprintln!("{name}: {}", printable_lines(&lacks));
        let there = told.sign_in_there.as_deref().unwrap_or_default();
        let question = format!(
            "{name}: sign in there now? That is needed once for this machine, and runs `{there}` \
             there, in this terminal"
        );
        if ending::confirm_usual(&question)? {
            sign_in(provider, machine, &found).await?;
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

/// `bcode machine sign-in`: sign in on one machine, for an agent or by the name of the sign-in.
///
/// # Errors
/// When there is no such sign-in or no user, or when nobody is signed in afterwards.
pub async fn run(providers: &Providers<'_>, name: &str, which: &str) -> Result<(), String> {
    // An agent's commands have a terminal too, and it would read the code.
    if !providers.lets_sign_in {
        return Err(format!(
            "only you can sign in there, so run `{}` in a terminal of your own",
            command(name, which)
        ));
    }
    let (provider, machine) = find(providers, name).await?;
    let (host, plugins) = providers.sign_ins();
    let all = found::ask(host, plugins).await;
    let found = all.made_there(which)?;
    provider.gives_terminals()?;
    rest::start_if_stopping(provider, &machine).await?;
    let (_used, machine) = keep_running(provider, &machine, For::Moment).await?;
    let harnesses = found.told.harnesses.iter();
    for program in harnesses.filter_map(|harness| all.program(harness)) {
        install(provider, &machine, program).await?;
    }
    // A machine that does not say so is no reason not to sign in.
    if signed(provider, &machine, found).await == Ok(Signed::In) {
        let there = found.told.sign_in_there.as_deref().unwrap_or_default();
        println!(
            "{0}: somebody is signed in there already ({1}). For another account, run `{there}` in \
             `bcode machine shell {0}`",
            machine.name, found.told.title
        );
        return Ok(());
    }
    sign_in(provider, &machine, found).await
}

/// Make sure that nobody is signed in on a machine that others are copied from.
///
/// # Errors
/// When somebody is, or when a plugin or the machine does not answer. Of what else cannot be told, the
/// user is.
pub async fn none_is_in(provider: &Provider<'_>, machine: &Machine) -> Result<(), String> {
    let (host, plugins) = provider.sign_ins();
    let all = found::ask(host, plugins).await;
    if !all.problems.is_empty() {
        return Err(all.problems.join("; "));
    }
    let (mut still, mut untold) = (Vec::new(), Vec::new());
    for found in all.sign_ins {
        match signed(provider, machine, &found).await? {
            Signed::In => still.push(found.told.title),
            Signed::Out => {}
            Signed::Unknown => untold.push(found.told.title),
        }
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

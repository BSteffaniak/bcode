//! The credentials that this computer made for machines: which there are, who has them, and how one is
//! replaced or ended.
//!
//! The plugin that owns a service makes, checks and ends its kind of credential, through
//! `machine-credential/v1`. This keeps them, gives them to machines and remembers which machine has
//! which. A secret goes to a plugin as the path of a private file, and nowhere else.
mod ledger;
mod placed;

use crate::{
    choose::{AT_ONCE, One, at_once},
    cli::{now, printable, printable_lines},
    ending::{self, Lost},
    look,
    overview::look_at,
    providers::{DESCRIBE_LIMIT, Host, Provider, Providers, call},
    record::Record,
    setup,
};
use bcode_machine_models::{
    Ending, Losses, Machine, MachineProviderInfo,
    credential::{
        CredentialCheck, CredentialCheckRequest, CredentialCreateRequest, CredentialEnd,
        CredentialKind, CredentialProgram, CredentialRevokeRequest, CredentialRevoked,
        CredentialStanding, CredentialSteps, client as api,
    },
};
use clap::{Args, Subcommand};
use futures_util::future::BoxFuture;
use ledger::{Entry, How};
pub use placed::Secret;
use placed::{Has, Holder, Standing, Swapped, survey, swap};
pub use placed::{Slot, given, giving, has_copy, is_from_here};
use serde::Serialize;
use std::{
    collections::BTreeSet,
    io::{IsTerminal as _, Write as _},
    process::Stdio,
    time::{Duration, SystemTime},
};
use tokio::process::Command;

/// How long signing in on a machine may take to try.
const TRY_LIMIT: Duration = Duration::from_mins(3);
/// Precedes the exit status of that.
const TRIED: &str = "--- tried: ";
/// The option for the panel, which covers what was said once the command has ended.
#[cfg(feature = "tui")]
pub const THEN_WAIT: &str = "--then-wait";
/// What is said of a machine where a credential is held back.
const NONE_THERE: &str =
    "lost its old one and gets none, because something speaks against credentials there";
/// From when on a machine's user is told that a credential ends.
const SOON: u64 = 14 * 86_400;

#[derive(Debug, Args)]
#[command(args_conflicts_with_subcommands = true)]
pub struct Arguments {
    #[arg(long)]
    json: bool,
    /// Also ask the services whether each can be used now. That may use a little of a plan.
    #[arg(long)]
    check: bool,
    #[command(subcommand)]
    action: Option<Action>,
}

#[derive(Debug, Subcommand)]
enum Action {
    /// Give the credential that is in use to the machines that have an older one.
    ///
    /// It is tested first. One that cannot be used now is only given after a question. The older
    /// ones stay valid. Stopped machines get it when they start.
    Give {
        /// Its kind, as `bcode machine credentials` shows it.
        kind: String,
        /// Do not ask, also when it cannot be used now.
        #[arg(long, short)]
        yes: bool,
        /// Wait until somebody has read the result. For programs whose terminal closes then.
        #[arg(long, hide = true)]
        then_wait: bool,
    },
    /// Make a new credential, give it to the machines that have the old one, and end the old one.
    ///
    /// The old one is only ended when the new one works on every running machine that had it. When
    /// that is not so yet, the same command goes on later. Stopped machines get the new one when
    /// they start.
    Replace {
        /// Its kind, as `bcode machine credentials` shows it.
        kind: String,
        /// Do not ask before the old one is ended.
        #[arg(long, short)]
        yes: bool,
        /// Wait until somebody has read the result. For programs whose terminal closes then.
        #[arg(long, hide = true)]
        then_wait: bool,
    },
    /// End a credential at its service at once, as when somebody else may have seen it.
    ///
    /// Then it is deleted here and on every machine that can be reached. It cannot be brought back.
    Revoke {
        /// Its kind or its fingerprint, as `bcode machine credentials` shows them.
        #[arg(value_name = "KIND")]
        which: String,
        /// Do not ask, whatever stops working.
        #[arg(long, short)]
        yes: bool,
        /// You ended it on the page of its service.
        #[arg(long)]
        done: bool,
    },
}

pub async fn run(providers: &Providers<'_>, arguments: Arguments) -> Result<(), String> {
    match arguments.action {
        None => show(providers, arguments.json, arguments.check).await,
        Some(Action::Give {
            kind,
            yes,
            then_wait,
        }) => read_by_user(give(providers, &kind, yes).await, then_wait),
        Some(Action::Replace {
            kind,
            yes,
            then_wait,
        }) => {
            let done = replace(providers, &kind, yes, &|kind| Box::pin(obtain(kind))).await;
            read_by_user(done, then_wait)
        }
        Some(Action::Revoke { which, yes, done }) => revoke(providers, &which, yes, done).await,
    }
}

/// With `then_wait`, return only once somebody has read what was said.
fn read_by_user(done: Result<(), String>, then_wait: bool) -> Result<(), String> {
    if then_wait {
        if let Err(error) = &done {
            eprintln!("{}", printable_lines(error));
        }
        eprint!("Press Enter to go back. ");
        let _ = std::io::stdin().read_line(&mut String::new());
    }
    done
}

/// Text of a service or a machine must not control this terminal.
fn say(text: &str) {
    println!("{}", printable_lines(text));
}

/// One kind of credential, with the plugin that owns its service.
struct Kind<'a> {
    host: &'a dyn Host,
    plugin: String,
    told: CredentialKind,
    slot: Slot,
}

/// Those that machines can get, with why others may be missing told.
async fn kinds<'a>(providers: &Providers<'a>) -> Vec<Kind<'a>> {
    let (kinds, problems) = ask_kinds(providers).await;
    for problem in problems {
        eprintln!("{}", printable_lines(&problem));
    }
    kinds
}

/// The same, each once, with the problems left to the caller.
async fn ask_kinds<'a>(providers: &Providers<'a>) -> (Vec<Kind<'a>>, Vec<String>) {
    let (host, plugins) = providers.credentials();
    let mut kinds: Vec<Kind<'a>> = Vec::new();
    let mut problems = Vec::new();
    for plugin in plugins {
        let answer = call::<api::DescribeEndpoint>(host, plugin, &());
        let told = match tokio::time::timeout(DESCRIBE_LIMIT, answer).await {
            Ok(Ok(told)) => told,
            Ok(Err(error)) => {
                problems.push(format!("{plugin}: {}", error.message));
                continue;
            }
            Err(_) => {
                problems.push(format!("{plugin} did not answer"));
                continue;
            }
        };
        let known = Slot::of(&told.kind);
        if let Some(slot) = known.filter(|slot| kinds.iter().all(|kind| kind.slot != *slot)) {
            kinds.push(Kind {
                host,
                plugin: plugin.clone(),
                told,
                slot,
            });
        }
    }
    (kinds, problems)
}

async fn kind<'a>(providers: &Providers<'a>, name: &str) -> Result<Kind<'a>, String> {
    let kinds = kinds(providers).await;
    let names: Vec<_> = kinds.iter().map(|kind| kind.told.kind.clone()).collect();
    kinds
        .into_iter()
        .find(|kind| kind.told.kind == name)
        .ok_or_else(|| {
            if names.is_empty() {
                format!("no enabled plugin makes the credential {name}")
            } else {
                format!(
                    "no enabled plugin makes {name}; there is {}",
                    names.join(", ")
                )
            }
        })
}

impl Kind<'_> {
    async fn create(&self, directory: &std::path::Path) -> Result<CredentialSteps, String> {
        let request = api::CreateRequest {
            request: CredentialCreateRequest {
                directory: directory.display().to_string(),
            },
        };
        let steps = call::<api::CreateEndpoint>(self.host, &self.plugin, &request).await;
        steps.map_err(|error| error.message)
    }

    async fn check(&self, secret: &Secret) -> Result<CredentialCheck, String> {
        let file = private_file(secret)?;
        let request = api::CheckRequest {
            request: CredentialCheckRequest {
                file: file.path().display().to_string(),
            },
        };
        let check = call::<api::CheckEndpoint>(self.host, &self.plugin, &request).await;
        check.map_err(|error| error.message)
    }

    async fn revoke(&self, secret: Option<&Secret>) -> Result<CredentialRevoked, String> {
        let file = secret.map(private_file).transpose()?;
        let request = api::RevokeRequest {
            request: CredentialRevokeRequest {
                file: file.as_ref().map(|file| file.path().display().to_string()),
            },
        };
        let revoked = call::<api::RevokeEndpoint>(self.host, &self.plugin, &request).await;
        revoked.map_err(|error| error.message)
    }

    /// A new entry for one that was just made or found.
    fn entry(&self, secret: &Secret, created: u64) -> Entry {
        Entry {
            kind: self.told.kind.clone(),
            title: self.told.title.clone(),
            used_by: self.told.used_by.clone(),
            fingerprint: secret.fingerprint(),
            account: secret.account.clone(),
            created,
            ends: self.told.lasts_seconds.map(|lasts| created + lasts),
            ..Entry::default()
        }
    }

    /// When the saved one was written.
    fn saved_at(&self) -> u64 {
        let file = std::fs::metadata(self.slot.file());
        let time = file.and_then(|file| file.modified()).ok();
        let since = time.and_then(|time| time.duration_since(SystemTime::UNIX_EPOCH).ok());
        since.map_or_else(now, |since| since.as_secs())
    }

    /// Those of this kind that are remembered, the oldest first, with the saved one unless that has
    /// ended. It may have been saved by an earlier version.
    fn known(&self) -> Result<(Vec<Entry>, Option<Secret>), String> {
        let saved = self.slot.saved()?;
        let mut entries = ledger::change(|entries| {
            if let Some(secret) = &saved {
                let fingerprint = secret.fingerprint();
                let known = |entry: &&mut Entry| entry.fingerprint == fingerprint;
                if let Some(entry) = entries.iter_mut().find(known) {
                    entry.forgotten = None;
                } else {
                    entries.push(self.entry(secret, self.saved_at()));
                }
            }
            entries.clone()
        })?;
        entries.retain(|entry| entry.kind == self.told.kind);
        entries.sort_by_key(|entry| entry.created);
        let ended = |secret: &Secret| {
            (entries.iter()).any(|it| it.has_ended() && it.fingerprint == secret.fingerprint())
        };
        let saved = saved.filter(|secret| !ended(secret));
        Ok((entries, saved))
    }
}

fn temporary() -> tempfile::Builder<'static, 'static> {
    let mut temporary = tempfile::Builder::new();
    temporary.prefix(ledger::TEMPORARY);
    temporary
}

/// A file that only this user can read, for as long as a plugin needs it.
fn private_file(secret: &Secret) -> Result<tempfile::NamedTempFile, String> {
    let make = || {
        bcode_confined_fs::create_private_dir_all(&ledger::directory())?;
        let mut file = temporary().tempfile_in(ledger::directory())?;
        file.write_all(secret.token.as_bytes())?;
        Ok(file)
    };
    make().map_err(|error: std::io::Error| format!("could not write a private file: {error}"))
}

/// Makes the secret of a new credential.
type Make<'m> = &'m (dyn for<'k> Fn(&'k Kind<'_>) -> BoxFuture<'k, Result<String, String>> + Sync);

/// Sign the user in to make one, unless one is piped in.
async fn obtain(kind: &Kind<'_>) -> Result<String, String> {
    if !std::io::stdin().is_terminal() {
        return std::io::read_to_string(std::io::stdin()).map_err(|error| error.to_string());
    }
    let private = ledger::directory();
    let directory = bcode_confined_fs::create_private_dir_all(&private)
        .and_then(|()| temporary().tempdir_in(&private))
        .map_err(|error| error.to_string())?;
    let steps = kind.create(directory.path()).await?;
    if let Some(note) = &steps.note {
        eprintln!("{}", printable_lines(note));
    }
    if let Some(secret) = by_steps(&steps).await? {
        return Ok(secret);
    }
    rpassword::prompt_password("Paste the token (input hidden): ")
        .map_err(|error| error.to_string())
}

/// Returns nothing when the user has to give the secret.
async fn by_steps(steps: &CredentialSteps) -> Result<Option<String>, String> {
    let command = |program: &CredentialProgram| {
        let mut command = Command::new(&program.program);
        command.args(&program.args).envs(&program.environment);
        command
    };
    let program = &steps.sign_in.program;
    let could_not = |error: std::io::Error| format!("could not run {program}: {error}");
    let status = command(&steps.sign_in).status().await.map_err(could_not)?;
    if !status.success() {
        return Err(format!("{program} did not finish"));
    }
    let Some(secret) = &steps.secret else {
        return Ok(None);
    };
    let output = command(secret)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .await
        .map_err(could_not)?;
    if !output.status.success() {
        return Err(format!("{program} did not tell the new credential"));
    }
    Ok(Some(String::from_utf8_lossy(&output.stdout).into_owned()))
}

/// What became of a credential.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    InUse,
    Unfinished,
    Replaced,
    /// The saved one cannot be read, so that this may be it.
    Unsure,
    Forgotten,
    Expired,
    Revoked,
    RevocationAccepted,
    EndedByUser,
}

impl State {
    fn of(entry: &Entry, saved: Option<&str>) -> Self {
        match entry.ended.map(|ended| ended.how) {
            Some(How::Confirmed) => return Self::Revoked,
            Some(How::Accepted) => return Self::RevocationAccepted,
            Some(How::ByUser) => return Self::EndedByUser,
            None => {}
        }
        if entry.pending {
            Self::Unfinished
        } else if entry.ends.is_some_and(|ends| ends <= now()) {
            Self::Expired
        } else if saved == Some(&*entry.fingerprint) {
            Self::InUse
        } else if entry.forgotten.is_some() {
            Self::Forgotten
        } else {
            Self::Replaced
        }
    }

    /// Whether it has ended, and nothing is left to do about that.
    #[cfg(feature = "tui")]
    pub const fn is_over(self) -> bool {
        matches!(self, Self::Revoked | Self::EndedByUser)
    }

    pub const fn words(self) -> &'static str {
        match self {
            Self::InUse => "in use",
            Self::Unfinished => "new, not in use yet",
            Self::Replaced => "replaced, still valid",
            Self::Unsure => "still valid, not known whether in use",
            Self::Forgotten => "forgotten here, still valid",
            Self::Expired => "expired",
            Self::Revoked => "revoked",
            Self::RevocationAccepted => "revocation accepted, not confirmed",
            Self::EndedByUser => "ended by you on its page",
        }
    }
}

/// A credential as it is shown.
#[derive(Clone, Debug, Serialize)]
pub struct Listed {
    pub kind: String,
    pub title: String,
    pub fingerprint: String,
    pub account: Option<String>,
    pub created: u64,
    pub ends: Option<u64>,
    pub state: State,
    /// When it was ended at its service.
    pub ended: Option<u64>,
    pub machines: Vec<ListedMachine>,
    /// What stops working when it is revoked, one line each, where that was asked for. Commands tell
    /// this when they ask before they revoke it.
    #[cfg(any(test, feature = "tui"))]
    #[serde(skip)]
    pub loses: Vec<String>,
    /// Whether only the user can end it, on a page.
    #[cfg(feature = "tui")]
    #[serde(skip)]
    pub by_hand: bool,
    /// What its service says of it now, where that was asked for.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub check: Option<Checked>,
    /// Why not everything about it is known.
    #[serde(skip)]
    pub problem: Option<String>,
}

/// What a service says of a credential now.
#[derive(Clone, Debug, Serialize)]
pub struct Checked {
    pub state: Usable,
    /// UNIX seconds from which on one that is used up can be used again, where that is known.
    pub usable_at: Option<u64>,
    /// Why it cannot be used, or why this is not known.
    pub reason: Option<String>,
}

/// Whether something can be done with a credential now.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Usable {
    Now,
    /// It works, but has reached a limit of its use.
    UsedUp,
    Refused,
    Unknown,
}

impl Checked {
    fn of(check: &CredentialCheck) -> Self {
        Self {
            state: match check.standing {
                CredentialStanding::Works if check.used_up => Usable::UsedUp,
                CredentialStanding::Works => Usable::Now,
                CredentialStanding::Refused => Usable::Refused,
                CredentialStanding::Unknown => Usable::Unknown,
            },
            usable_at: check.usable_at,
            reason: check.reason.clone(),
        }
    }

    const fn unknown(reason: String) -> Self {
        Self {
            state: Usable::Unknown,
            usable_at: None,
            reason: Some(reason),
        }
    }

    fn words(&self) -> String {
        let reason = self.reason.as_deref().unwrap_or("no reason was told");
        match (self.state, self.usable_at) {
            (Usable::Now, _) => "can be used now".to_owned(),
            (Usable::UsedUp, Some(at)) => format!("used up until {}", minute(at)),
            (Usable::UsedUp, None) => {
                "used up, and its service does not tell until when".to_owned()
            }
            (Usable::Refused, _) => format!("does not work: {reason}"),
            (Usable::Unknown, _) => format!("not known whether it can be used now: {reason}"),
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct ListedMachine {
    pub provider: String,
    pub id: String,
    pub name: String,
    pub state: &'static str,
    /// Why it cannot be reached.
    pub reason: Option<String>,
    /// Whether it is known to have the credential.
    pub certain: bool,
    #[serde(skip)]
    told: String,
}

/// Every credential that was made for machines, and who has it, with the problems that left something
/// out. `with_losses` also looks what stops working without it, and `with_check` asks the services
/// whether each can be used now.
pub async fn list(
    providers: &Providers<'_>,
    with_losses: bool,
    with_check: bool,
) -> Result<(Vec<Listed>, Vec<String>), String> {
    let (kinds, mut problems) = ask_kinds(providers).await;
    let unanswered = if problems.is_empty() {
        "no enabled plugin can end it".to_owned()
    } else {
        problems.join("; ")
    };
    for kind in &kinds {
        // One that is damaged leaves the others as they are.
        if let Err(problem) = kind.known() {
            problems.push(problem);
        }
    }
    let mut entries = ledger::read()?;
    if entries.is_empty() {
        return Ok((Vec::new(), problems));
    }
    entries.sort_by_key(|entry| (entry.kind.clone(), std::cmp::Reverse(entry.created)));
    let holders = survey(providers).await;
    let mut listed = Vec::new();
    for entry in entries {
        let saved = Slot::of(&entry.kind).map(Slot::saved).transpose();
        let (saved, damaged) = match saved {
            Ok(saved) => (saved.flatten(), None),
            Err(problem) => (None, Some(problem)),
        };
        let in_use = saved.as_ref().map(Secret::fingerprint);
        let state = match State::of(&entry, in_use.as_deref()) {
            State::Replaced if damaged.is_some() => State::Unsure,
            state => state,
        };
        let machines = holders.iter().filter_map(|holder| {
            let has = holder.has(&entry);
            // One that is over is of no use to look for.
            let counts = has == Has::Yes || (has == Has::Maybe && !entry.has_ended());
            counts.then(|| listed_machine(holder, &entry, has))
        });
        let machines = machines.collect();
        let kind = kinds.iter().find(|kind| kind.told.kind == entry.kind);
        let problem = damaged.or_else(|| kind.is_none().then(|| unanswered.clone()));
        let mut loses = if with_losses && !entry.is_done() {
            let may_be_saved = matches!(state, State::InUse | State::Unsure);
            loses(kind, &entry, &holders, may_be_saved).await
        } else {
            Vec::new()
        };
        if let Some(problem) = problem.as_ref().filter(|_| !loses.is_empty()) {
            loses.push(format!("maybe more, which is not known: {problem}"));
        }
        let check = match kind.filter(|_| with_check && !entry.has_ended()) {
            Some(kind) => Some(match secret_of(&entry, saved.as_ref(), &holders) {
                Some(secret) => (kind.check(&secret).await)
                    .map_or_else(Checked::unknown, |check| Checked::of(&check)),
                None => Checked::unknown("nothing here has it any more".to_owned()),
            }),
            None => None,
        };
        listed.push(Listed {
            state,
            check,
            machines,
            #[cfg(any(test, feature = "tui"))]
            loses,
            problem,
            #[cfg(feature = "tui")]
            by_hand: kind.is_some_and(|kind| kind.told.by_hand),
            ended: entry.ended.map(|ended| ended.at),
            kind: entry.kind,
            title: entry.title,
            fingerprint: entry.fingerprint,
            account: entry.account,
            created: entry.created,
            ends: entry.ends,
        });
    }
    Ok((listed, problems))
}

fn listed_machine(holder: &Holder<'_, '_>, entry: &Entry, has: Has) -> ListedMachine {
    let (state, reason) = match &holder.standing {
        Standing::Reached => ("running", None),
        Standing::Stopped => ("stopped", None),
        Standing::Asleep => ("asleep", None),
        Standing::Unreachable(why) => ("unreachable", Some(why.clone())),
    };
    ListedMachine {
        provider: holder.provider.clone(),
        id: holder.id.clone(),
        name: holder.name.clone(),
        state,
        reason,
        certain: has == Has::Yes,
        told: holder.told(entry),
    }
}

/// The day in UTC.
pub fn day(time: u64) -> String {
    formatted(time, "%Y-%m-%d")
}

/// The same with the time of the day.
pub fn minute(time: u64) -> String {
    formatted(time, "%Y-%m-%d %H:%M UTC")
}

fn formatted(time: u64, format: &str) -> String {
    let time = i64::try_from(time).ok();
    let time = time.and_then(|time| chrono::DateTime::from_timestamp(time, 0));
    time.map_or_else(String::new, |time| time.format(format).to_string())
}

impl Listed {
    /// Its account, when it was made and when it ends.
    #[must_use]
    pub fn dates(&self) -> String {
        let account = self.account.as_ref().map(|account| format!("of {account}"));
        let made = format!("made {}", day(self.created));
        let ends = match (self.ended, self.ends) {
            (Some(ended), _) => Some(format!("ended {}", day(ended))),
            (None, Some(ends)) => Some(format!("ends {}", day(ends))),
            (None, None) => None,
        };
        let parts: Vec<_> = account.into_iter().chain([made]).chain(ends).collect();
        parts.join(", ")
    }

    /// Its state, with what its service says of it and why not everything is known.
    fn standing(&self) -> String {
        let check = self.check.as_ref().map(Checked::words);
        let parts = [
            Some(self.state.words().to_owned()),
            check,
            self.problem.clone(),
        ];
        parts.into_iter().flatten().collect::<Vec<_>>().join(", ")
    }

    /// The machines that have it.
    #[must_use]
    pub fn on(&self) -> String {
        let machines: Vec<_> = self.machines.iter().map(|one| &*one.told).collect();
        if machines.is_empty() {
            "on no machine".to_owned()
        } else {
            format!("on {}", machines.join(", "))
        }
    }
}

async fn show(providers: &Providers<'_>, json: bool, check: bool) -> Result<(), String> {
    let (listed, problems) = list(providers, false, check).await?;
    for problem in &problems {
        eprintln!("{}", printable_lines(problem));
    }
    if json {
        let text = serde_json::to_string_pretty(&listed).map_err(|error| error.to_string())?;
        println!("{text}");
        return Ok(());
    }
    if listed.is_empty() && problems.is_empty() {
        let commands = Slot::ALL.map(|slot| format!("`{}`", slot.command()));
        eprintln!(
            "No credential was made for machines. {} makes one.",
            commands.join(" or ")
        );
    }
    for one in listed {
        let parts = [
            &*one.kind,
            &one.fingerprint,
            &one.title,
            &one.dates(),
            &one.standing(),
            &one.on(),
        ];
        println!("{}", parts.map(printable).join("\t"));
    }
    Ok(())
}

/// How a question and an answer name one.
fn called(entry: &Entry) -> String {
    let account = entry.account.as_ref();
    let account = account.map_or_else(String::new, |account| format!(" of {account}"));
    format!("{} {}{account}", entry.title, entry.fingerprint)
}

fn joined<'e>(texts: impl IntoIterator<Item = &'e str>) -> String {
    texts.into_iter().collect::<Vec<_>>().join(", ")
}

/// The machines that have one of these, by their names, where `which` is so.
fn holding(
    holders: &[Holder<'_, '_>],
    entries: &[&Entry],
    which: impl Fn(&Holder<'_, '_>) -> bool,
) -> Vec<String> {
    let mut names = Vec::new();
    for holder in holders.iter().filter(|holder| which(holder)) {
        if let Some(entry) = (entries.iter()).find(|entry| holder.has(entry) != Has::No) {
            names.push(holder.told(entry));
        }
    }
    names
}

/// The sessions that work on machines with one of these, one line each.
async fn sessions(holders: &[Holder<'_, '_>], entries: &[&Entry]) -> Vec<String> {
    let mut looks: Vec<BoxFuture<'_, _>> = Vec::new();
    for holder in holders {
        let has = entries.iter().any(|entry| holder.has(entry) == Has::Yes);
        let Some(one) = holder.one.as_ref().filter(|_| has) else {
            continue;
        };
        if holder.standing != Standing::Reached {
            continue;
        }
        looks.push(Box::pin(async move {
            let status = look_at(one.clone(), look::LIMIT).await;
            // The user's own computer is not ended by this, but its sessions lose the same.
            let info = MachineProviderInfo {
                existing: false,
                ..one.provider.info.clone()
            };
            let lost = Losses::of(Ending::Stop, &status, &info).sessions;
            let lines = lost.iter().map(|line| format!("{}: {line}", holder.name));
            lines.collect::<Vec<_>>()
        }));
    }
    at_once(AT_ONCE, looks).await.concat()
}

/// Make a new credential, give it to the machines that have an earlier one, and end those.
///
/// What is done is noted at each step, so that the same command goes on from there.
async fn replace(
    providers: &Providers<'_>,
    name: &str,
    yes: bool,
    make: Make<'_>,
) -> Result<(), String> {
    let kind = kind(providers, name).await?;
    let _alone = ledger::alone()?;
    let (entries, saved) = kind.known()?;
    let pending = entries.iter().find(|entry| entry.pending).cloned();
    // One that took the place of another, which is still valid.
    let begun = saved.clone().filter(|secret| {
        let is_new = |entry: &Entry| entry.fingerprint == secret.fingerprint() && !entry.replacing;
        pending.is_none()
            && entries.iter().any(|entry| entry.replacing)
            && entries.iter().any(is_new)
    });
    let current = begun.as_ref().map(Secret::fingerprint);
    let old: Vec<&Entry> = (entries.iter())
        .filter(|entry| !entry.has_ended() && !entry.pending)
        .filter(|entry| current.as_ref() != Some(&entry.fingerprint))
        .collect();
    if old.is_empty() {
        return Err(format!(
            "there is no {} to replace; `{}` makes one",
            kind.told.title,
            kind.slot.command()
        ));
    }
    if !yes {
        let holders = survey(providers).await;
        ask_to_replace(&kind, &old, &holders).await?;
    }
    let new = match (begun, pending) {
        (Some(new), _) => {
            say(&format!(
                "Going on with {}, which is in use already.",
                new.fingerprint()
            ));
            new
        }
        (None, pending) => take_up(&kind, &old, saved.as_ref(), pending, make).await?,
    };
    // Making it may have taken a while.
    let holders = survey(providers).await;
    let later = deliver(&kind, &old, &new, &holders).await?;
    let mut failures = Vec::new();
    for entry in &old {
        let secret = secret_of(entry, saved.as_ref(), &holders);
        match end(&kind, entry, secret.as_ref(), false).await {
            Ok(how) => say(&ended(entry, how)),
            Err(error) => failures.push(error),
        }
    }
    if !later.is_empty() {
        say(&format!(
            "Not running now, so they get the new one when they start: {}.",
            later.join(", ")
        ));
    }
    if failures.is_empty() {
        Ok(())
    } else {
        failures.insert(
            0,
            "the new one is in use, but an old one is still valid:".to_owned(),
        );
        Err(failures.join("\n"))
    }
}

async fn ask_to_replace(
    kind: &Kind<'_>,
    old: &[&Entry],
    holders: &[Holder<'_, '_>],
) -> Result<(), String> {
    let mut lines = vec![
        "what it gives access to, for good, once the new one works on every running machine that \
         has it"
            .to_owned(),
    ];
    lines.extend(kind.told.ending.clone());
    for (machines, what) in [
        (
            holding(holders, old, |it| it.standing == Standing::Reached),
            "these get the new one now",
        ),
        (
            holding(holders, old, is_off),
            "these get it when they start",
        ),
        (
            holding(holders, old, is_unreachable),
            "these have to be reached first",
        ),
    ] {
        if !machines.is_empty() {
            lines.push(format!("{what}: {}", machines.join(", ")));
        }
    }
    lines.extend(sessions(holders, old).await);
    let names: Vec<_> = old.iter().map(|entry| called(entry)).collect();
    let lost = Lost::of(joined(names.iter().map(|name| &**name)), &lines);
    ending::agree_to(("Replace", "replaced"), &[lost], false)
}

const fn is_off(holder: &Holder<'_, '_>) -> bool {
    matches!(holder.standing, Standing::Stopped | Standing::Asleep)
}

const fn is_unreachable(holder: &Holder<'_, '_>) -> bool {
    matches!(holder.standing, Standing::Unreachable(_))
}

/// Have a new one that works, and use it from now on in place of the `old` ones.
async fn take_up(
    kind: &Kind<'_>,
    old: &[&Entry],
    saved: Option<&Secret>,
    pending: Option<Entry>,
    make: Make<'_>,
) -> Result<Secret, String> {
    let begun = pending.and_then(|entry| ledger::kept(&entry.fingerprint));
    let mut new = if let Some(new) = begun {
        say(&format!(
            "Going on with {}, which was made before.",
            new.fingerprint()
        ));
        new
    } else {
        let new = Secret::new(&make(kind).await?);
        let fingerprint = new.fingerprint();
        if new.token.is_empty() {
            return Err("there was no new credential. Nothing was changed".to_owned());
        }
        if old.iter().any(|entry| entry.fingerprint == fingerprint) {
            return Err("this is the old one again. Nothing was changed".to_owned());
        }
        ledger::keep(&new)?;
        ledger::change(|entries| {
            // Its secret is lost, or it would have been gone on with.
            entries.retain(|entry| entry.kind != kind.told.kind || !entry.pending);
            entries.retain(|entry| entry.fingerprint != fingerprint);
            entries.push(Entry {
                pending: true,
                ..kind.entry(&new, now())
            });
        })?;
        new
    };
    let fingerprint = new.fingerprint();
    let check = kind.check(&new).await?;
    if check.used_up {
        // It could not be tried on machines, and agents would only stop.
        return Err(format!(
            "the new one is {}. The old one is still in use. The same command goes on with the new \
             one",
            Checked::of(&check).words()
        ));
    }
    let reason = check
        .reason
        .unwrap_or_else(|| "no reason was told".to_owned());
    match check.standing {
        CredentialStanding::Works => {}
        CredentialStanding::Refused => {
            ledger::drop_kept(&fingerprint)?;
            ledger::change(|entries| entries.retain(|it| it.fingerprint != fingerprint))?;
            return Err(format!(
                "the new one does not work: {reason}. Nothing was changed"
            ));
        }
        CredentialStanding::Unknown => {
            return Err(format!(
                "nobody knows yet whether the new one works: {reason}. The old one is still in \
                 use. The same command goes on with the new one"
            ));
        }
    }
    new.account.clone_from(&check.account);
    // Before it is overwritten: without it, some services cannot end it.
    if let Some(saved) = saved.filter(|saved| **saved != new) {
        ledger::keep(saved)?;
    }
    ledger::change(|entries| {
        for entry in entries.iter_mut().filter(|it| it.kind == kind.told.kind) {
            if entry.fingerprint == fingerprint {
                entry.account.clone_from(&check.account);
                entry.ends = check.ends_at.or(entry.ends);
            } else if !entry.has_ended() {
                entry.replacing = true;
            }
        }
    })?;
    kind.slot.save(&new)?;
    ledger::note(&fingerprint, |entry| entry.pending = false)?;
    ledger::drop_kept(&fingerprint)?;
    say(&format!("{} {fingerprint} is in use now.", kind.told.title));
    if let Some(ends) = check.ends_at {
        say(&format!("It ends on {}.", day(ends)));
    }
    Ok(new)
}

/// Whether a new one works on a machine, where a program can tell, unless it may not go there.
type Tried = Result<Option<bool>, String>;

/// Give the new one to every running machine with an old one, and try it there. Returns the machines
/// that get it later.
///
/// # Errors
/// When a running machine still has an old one, or may have, or cannot sign in with the new one.
async fn deliver(
    kind: &Kind<'_>,
    old: &[&Entry],
    new: &Secret,
    holders: &[Holder<'_, '_>],
) -> Result<Vec<String>, String> {
    let olds: BTreeSet<_> = old.iter().map(|entry| entry.fingerprint.clone()).collect();
    let olds = &olds;
    let mut gifts: Vec<BoxFuture<'_, (String, Tried)>> = Vec::new();
    for holder in holders {
        let (
            Standing::Reached,
            Some(One {
                provider, machine, ..
            }),
        ) = (&holder.standing, &holder.one)
        else {
            continue;
        };
        let has = holder.there.get(&kind.slot).map(Secret::fingerprint);
        if !has.is_some_and(|has| has == new.fingerprint() || olds.contains(&has)) {
            continue;
        }
        gifts.push(Box::pin(async move {
            let given = async {
                match swap(provider, machine, kind.slot, olds, Some(new)).await? {
                    Swapped::Removed => Ok(None),
                    Swapped::Given | Swapped::No => {
                        works_there(kind, provider, machine).await.map(Some)
                    }
                }
            };
            let result = given.await;
            provider.leave(&machine.id);
            (holder.name.clone(), result)
        }));
    }
    let mut failures = Vec::new();
    for (name, result) in at_once(AT_ONCE, gifts).await {
        match result {
            Ok(None) => say(&format!("{name}: {NONE_THERE}.")),
            Ok(Some(true)) => say(&format!("{name}: has the new one, and it works there.")),
            Ok(Some(false)) => say(&format!(
                "{name}: has the new one. It has no program to try it with."
            )),
            Err(why) => failures.push(format!("{name}: {why}")),
        }
    }
    for holder in holders {
        if let Standing::Unreachable(why) = &holder.standing
            && let Some(entry) = old.iter().find(|entry| holder.has(entry) != Has::No)
        {
            failures.push(format!("{}: {why}", holder.told(entry)));
        }
    }
    if failures.is_empty() {
        return Ok(holding(holders, old, is_off));
    }
    Err(format!(
        "the old one was not ended, because machines still need it:\n{}\nThe same command goes on \
         once that is solved. `bcode machine forget NAME` drops a machine that is gone, and `bcode \
         machine credentials revoke {}` ends the old one in any case",
        failures.join("\n"),
        joined(olds.iter().map(|one| &**one))
    ))
}

/// Try on a machine what signs in there. Returns whether there is such a program.
async fn works_there(
    kind: &Kind<'_>,
    provider: &Provider<'_>,
    machine: &Machine,
) -> Result<bool, String> {
    let Some(line) = &kind.told.try_there else {
        return Ok(false);
    };
    let command = setup::login(&format!("( {line} ) 2>/dev/null; echo \"{TRIED}$?\""));
    let (answer, problem) = setup::remote_within(provider, machine, &command, TRY_LIMIT).await?;
    let status = answer.rsplit_once(TRIED).map(|(_, status)| status.trim());
    match (status, problem) {
        (Some("0"), _) => Ok(true),
        (Some("3"), _) => Ok(false),
        (Some(_), _) => Err(format!(
            "it has the new one, but {} cannot sign in with it there",
            kind.told.used_by
        )),
        (None, problem) => Err(problem.unwrap_or_else(|| "unexpected output".to_owned())),
    }
}

/// The secret of one, if anything here still has it.
fn secret_of(entry: &Entry, saved: Option<&Secret>, holders: &[Holder<'_, '_>]) -> Option<Secret> {
    let is_it = |secret: &&Secret| secret.fingerprint() == entry.fingerprint;
    let there = holders.iter().flat_map(|holder| holder.there.values());
    ledger::kept(&entry.fingerprint).or_else(|| saved.into_iter().chain(there).find(is_it).cloned())
}

/// End one at its service, and note how far that is known. `done` tells that the user did it.
async fn end(
    kind: &Kind<'_>,
    entry: &Entry,
    secret: Option<&Secret>,
    done: bool,
) -> Result<How, String> {
    let name = called(entry);
    let revoked = kind.revoke(secret).await;
    let revoked = revoked.map_err(|error| format!("{name} was not ended: {error}"))?;
    let how = match revoked.end {
        CredentialEnd::Ended => How::Confirmed,
        CredentialEnd::Accepted => {
            // To look again, also when only a machine has it, from where it is deleted now.
            if let Some(secret) = secret {
                ledger::keep(secret).map_err(|error| {
                    format!(
                        "{name}: its service agreed to end it, but it could not be kept: {error}"
                    )
                })?;
            }
            How::Accepted
        }
        CredentialEnd::ByHand => by_hand(kind, entry, secret, &revoked, done).await?,
    };
    ledger::end(&entry.fingerprint, how)?;
    Ok(how)
}

/// What its service thinks of this secret now, as far as that can be known.
async fn standing(kind: &Kind<'_>, secret: Option<&Secret>) -> CredentialStanding {
    match secret {
        Some(secret) => {
            (kind.check(secret).await).map_or(CredentialStanding::Unknown, |check| check.standing)
        }
        None => CredentialStanding::Unknown,
    }
}

/// Look once more at one that has ended, where only the user said so and a copy is there. Returns
/// what is known of its end now.
async fn ended_before(
    providers: &Providers<'_>,
    kind: &Kind<'_>,
    entry: &Entry,
    saved: Option<&Secret>,
) -> Result<String, String> {
    let name = called(entry);
    let by_user = (entry.ended).is_some_and(|ended| ended.how == How::ByUser);
    if !by_user {
        return Ok(format!("{name} has ended already."));
    }
    let mut secret = secret_of(entry, saved, &[]);
    if secret.is_none() {
        secret = secret_of(entry, saved, &survey(providers).await);
    }
    match standing(kind, secret.as_ref()).await {
        CredentialStanding::Refused => {
            ledger::end(&entry.fingerprint, How::Confirmed)?;
            Ok(ended(entry, How::Confirmed))
        }
        // Its copies stay, as nothing else can tell when it has ended.
        CredentialStanding::Works => {
            let how = end(kind, entry, secret.as_ref(), true).await?;
            Ok(ended(entry, how))
        }
        CredentialStanding::Unknown => Ok(format!(
            "{name} has ended, as you said. This could not be checked."
        )),
    }
}

/// Ask in the terminal, which has to be there.
fn says_yes(question: &str) -> Result<bool, String> {
    eprint!("{} [y/N] ", printable_lines(question));
    let mut line = String::new();
    let read = std::io::stdin().read_line(&mut line);
    read.map_err(|error| error.to_string())?;
    Ok(matches!(&*line.trim().to_lowercase(), "y" | "yes"))
}

/// Have the user end one on its page, and look whether they did.
async fn by_hand(
    kind: &Kind<'_>,
    entry: &Entry,
    secret: Option<&Secret>,
    revoked: &CredentialRevoked,
    done: bool,
) -> Result<How, String> {
    let standing = || standing(kind, secret);
    if standing().await == CredentialStanding::Refused {
        return Ok(How::Confirmed);
    }
    let name = called(entry);
    let mut page = format!("Only you can end {name}, made {}", day(entry.created));
    if let Some(address) = &revoked.page {
        page.push_str(", on this page:\n  ");
        page.push_str(address);
    }
    if let Some(look_for) = &revoked.look_for {
        page.push_str("\nThere, look for ");
        page.push_str(look_for);
    }
    page.push('.');
    let command = format!(
        "bcode machine credentials revoke {} --done",
        entry.fingerprint
    );
    if !done {
        if !std::io::stdin().is_terminal() {
            return Err(format!("{page}\nThen run `{command}`"));
        }
        if !says_yes(&format!("{page}\nDid you end it there?"))? {
            return Err(format!(
                "{name} is still valid. Once you ended it, run `{command}`"
            ));
        }
    }
    match standing().await {
        CredentialStanding::Refused => Ok(How::Confirmed),
        CredentialStanding::Works => Err(format!(
            "{name} still works, so it has not ended. If you ended it just now, run `{command}` in \
             a minute.\n{page}"
        )),
        CredentialStanding::Unknown => Ok(How::ByUser),
    }
}

/// What is known of the end of one, and no more.
fn ended(entry: &Entry, how: How) -> String {
    let name = called(entry);
    match how {
        How::Confirmed => format!("{name} is revoked: its service refuses it."),
        How::Accepted => format!(
            "{name}: its service agreed to end it, but was not seen to refuse it yet. `bcode machine \
             credentials revoke {}` looks again.",
            entry.fingerprint
        ),
        How::ByUser => format!(
            "{name} has ended, as you say. This could not be checked, because its service did not \
             tell or nothing here has it any more."
        ),
    }
}

/// End one at its service, and then take it away here and from machines.
async fn revoke(
    providers: &Providers<'_>,
    which: &str,
    yes: bool,
    done: bool,
) -> Result<(), String> {
    let kinds = kinds(providers).await;
    for kind in &kinds {
        // The others can be ended all the same, and this one where a machine has it.
        if let Err(problem) = kind.known() {
            eprintln!("{}", printable_lines(&problem));
        }
    }
    let _alone = ledger::alone()?;
    let chosen = chosen(&ledger::read()?, which, &left_behind())?;
    let Some(entry) = chosen.first().cloned() else {
        return Ok(());
    };
    let kind = (kinds.into_iter())
        .find(|kind| kind.told.kind == entry.kind)
        .ok_or_else(|| format!("no enabled plugin can end {}", called(&entry)))?;
    // What was damaged was told.
    let saved = kind.slot.saved().unwrap_or_default();
    if entry.is_done() {
        let mut failures = Vec::new();
        for entry in &chosen {
            match ended_before(providers, &kind, entry, saved.as_ref()).await {
                Ok(told) => {
                    say(&format!("{told} What is left of it is deleted now."));
                    let cleared = clear(providers, &kind, entry, saved.as_ref()).await;
                    failures.extend(cleared.err());
                }
                Err(error) => failures.push(error),
            }
        }
        return if failures.is_empty() {
            Ok(())
        } else {
            Err(failures.join("\n"))
        };
    }
    let is_saved = (saved.as_ref()).is_some_and(|it| it.fingerprint() == entry.fingerprint);
    let mut secret = secret_of(&entry, saved.as_ref(), &[]);
    // It is to end at once, so nobody waits for machines without a need.
    if !yes || secret.is_none() {
        let holders = survey(providers).await;
        if !yes {
            let lines = loses(Some(&kind), &entry, &holders, is_saved).await;
            let lost = Lost::of(called(&entry), &lines);
            ending::agree_to(("Revoke", "revoked"), &[lost], false)?;
        }
        secret = secret_of(&entry, saved.as_ref(), &holders);
    }
    let how = end(&kind, &entry, secret.as_ref(), done).await?;
    say(&ended(&entry, how));
    clear(providers, &kind, &entry, saved.as_ref()).await
}

/// Delete one that has ended here and on machines, and say what is left of it and how machines get
/// another one.
async fn clear(
    providers: &Providers<'_>,
    kind: &Kind<'_>,
    entry: &Entry,
    saved: Option<&Secret>,
) -> Result<(), String> {
    let is_saved = saved.is_some_and(|it| it.fingerprint() == entry.fingerprint);
    let deleted = if is_saved {
        kind.slot.forget().map(drop)
    } else {
        Ok(())
    };
    let current = saved.filter(|it| !is_saved && !has_ended(&it.token).unwrap_or(true));
    // What is left comes first: a panel shows only so much.
    let (left, cleaned) = clean(providers, kind, entry, current).await;
    if !left.is_empty() {
        say(&format!(
            "A copy that is of no use any more is left on {}. It goes when they are next started or \
             opened from here.",
            left.join(", ")
        ));
    }
    if current.is_none() {
        say(&format!(
            "There is no other one for {} on machines now. {}. Then `bcode machine sync --all` \
             gives it to them.",
            entry.used_by,
            kind.slot.ways()
        ));
    }
    for line in cleaned {
        say(&line);
    }
    deleted.map_err(|error| {
        // By its kind, a newer one that was made meanwhile would be ended.
        format!(
            "it has ended, but it is still saved here: {error}. `bcode machine credentials revoke \
             {}` tries again",
            entry.fingerprint
        )
    })
}

/// The fingerprints of those that are saved here, or that a machine is known to have.
fn left_behind() -> BTreeSet<String> {
    let saved = Slot::ALL.map(|slot| slot.saved().unwrap_or_default());
    let saved = saved.iter().flatten().map(Secret::fingerprint);
    let records = crate::record::all().into_iter().map(|(_, record)| record);
    let exist = records.filter(|record| record.gone.is_none_or(|gone| gone >= now()));
    let there = exist.flat_map(|record| record.holds.into_values().flatten());
    saved.chain(there).collect()
}

/// Whether this secret is of one that has ended.
///
/// # Errors
/// When what is remembered cannot be read.
pub fn has_ended(token: &str) -> Result<bool, String> {
    let fingerprint = Secret::new(token).fingerprint();
    let entries = ledger::read()?;
    Ok((entries.iter()).any(|entry| entry.has_ended() && entry.fingerprint == fingerprint))
}

/// The note of the one that machines get now, when there is one that did not end.
///
/// # Errors
/// When it cannot be read.
pub fn in_use(slot: Slot) -> Result<Option<Entry>, String> {
    let Some(secret) = slot.saved()? else {
        return Ok(None);
    };
    let fingerprint = secret.fingerprint();
    let noted = ledger::read()?.into_iter();
    let noted = noted.filter(|entry| entry.kind == slot.kind());
    let entry = noted
        .into_iter()
        .find(|entry| entry.fingerprint == fingerprint);
    // One of an earlier version may not be noted.
    let entry = entry.unwrap_or_else(|| Entry {
        kind: slot.kind().to_owned(),
        fingerprint,
        account: secret.account,
        ..Entry::default()
    });
    Ok((!entry.has_ended()).then_some(entry))
}

/// Whether any of this kind was ended, so that nothing takes its place unless the user says so.
///
/// # Errors
/// When what is remembered cannot be read.
pub fn any_ended(slot: Slot) -> Result<bool, String> {
    let entries = ledger::read()?;
    Ok((entries.iter()).any(|entry| entry.has_ended() && entry.kind == slot.kind()))
}

/// The one that the user means. Several, when all have ended and only their copies are `left`.
fn chosen(entries: &[Entry], which: &str, left: &BTreeSet<String>) -> Result<Vec<Entry>, String> {
    let is_left = |entry: &&Entry| left.contains(&entry.fingerprint);
    if let Some(entry) = entries.iter().find(|entry| entry.fingerprint == which) {
        return if entry.is_done() && !is_left(&entry) {
            Err(format!("{} has ended already", called(entry)))
        } else {
            Ok(vec![entry.clone()])
        };
    }
    let of_kind = || entries.iter().filter(|entry| entry.kind == which);
    let valid: Vec<_> = of_kind().filter(|entry| !entry.has_ended()).collect();
    let unsure: Vec<_> = of_kind().filter(|entry| !entry.is_done()).collect();
    match (&valid[..], &unsure[..]) {
        ([entry], _) | ([], [entry]) => Ok(vec![(*entry).clone()]),
        ([], []) => {
            let over: Vec<_> = of_kind().filter(is_left).cloned().collect();
            if over.is_empty() {
                return Err(format!(
                    "there is no credential {which} to end; see `bcode machine credentials`"
                ));
            }
            Ok(over)
        }
        ([], several) | (several, _) => {
            let each = several.iter().map(|entry| {
                format!(
                    "\n  bcode machine credentials revoke {}   made {}",
                    entry.fingerprint,
                    day(entry.created)
                )
            });
            Err(format!(
                "there are {} that may be valid; name one:{}",
                several.len(),
                each.collect::<String>()
            ))
        }
    }
}

/// What stops when one is revoked, one line each.
async fn loses(
    kind: Option<&Kind<'_>>,
    entry: &Entry,
    holders: &[Holder<'_, '_>],
    is_saved: bool,
) -> Vec<String> {
    let mut lines = vec!["what it gives access to, at once and for good".to_owned()];
    lines.extend(kind.and_then(|kind| kind.told.ending.clone()));
    let machines = holding(holders, &[entry], |_| true);
    if !machines.is_empty() {
        lines.push(format!("{} on {}", entry.used_by, machines.join(", ")));
    }
    lines.extend(sessions(holders, &[entry]).await);
    if is_saved {
        lines.push("the sign-in of new machines, until you make another one".to_owned());
    }
    lines
}

/// Take one that has ended off every machine that can be reached, for the one that is in use now, if
/// there is any. Returns the machines that still have it, and what to say of the others.
async fn clean(
    providers: &Providers<'_>,
    kind: &Kind<'_>,
    entry: &Entry,
    current: Option<&Secret>,
) -> (Vec<String>, Vec<String>) {
    let holders = survey(providers).await;
    let old: BTreeSet<_> = [entry.fingerprint.clone()].into();
    let old = &old;
    let mut swaps: Vec<BoxFuture<'_, _>> = Vec::new();
    let (mut left, mut cleaned) = (Vec::new(), Vec::new());
    for holder in holders.iter().filter(|holder| holder.has(entry) != Has::No) {
        let (
            Standing::Reached,
            Some(One {
                provider, machine, ..
            }),
        ) = (&holder.standing, &holder.one)
        else {
            left.push(holder.told(entry));
            continue;
        };
        swaps.push(Box::pin(async move {
            let swapped = swap(provider, machine, kind.slot, old, current).await;
            provider.leave(&machine.id);
            (holder.name.clone(), swapped)
        }));
    }
    for (name, swapped) in at_once(AT_ONCE, swaps).await {
        match swapped {
            Ok(Swapped::Given | Swapped::No) if current.is_some() => {
                cleaned.push(format!("{name}: has the current one instead."));
            }
            Ok(_) => cleaned.push(format!("{name}: does not have it any more.")),
            Err(why) => left.push(format!("{name} ({why})")),
        }
    }
    (left, cleaned)
}

/// The others of a kind, one of which a machine may have instead of the `current` one.
fn older<'e>(entries: &'e [Entry], current: &Secret) -> Vec<&'e Entry> {
    let current = current.fingerprint();
    (entries.iter())
        .filter(|entry| !entry.pending && entry.fingerprint != current)
        .collect()
}

/// The command that gives machines the one in use. `yes` is for one that cannot be used now.
fn give_command(kind: &Kind<'_>, yes: bool) -> String {
    let yes = if yes { " --yes" } else { "" };
    format!("bcode machine credentials give {}{yes}", kind.told.kind)
}

/// Give the one that is in use to every machine that has an older one.
async fn give(providers: &Providers<'_>, name: &str, yes: bool) -> Result<(), String> {
    let kind = kind(providers, name).await?;
    let _alone = ledger::alone()?;
    let (entries, saved) = kind.known()?;
    let new = saved.ok_or_else(|| {
        format!(
            "there is no {} to give; `{}` makes one",
            kind.told.title,
            kind.slot.command()
        )
    })?;
    let old = older(&entries, &new);
    let holders = survey(providers).await;
    if holding(&holders, &old, |_| true).is_empty() {
        say(&format!(
            "No machine has an older one than {}.",
            new.fingerprint()
        ));
        return Ok(());
    }
    let check = kind.check(&new).await;
    let check = check.map_or_else(Checked::unknown, |check| Checked::of(&check));
    let told = format!(
        "{} {}: {}.",
        kind.told.title,
        new.fingerprint(),
        check.words()
    );
    if check.state == Usable::Refused {
        return Err(format!(
            "{told} No machine got it. `{}` makes another one",
            kind.slot.command()
        ));
    }
    say(&told);
    if check.state != Usable::Now && !yes {
        if !std::io::stdin().is_terminal() {
            return Err(format!(
                "No machine got it. `{}` gives it to them all the same",
                give_command(&kind, true)
            ));
        }
        if !says_yes("Give it to the machines all the same?")? {
            return Err("no machine got it".to_owned());
        }
    }
    hand_out(&kind, &old, &new, &holders).await
}

/// Say which machines have an older one than the `new` one that was just saved, and give it to them
/// if the user wants that.
async fn offer(
    providers: &Providers<'_>,
    kind: &Kind<'_>,
    new: &Secret,
    usable: Usable,
    yes: bool,
) -> Result<(), String> {
    let (entries, _) = kind.known()?;
    let old = older(&entries, new);
    let holders = survey(providers).await;
    let machines = holding(&holders, &old, |_| true);
    if machines.is_empty() {
        return Ok(());
    }
    say(&format!(
        "These machines have an older one: {}.",
        machines.join(", ")
    ));
    let is_usable = usable == Usable::Now;
    let wanted = if yes {
        // Nobody who said so before could know that it is of no use now.
        is_usable
    } else {
        std::io::stdin().is_terminal() && says_yes("Give them the new one now?")?
    };
    if wanted {
        return hand_out(kind, &old, new, &holders).await;
    }
    say(&format!(
        "They have not got the new one. `{}` gives it to them.",
        give_command(kind, !is_usable)
    ));
    Ok(())
}

/// Give the `new` one to the machines that have an `old` one, and say of each whether it has it.
///
/// # Errors
/// When a machine did not get it that will not get it by itself either.
async fn hand_out(
    kind: &Kind<'_>,
    old: &[&Entry],
    new: &Secret,
    holders: &[Holder<'_, '_>],
) -> Result<(), String> {
    let olds: BTreeSet<_> = old.iter().map(|entry| entry.fingerprint.clone()).collect();
    let olds = &olds;
    let mut gifts: Vec<BoxFuture<'_, bool>> = Vec::new();
    let mut reached = false;
    for holder in holders {
        if old.iter().all(|entry| holder.has(entry) == Has::No) {
            continue;
        }
        reached |= holder.standing == Standing::Reached;
        gifts.push(Box::pin(async move {
            let (got, told) = hand_to(kind, olds, new, holder).await;
            say(&format!("{}: {told}", holder.name));
            got
        }));
    }
    let given = at_once(AT_ONCE, gifts).await;
    if reached {
        say("Agents that run there use it a few seconds later, without a restart.");
    }
    let missing = given.iter().filter(|got| !**got).count();
    if missing == 0 {
        return Ok(());
    }
    Err(format!(
        "{missing} of {} machines did not get it. `{}` tries them again",
        given.len(),
        give_command(kind, false)
    ))
}

/// Give it to one machine. Returns whether nothing is left to do for that, because it has it, will
/// get it by itself or has another one by now, and what to say.
async fn hand_to(
    kind: &Kind<'_>,
    olds: &BTreeSet<String>,
    new: &Secret,
    holder: &Holder<'_, '_>,
) -> (bool, String) {
    match (&holder.standing, &holder.one) {
        (Standing::Stopped, _) => (true, "stopped, gets it when it starts".to_owned()),
        (Standing::Asleep, _) => (true, "asleep, gets it when it is opened".to_owned()),
        (Standing::Unreachable(why), _) => (false, format!("could not be reached: {why}")),
        (Standing::Reached, None) => (false, "could not be reached".to_owned()),
        (
            Standing::Reached,
            Some(One {
                provider, machine, ..
            }),
        ) => {
            let given = swap(provider, machine, kind.slot, olds, Some(new)).await;
            provider.leave(&machine.id);
            match given {
                Ok(Swapped::Given) => (true, "has it".to_owned()),
                Ok(Swapped::Removed) => (true, NONE_THERE.to_owned()),
                Ok(Swapped::No) => (true, "has another sign-in now, left alone".to_owned()),
                Err(why) => (false, format!("did not get it: {why}")),
            }
        }
    }
}

/// Make a credential for machines, or save one that is piped in, and offer it to those that have an
/// older one. `yes` gives it to them without a question.
pub async fn save(providers: &Providers<'_>, slot: Slot, yes: bool) -> Result<(), String> {
    save_made(providers, slot, yes, &|kind| Box::pin(obtain(kind))).await
}

async fn save_made(
    providers: &Providers<'_>,
    slot: Slot,
    yes: bool,
    make: Make<'_>,
) -> Result<(), String> {
    let kind = kind(providers, slot.kind()).await?;
    let _alone = ledger::alone()?;
    // One that is damaged is replaced by this.
    let (_, before) = kind.known().unwrap_or_default();
    // Before the user signs in for nothing.
    let entries = ledger::read()?;
    let mut secret = Secret::new(&make(&kind).await?);
    let fingerprint = secret.fingerprint();
    let is_new = entries.iter().all(|it| it.fingerprint != fingerprint);
    if is_new {
        // Whatever fails from here on, it can still be ended.
        ledger::keep(&secret)?;
        ledger::change(|entries| {
            entries.push(Entry {
                pending: true,
                ..kind.entry(&secret, now())
            });
        })?;
    }
    let unsaved = |error: String| {
        if is_new {
            format!(
                "{error}\nThe new one is not in use, and may be valid. `bcode machine credentials \
                 revoke {fingerprint}` ends it"
            )
        } else {
            error
        }
    };
    let check = kind.check(&secret).await.map_err(unsaved)?;
    let checked = Checked::of(&check);
    let reason = check
        .reason
        .unwrap_or_else(|| "no reason was told".to_owned());
    match check.standing {
        CredentialStanding::Works => {}
        CredentialStanding::Refused => {
            if is_new {
                ledger::drop_kept(&fingerprint)?;
                ledger::change(|entries| entries.retain(|it| it.fingerprint != fingerprint))?;
            }
            return Err(reason);
        }
        CredentialStanding::Unknown => {
            eprintln!(
                "It is saved, but nobody knows whether it works: {}",
                printable_lines(&reason)
            );
        }
    }
    secret.account.clone_from(&check.account);
    let before = before.filter(|before| before.token != secret.token);
    if let Some(before) = &before {
        ledger::keep(before).map_err(unsaved)?;
    }
    slot.save(&secret).map_err(unsaved)?;
    ledger::change(|entries| {
        // An earlier one that was never used is only one more that is valid now.
        for entry in entries.iter_mut().filter(|it| it.kind == slot.kind()) {
            entry.pending = false;
        }
        let new = kind.entry(&secret, now());
        let old = (entries.iter()).position(|entry| entry.fingerprint == fingerprint);
        let old = old.map(|at| entries.remove(at));
        entries.push(Entry {
            created: old.as_ref().map_or(new.created, |old| old.created),
            ends: (check.ends_at).or_else(|| old.map_or(new.ends, |old| old.ends)),
            ..new
        });
    })?;
    ledger::drop_kept(&fingerprint)?;
    let account = secret.account.as_deref();
    let account = account.map_or_else(
        || ". Its service does not tell whose it is".to_owned(),
        |account| format!(" as {account}"),
    );
    say(&format!(
        "New machines sign in with {} {fingerprint}{account}.",
        kind.told.title
    ));
    if checked.state != Usable::Unknown {
        say(&format!("Now: {}.", checked.words()));
    }
    if let Some(ends) = check.ends_at {
        say(&format!(
            "It ends on {}, also on machines that have it.",
            day(ends)
        ));
    }
    if let Some(before) = before {
        let before = before.fingerprint();
        say(&format!(
            "The earlier one is still valid. `bcode machine credentials revoke {before}` ends it."
        ));
    }
    offer(providers, &kind, &secret, checked.state, yes).await
}

/// Delete the saved copy. This asks no service and no machine.
pub fn forget(slot: Slot, yes: bool) -> Result<(), String> {
    let kind = slot.kind();
    // One that is damaged can be deleted too.
    let saved = slot.saved().ok().flatten();
    let entries = ledger::read()?;
    let fingerprint = saved.as_ref().map(Secret::fingerprint);
    let known = (entries.iter()).find(|entry| Some(&entry.fingerprint) == fingerprint.as_ref());
    if !slot.file().exists() {
        say("None is saved.");
        return Ok(());
    }
    let name = known.map_or_else(|| format!("the saved credential {kind}"), called);
    let lines = [
        "this computer's copy, for good".to_owned(),
        "It stays valid at its service, and machines that have it keep it. To end it, use `bcode \
         machine credentials revoke"
            .to_owned()
            + &format!(" {kind}` instead."),
    ];
    ending::agree_to(("Forget", "forgotten"), &[Lost::of(name, &lines)], yes)?;
    if let Some(secret) = &saved {
        let fingerprint = secret.fingerprint();
        ledger::change(|entries| {
            if entries.iter().all(|entry| entry.fingerprint != fingerprint) {
                entries.push(Entry {
                    kind: kind.to_owned(),
                    title: format!("{kind} credential"),
                    used_by: kind.to_owned(),
                    fingerprint: fingerprint.clone(),
                    account: secret.account.clone(),
                    created: now(),
                    ..Entry::default()
                });
            }
            for entry in entries {
                if entry.fingerprint == fingerprint {
                    entry.forgotten = Some(now());
                }
            }
        })?;
        ledger::drop_kept(&fingerprint)?;
    }
    slot.forget()?;
    say(&format!(
        "It is forgotten here. It stays valid at its service, and machines that have it keep it; \
         `bcode machine credentials revoke {kind}` ends it."
    ));
    Ok(())
}

/// Bring a machine up to date that was not there when a credential was replaced or ended.
pub async fn catch_up(
    provider: &Provider<'_>,
    machine: &Machine,
    record: &mut Record,
) -> Result<(), String> {
    let entries = ledger::read()?;
    let mut problems = Vec::new();
    for slot in Slot::ALL {
        let of_kind = || entries.iter().filter(|entry| entry.kind == slot.kind());
        let saved = slot.saved();
        // One that is about to be replaced is still in use until the new one is saved.
        let in_use = (saved.as_ref().ok())
            .and_then(Option::as_ref)
            .map(Secret::fingerprint);
        let over = |entry: &&Entry| {
            let replaced = entry.replacing && in_use.as_ref() != Some(&entry.fingerprint);
            replaced || entry.has_ended()
        };
        let old: BTreeSet<_> = (of_kind().filter(over))
            .map(|entry| entry.fingerprint.clone())
            .collect();
        let holds = record.holds.get(slot.kind());
        if !old.is_empty() && holds.is_none_or(|holds| !holds.is_disjoint(&old)) {
            let swapped = async {
                // It may have ended before it could be deleted here.
                let current = saved?.filter(|it| !old.contains(&it.fingerprint()));
                let swapped = swap(provider, machine, slot, &old, current.as_ref()).await?;
                Ok::<_, String>((swapped, current))
            };
            let (swapped, current) = match swapped.await {
                Ok(done) => done,
                // It does not keep the other kind there.
                Err(problem) => {
                    problems.push(problem);
                    continue;
                }
            };
            let what = match swapped {
                Swapped::No => None,
                Swapped::Given => Some("got the new credential"),
                Swapped::Removed if current.is_some() => Some("lost its old credential"),
                Swapped::Removed => Some("lost the credential that was ended"),
            };
            if let Some(what) = what {
                eprintln!("{}: {what} {}", machine.name, slot.kind());
            }
            let now = crate::record::load(&provider.info.provider_id, machine);
            record.holds = now.map_or_else(Default::default, |now| now.holds);
        }
        // Nobody would notice before it fails.
        let holds = record.holds.get(slot.kind());
        for entry in of_kind().filter(|entry| !entry.has_ended() && !entry.replacing) {
            let soon = entry.ends.filter(|ends| *ends < now() + SOON);
            if let Some(ends) = soon
                && holds.is_some_and(|holds| holds.contains(&entry.fingerprint))
            {
                eprintln!(
                    "{}: {} ends on {}; `bcode machine credentials replace {}` replaces it",
                    machine.name,
                    printable(&called(entry)),
                    day(ends),
                    entry.kind
                );
            }
        }
    }
    if problems.is_empty() {
        Ok(())
    } else {
        Err(problems.join("; "))
    }
}

#[cfg(all(test, unix))]
mod tests;

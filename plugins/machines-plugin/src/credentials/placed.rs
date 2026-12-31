//! Where credentials are: the saved ones here, and the copies on machines.
//!
//! What a machine does with one is not up to the service: Claude Code reads it from its settings,
//! and Git and `gh` from files. So each kind that machines can get has a place here.
use super::ledger::{self, Entry};
use crate::{
    choose::{LOOKS_AT_ONCE, One, at_once, now},
    claude::{self, SignIn},
    find,
    github::{self, Github},
    held,
    providers::{Provider, Providers},
    record::{self, Record},
    setup, share,
};
use bcode_machine_models::{Machine, MachineState};
use futures_util::future::BoxFuture;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Write as _,
    path::PathBuf,
    time::Duration,
};

/// How long one machine may take to tell what it has.
const LIMIT: Duration = Duration::from_secs(20);
/// Separates an answer from what a login shell prints first.
const MARK: &str = "--- github sign-in ---";

/// The secret itself. It is never shown.
#[derive(Clone, Deserialize, Eq, PartialEq, Serialize)]
pub struct Secret {
    pub token: String,
    pub account: Option<String>,
}

impl std::fmt::Debug for Secret {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "Secret({})", self.fingerprint())
    }
}

impl Secret {
    pub fn new(token: &str) -> Self {
        Self {
            token: token.trim().to_owned(),
            account: None,
        }
    }

    pub fn fingerprint(&self) -> String {
        fingerprint(&self.token)
    }
}

/// Tells two secrets apart, and nothing about them.
fn fingerprint(token: &str) -> String {
    let digest = Sha256::digest(token.as_bytes());
    let four = digest.iter().take(4);
    four.fold(String::new(), |mut text, byte| {
        let _ = write!(text, "{byte:02x}");
        text
    })
}

/// A kind of credential that machines can get.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum Slot {
    Claude,
    Github,
}

impl Slot {
    pub const ALL: [Self; 2] = [Self::Claude, Self::Github];

    pub fn of(kind: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|slot| slot.kind() == kind)
    }

    pub const fn kind(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Github => "github",
        }
    }

    /// The command that makes the first one.
    pub const fn command(self) -> &'static str {
        match self {
            Self::Claude => "bcode machine claude-token",
            Self::Github => "bcode machine github-login",
        }
    }

    /// How machines get a sign-in again after theirs was ended. None gets one before.
    pub const fn ways(self) -> &'static str {
        match self {
            Self::Claude => "`bcode machine claude-token` makes another one",
            Self::Github => github::WAYS,
        }
    }

    pub fn file(self) -> PathBuf {
        match self {
            Self::Claude => claude::token_file(),
            Self::Github => github::file(),
        }
    }

    /// The one that machines get.
    pub fn saved(self) -> Result<Option<Secret>, String> {
        Ok(match self {
            Self::Claude => claude::saved_token()?.map(|token| Secret::new(&token)),
            Self::Github => github::saved()?.map(|Github { token, login }| Secret {
                token,
                account: login,
            }),
        })
    }

    pub fn save(self, secret: &Secret) -> Result<(), String> {
        let text = match self {
            Self::Claude => secret.token.clone(),
            Self::Github => {
                serde_json::to_string(&github(secret)).map_err(|error| error.to_string())?
            }
        };
        let path = self.file();
        claude::write_private(&path, &text)
            .map_err(|error| format!("could not write {}: {error}", path.display()))
    }

    /// Delete the saved one. Returns whether there was any.
    pub fn forget(self) -> Result<bool, String> {
        let path = self.file();
        match std::fs::remove_file(&path) {
            Ok(()) => Ok(true),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(format!("could not delete {}: {error}", path.display())),
        }
    }
}

fn github(secret: &Secret) -> Github {
    Github {
        token: secret.token.clone(),
        login: secret.account.clone(),
    }
}

/// The credentials that a machine got from here and has now.
pub type There = BTreeMap<Slot, Secret>;

/// As a record tells them.
fn fingerprints(there: &There) -> BTreeMap<String, BTreeSet<String>> {
    let of = |slot: &Slot| there.get(slot).map(Secret::fingerprint);
    let each = Slot::ALL.iter();
    each.map(|slot| (slot.kind().to_owned(), of(slot).into_iter().collect()))
        .collect()
}

pub async fn look(provider: &Provider<'_>, machine: &Machine) -> Result<There, String> {
    let command = format!(
        "echo '{MARK}'; {}; echo; {}",
        share::READ_GITHUB,
        claude::read_command()
    );
    let answer = setup::remote(provider, machine, &setup::login(&command), &[]).await?;
    let unexpected = || "unexpected output from the machine".to_owned();
    let (before, settings) = answer.rsplit_once(claude::MARK).ok_or_else(unexpected)?;
    let (_, github) = before.rsplit_once(MARK).ok_or_else(unexpected)?;
    let github = Some(github.trim()).filter(|token| !token.is_empty());
    let claude = claude::token_in(settings)?;
    let there = [(Slot::Claude, claude.as_deref()), (Slot::Github, github)];
    let there = there.into_iter();
    Ok(there
        .filter_map(|(slot, token)| Some((slot, Secret::new(token?))))
        .collect())
}

/// Whether this computer ever gave machines this credential. On a computer that the user already had
/// there may be one of its own.
///
/// # Errors
/// When it cannot be read which ones there were.
pub fn is_from_here(slot: Slot, token: &str) -> Result<bool, String> {
    let one = Secret::new(token).fingerprint();
    let saved = slot.saved()?.map(|saved| saved.fingerprint());
    Ok(saved.as_ref() == Some(&one) || ledger::read()?.iter().any(|it| it.fingerprint == one))
}

/// What became of an old credential on a machine.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Swapped {
    /// It had none of them.
    No,
    /// It has the new one instead.
    Given,
    /// It has none now, because there is no new one or nothing of that kind may go there.
    Removed,
}

/// Have a machine use the `new` one where it has one of the `old` ones, or none.
///
/// # Errors
/// When it is not known to be without the old ones now.
pub async fn swap(
    provider: &Provider<'_>,
    machine: &Machine,
    slot: Slot,
    old: &BTreeSet<String>,
    new: Option<&Secret>,
) -> Result<Swapped, String> {
    let has = |there: &There| (there.get(&slot)).is_some_and(|it| old.contains(&it.fingerprint()));
    let mut there = look(provider, machine).await?;
    let mut swapped = Swapped::No;
    if has(&there) {
        let new = match new {
            Some(_) if held::stays(provider, machine, slot).await? => None,
            new => new,
        };
        swapped = new.map_or(Swapped::Removed, |_| Swapped::Given);
        match slot {
            Slot::Claude => {
                let new = new.map(|new| SignIn::Subscription(new.token.clone()));
                claude::apply(provider, machine, &new.unwrap_or(SignIn::None)).await?;
            }
            Slot::Github => {
                share::swap_github(provider, machine, new.map(github).as_ref()).await?;
            }
        }
        // Agents read it again by themselves. Only what an idle Bcode keeps is begun anew.
        setup::restart_idle(provider, machine).await?;
        there = look(provider, machine).await?;
        if has(&there) {
            return Err("it still has the old one".to_owned());
        }
    }
    record::note_holds(provider, machine, fingerprints(&there))?;
    Ok(swapped)
}

/// Whether a machine has the sign-in of this computer itself, and not one that was made for machines.
/// Earlier versions copied it without a note of that, or of anything that they sent.
pub fn has_copy(record: &Record, slot: Slot) -> bool {
    let Some(holds) = record.holds.get(slot.kind()) else {
        return record.sent.is_some();
    };
    let Ok(made) = ledger::read() else {
        return false;
    };
    let saved = slot.saved().ok().flatten();
    let saved = saved.map(|saved| saved.fingerprint());
    let is_made = |one: &String| {
        saved.as_ref() == Some(one) || made.iter().any(|entry| entry.fingerprint == *one)
    };
    holds.iter().any(|one| !is_made(one))
}

/// Note that a machine is about to get these, before it does: what is under way may be interrupted.
pub fn giving(
    provider: &Provider<'_>,
    machine: &Machine,
    record: &mut Record,
    github: Option<&Github>,
    sign_in: Option<&SignIn>,
) -> Result<(), String> {
    let claude = match sign_in {
        Some(SignIn::Subscription(token)) => Some(token),
        _ => None,
    };
    let tokens = [
        (Slot::Claude, claude),
        (Slot::Github, github.map(|github| &github.token)),
    ];
    let known = record::load(&provider.info.provider_id, machine);
    let before = known.clone();
    // Without a record, nobody would know later that it got any.
    let mut known = known.unwrap_or_else(|| Record {
        sent: None,
        ..record.clone()
    });
    // Only the final save can certify the contents after an interrupted transfer.
    known.sent = None;
    for (slot, token) in tokens {
        // Where nothing is known, that says already that it may have any.
        if let (Some(token), Some(holds)) = (token, known.holds.get_mut(slot.kind())) {
            holds.insert(fingerprint(token));
        }
    }
    record.holds.clone_from(&known.holds);
    if before.as_ref() == Some(&known) {
        return Ok(());
    }
    record::save(provider, machine, &known)
}

/// Note what a machine has after it was sent something. What was noted before goes on to be true
/// when it does not tell.
pub async fn given(provider: &Provider<'_>, machine: &Machine, record: &mut Record) {
    if let Ok(there) = look(provider, machine).await {
        record.holds = fingerprints(&there);
    }
}

/// How a machine is now.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Standing {
    /// It told what it has.
    Reached,
    Stopped,
    Asleep,
    /// Why not.
    Unreachable(String),
}

/// Whether a machine has a credential.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Has {
    Yes,
    /// Nobody noted it.
    Maybe,
    No,
}

/// A machine that was set up from here, with what it has.
pub struct Holder<'b, 'a> {
    /// Unless its provider did not tell of it.
    pub one: Option<One<'b, 'a>>,
    pub provider: String,
    pub id: String,
    pub name: String,
    pub standing: Standing,
    /// Only of one that was reached.
    pub there: There,
    holds: BTreeMap<String, BTreeSet<String>>,
}

impl Holder<'_, '_> {
    pub fn has(&self, entry: &Entry) -> Has {
        match self.holds.get(&entry.kind) {
            None => Has::Maybe,
            Some(holds) if holds.contains(&entry.fingerprint) => Has::Yes,
            Some(_) => Has::No,
        }
    }

    /// Its name, with why it is not used now.
    pub fn told(&self, entry: &Entry) -> String {
        let how = match &self.standing {
            Standing::Reached => String::new(),
            Standing::Stopped => "stopped".to_owned(),
            Standing::Asleep => "asleep".to_owned(),
            Standing::Unreachable(_) => "cannot be reached".to_owned(),
        };
        let maybe = if self.has(entry) == Has::Maybe {
            "may have it"
        } else {
            ""
        };
        let parts: Vec<_> = [&*how, maybe]
            .into_iter()
            .filter(|part| !part.is_empty())
            .collect();
        if parts.is_empty() {
            self.name.clone()
        } else {
            format!("{} ({})", self.name, parts.join(", "))
        }
    }
}

/// Every machine that was set up from here and still exists, with what it has. The running ones are
/// asked. None that sleeps is woken.
pub async fn survey<'b, 'a>(providers: &'b Providers<'a>) -> Vec<Holder<'b, 'a>> {
    let answers = find::asked(providers).await;
    let mut looks: Vec<BoxFuture<'_, _>> = Vec::new();
    for (provider, machine) in &answers.machines {
        // One without a record got nothing from here.
        if let Some(record) = record::load(&provider.info.provider_id, machine) {
            looks.push(Box::pin(holder(provider, machine.clone(), record)));
        }
    }
    let mut holders = at_once(LOOKS_AT_ONCE, looks).await;
    for (known, record) in record::all() {
        let owner = answers.providers.iter().find(|one| known.is_of(one));
        let listed = (answers.machines.iter())
            .any(|(provider, machine)| known.is_of(provider) && machine.id == known.id);
        let gone = record.gone.is_some_and(|gone| gone < crate::cli::now());
        if listed || gone || owner.is_some_and(|owner| answers.is_whole(owner)) {
            continue;
        }
        let mut holds = record.holds.clone();
        let why = owner.map(|owner| {
            let failed = (answers.failed.iter()).find(|(failed, _)| std::ptr::eq(*failed, *owner));
            failed.map_or_else(String::new, |(_, why)| why.clone())
        });
        if why.is_none() {
            // It could stay like this for ever, so only what is known for certain counts.
            for slot in Slot::ALL {
                holds.entry(slot.kind().to_owned()).or_default();
            }
        }
        holders.push(Holder {
            one: None,
            name: record.its_name().unwrap_or(&known.id).to_owned(),
            provider: known.provider,
            id: known.id,
            standing: Standing::Unreachable(
                why.unwrap_or_else(|| "its provider is not enabled".to_owned()),
            ),
            there: There::new(),
            holds,
        });
    }
    holders.sort_by(|one, other| (&one.name, &one.id).cmp(&(&other.name, &other.id)));
    holders
}

async fn holder<'b, 'a>(
    provider: &'b Provider<'a>,
    machine: Machine,
    record: Record,
) -> Holder<'b, 'a> {
    let (mut there, mut holds) = (There::new(), record.holds);
    let (machine, unknown) = match now(provider, &machine).await {
        Ok(now) => (now.unwrap_or(machine), None),
        Err(why) => (machine, Some(why)),
    };
    let standing = match machine.state {
        _ if let Some(why) = unknown => Standing::Unreachable(why),
        _ if provider.is_asleep(&machine) => Standing::Asleep,
        MachineState::Running => {
            let answer = tokio::time::timeout(LIMIT, look(provider, &machine)).await;
            provider.leave(&machine.id);
            match answer {
                Ok(Ok(found)) => {
                    holds = fingerprints(&found);
                    there = found;
                    // It only saves what is asked again.
                    let _ = record::note_holds(provider, &machine, holds.clone());
                    Standing::Reached
                }
                Ok(Err(why)) => Standing::Unreachable(why),
                Err(_) => Standing::Unreachable("it did not answer in time".to_owned()),
            }
        }
        MachineState::Stopped | MachineState::Failed => Standing::Stopped,
        MachineState::Starting | MachineState::Stopping => {
            Standing::Unreachable("it is starting or stopping".to_owned())
        }
    };
    Holder {
        provider: provider.info.provider_id.clone(),
        id: machine.id.clone(),
        name: machine.name.clone(),
        one: Some(One {
            provider,
            machine,
            named: true,
        }),
        standing,
        there,
        holds,
    }
}

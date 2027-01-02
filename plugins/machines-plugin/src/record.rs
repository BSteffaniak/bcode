//! What this computer remembers of each machine it set up. It is kept here, so that a machine cannot
//! ask for more than it was given.
use crate::{
    claude::ClaudeSignIn,
    cli::Typed,
    config::AgentConfig,
    placement::starts::Starts,
    providers::Provider,
    rest::Resting,
    sign_ins::{place::Placed, rules::Way},
    sizing::{Sizing, Stuck},
    work::{GO_ON, InUse, Work},
};
use bcode_machine_models::Machine;
use bcode_session_models::SessionId;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{File, TryLockError},
    io::ErrorKind,
    path::{Path, PathBuf},
};

/// The machine whose work another one took over.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default)]
pub struct TookOver {
    pub provider: String,
    pub machine: String,
    /// The sessions that an earlier version had still to tell to go on. They are read as what the
    /// machine `tells`.
    #[serde(skip_serializing)]
    pub untold: Vec<SessionId>,
    /// Checkouts that could not be put back, so that what was saved is kept.
    pub lacks: Vec<String>,
}

impl TookOver {
    fn is_of(&self, provider: &str, id: &str) -> bool {
        self.provider == provider && self.machine == id
    }

    /// The name of what agents are told after this move. It is the same however often that is tried, and
    /// whoever tries it.
    pub fn its_message(&self) -> String {
        format!("moved-{}-{}", safe(&self.provider), safe(&self.machine))
    }
}

/// The work of a machine is on another one, so that only its own end is left. Nothing leads back from
/// here: whatever becomes of the other one, no new machine is made for this work by itself.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default)]
pub struct Left {
    pub provider: String,
    pub machine: String,
    pub plugin: Option<String>,
    /// Since when, in UNIX seconds.
    pub since: u64,
    /// Why it is still there.
    pub stuck: Option<String>,
    /// It is gone, and what it saved is kept.
    pub is_over: bool,
}

/// What agents of a machine still have to hear after their work moved, or was to move.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default)]
pub struct Tells {
    /// A name that no other has, so that each hears it once.
    pub id: String,
    pub texts: Vec<(SessionId, String)>,
    /// Others wait for a usage limit, and go on once Bcode runs there.
    pub starts: bool,
    /// Why that did not work yet.
    pub stuck: Option<Stuck>,
}

/// How far the work of a machine is on its way to another one. What is recorded of the machine alone
/// decides that.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Stage {
    /// It stays, or nobody moves it by itself any more.
    Stays,
    /// It is to move on once a new machine is ready. Everything goes on until then.
    Prepares,
    /// Its agents were interrupted for that, and all of it is saved.
    Leaves,
    /// The other machine has it.
    Left,
}

/// How far the access of a machine at the broker is.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Access {
    #[default]
    Settled,
    /// It was about to change, so that the machine may use fewer credentials than are noted, and its
    /// identity may not be in place.
    Unfinished,
}

/// The next machine of some work was not right for it, so many times in a row.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default)]
pub struct Refused {
    pub tries: u32,
    pub why: String,
}

/// Pending work for providers that check command storage before handoff.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct Setup {
    /// Only a known preflight interruption is safe to resume automatically.
    #[serde(default)]
    pub before_settings: bool,
    pub needs_settings: bool,
    pub layers: Vec<String>,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(default)]
pub struct Record {
    /// Setup progress is explicit so recovery cannot repeat a sign-in of uncertain outcome.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub setup: Option<Box<Setup>>,
    /// Name of the machine.
    pub name: Option<String>,
    /// What it is called here, where its provider has it under another name: two machines exist for
    /// a while when work moves on, and a provider takes each name once.
    pub called: Option<String>,
    /// That name.
    pub there: Option<String>,
    /// Which machine it goes on for.
    pub took_over: Option<Box<TookOver>>,
    /// Plugin of its provider.
    pub plugin: Option<String>,
    /// UNIX-seconds time after which it is gone, for one that keeps nothing.
    pub gone: Option<u64>,
    /// What it is called at the broker, where it was given access. It stays when the machine is
    /// renamed, and with that its identifier may change. The identifier, when this is not told.
    pub broker: Option<String>,
    /// The broker's credentials that it may use. Nobody noted that in records of earlier versions.
    pub brokered: Option<BTreeSet<String>>,
    /// Whether that is all done.
    pub access: Access,
    /// Whether all that was put there from here is in the record that the computer itself keeps. Only
    /// for one that the user already had.
    pub noted_there: Option<bool>,
    /// Kind of machine.
    pub profile: Option<String>,
    /// What was chosen for Claude Code on this machine alone.
    pub claude: Option<ClaudeSignIn>,
    /// Fingerprint of what it got last.
    pub sent: Option<String>,
    /// What else it was created with, for one that goes on with its work.
    pub with: Vec<String>,
    /// What agents there are told that agents on other machines are not.
    pub instructions: Vec<String>,
    /// Settings of Bcode, as TOML, that only the command which created it was given, or a later
    /// `sync --as-given`. They stay with it, with any keys in them. Nobody noted that in records of
    /// earlier versions.
    pub layer: Option<String>,
    /// Which agent works on its tasks, where that was chosen for this machine alone.
    pub agent: AgentConfig,
    pub plain: bool,
    pub hours: Option<f64>,
    pub project: Option<String>,
    /// The configured target that it was made at.
    pub target: Option<String>,
    /// What the user typed of its place and size, which holds for the one that its work moves on to.
    /// Nobody noted that in records of earlier versions.
    pub typed: Option<Typed>,
    pub origin: Option<String>,
    /// Where it saves its work, when it does.
    pub work: Option<Work>,
    /// Whether its work moves on by itself when it ends.
    pub moves_on: bool,
    /// Why the machine that its work moves on to could not be used so far.
    pub refused: Option<Refused>,
    /// Its work is moving on, with these sessions.
    pub moving: Option<InUse>,
    /// Its work went on elsewhere.
    pub left: Option<Box<Left>>,
    /// Its agents have to be told something.
    pub tells: Option<Box<Tells>>,
    /// Checkouts of which not everything could be saved the last time. It is not deleted for as long.
    pub unsaved: Vec<String>,
    /// Session to show on the machine that work moved on to.
    pub shown: Option<SessionId>,
    /// Fingerprints of the credentials that it has, by their kind. Nothing is known of a kind that
    /// is missing, as in records of earlier versions.
    pub holds: BTreeMap<String, BTreeSet<String>>,
    /// The sign-ins of agents that were placed there, by name, and as `settings-HARNESS` the settings
    /// of those agents.
    pub sign_ins: BTreeMap<String, Placed>,
    /// The ways that were chosen for sign-ins on this machine alone.
    pub ways: BTreeMap<String, Vec<Way>>,
    /// The harnesses whose programs are known to be there.
    pub harnesses: BTreeSet<String>,
    /// The sign-ins of which the user allowed this machine a copy, and those of which they did not.
    pub may_copy: BTreeSet<String>,
    pub no_copy: BTreeSet<String>,
    /// The sign-ins that the user did not want to make on the machine itself when they were asked.
    pub not_there: BTreeSet<String>,
    /// The sign-ins that a use of it did not bring, which the user was told once.
    pub told_to_set_up: BTreeSet<String>,
    /// The sign-ins that private machines share and that no program there could use when it was looked for.
    pub without_program: BTreeSet<String>,
    /// It is off until a usage limit is reset.
    pub resting: Option<Resting>,
    /// UNIX-seconds time until which it is looked at for that, or for its use, when it should be.
    pub may_rest_until: Option<u64>,
    /// It is off because nobody had used it since this UNIX-seconds time. It starts when it is used.
    pub unused_since: Option<u64>,
    /// The user wants it to stay on without being used.
    pub stays_on: bool,
    /// Whether later tasks of its project may use it, where the user said so. Without that, only
    /// one that got its name from Bcode.
    pub reuse: Option<bool>,
    /// The larger size that it gets, or that the user is asked about.
    pub sizing: Box<Sizing>,
    /// Its layers that were finished before their scripts changed.
    pub outdated_layers: Vec<String>,
    #[serde(skip)]
    pub as_read: AsRead,
}

/// The file that a record was read from. The user may delete the machine before it is written again, which
/// must not undo that.
#[derive(Clone, Debug, Default)]
pub struct AsRead(Option<PathBuf>);

/// A record is the same wherever it was read.
impl PartialEq for AsRead {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl Record {
    /// Whether another machine has its work, and with that its name.
    fn is_over(&self, provider: &str, id: &str) -> bool {
        self.left.is_some() || self.moving.is_some() && after(provider, id).is_some()
    }

    pub fn its_name(&self) -> Option<&str> {
        let saved = self.work.as_ref().map(|work| &*work.name);
        self.name.as_deref().or(saved)
    }

    /// Whether it need not have ended by now. The two clocks may differ.
    fn is_still_there(&self) -> bool {
        (self.gone).is_none_or(|gone| gone + 5 * 60 > crate::cli::now())
    }
}

/// What this computer remembers in a test. Every test runs on a thread of its own, so that none sees
/// what another one noted, and what it noted goes with it.
#[cfg(test)]
struct OfTest {
    directory: PathBuf,
    /// Removes the directory at the end, unless the test takes care of its own.
    _made: Option<tempfile::TempDir>,
}

#[cfg(test)]
thread_local! {
    static OF_TEST: std::cell::RefCell<Option<OfTest>> = const { std::cell::RefCell::new(None) };
}

/// Have the records of this test elsewhere.
#[cfg(test)]
pub fn use_directory(directory: PathBuf) {
    OF_TEST.set(Some(OfTest {
        directory,
        _made: None,
    }));
}

#[cfg(not(test))]
pub fn directory() -> PathBuf {
    bcode_config::default_state_dir().join("machines")
}

/// Tests leave what this computer remembers alone.
#[cfg(test)]
pub fn directory() -> PathBuf {
    OF_TEST.with_borrow_mut(|of_test| {
        let of_test = of_test.get_or_insert_with(|| {
            // A task on such a thread would look for the records of its test in vain.
            let thread = std::thread::current();
            assert_ne!(thread.name(), Some("tokio-rt-worker"), "no test's thread");
            let made = tempfile::tempdir().expect("directory");
            OfTest {
                directory: made.path().join("machines"),
                _made: Some(made),
            }
        });
        of_test.directory.clone()
    })
}

/// A provider's identifier in the names of files. It has no `-`.
fn safe(provider: &str) -> String {
    provider.replace(|letter: char| !letter.is_ascii_alphanumeric(), "_")
}

fn file(provider: &str, id: &str) -> PathBuf {
    file_in(&directory(), provider, id)
}

/// The file about a machine in a directory that has one for each.
pub fn file_in(directory: &Path, provider: &str, id: &str) -> PathBuf {
    directory.join(format!("{}-{id}.json", safe(provider)))
}

/// Locked by whoever uses the machine from this computer.
pub fn use_file(provider: &str, id: &str) -> PathBuf {
    directory().join(format!("{}-{id}.use", safe(provider)))
}

/// Held by the start that a machine is for, until an agent has its task. Nobody else takes it for as
/// long, and the system releases it when that process ends.
pub struct Claim {
    _file: Locked,
}

/// Claim a machine, unless another start has it.
pub fn claim(provider: &str, id: &str) -> Option<Claim> {
    claim_file(&claimed(provider, id, "claim")).ok()?
}

/// The file that whoever claims a machine for this locks.
fn claimed(provider: &str, id: &str, what: &str) -> PathBuf {
    directory().join(format!("{}-{id}.{what}", safe(provider)))
}

/// Returns nothing when another process has it.
fn claim_file(path: &Path) -> Result<Option<Claim>, String> {
    let lock = || {
        std::fs::create_dir_all(directory())?;
        let file = File::create(path)?;
        match file.try_lock() {
            Ok(()) => Ok(Some(Claim {
                _file: Locked::new(file),
            })),
            Err(TryLockError::WouldBlock) => Ok(None),
            Err(TryLockError::Error(error)) => Err(error),
        }
    };
    lock().map_err(|error: std::io::Error| format!("could not lock {}: {error}", path.display()))
}

/// Claim that a machine gets another size, unless another process sees to that.
pub fn claim_size(provider: &str, id: &str) -> Option<Claim> {
    claim_file(&claimed(provider, id, "size")).ok()?
}

/// Claim to move the work of a machine on, unless another process does that.
///
/// # Errors
/// When nobody can tell.
pub fn claim_move(provider: &str, id: &str) -> Result<Option<Claim>, String> {
    claim_file(&claimed(provider, id, "move"))
}

/// Claim the same for a machine that gets another name: of its own work, and of what came or comes to it.
/// Returns nothing when any of that moves just now.
///
/// # Errors
/// When nobody can tell, or its name means another one by now.
pub fn claim_name(provider: &str, machine: &Machine) -> Result<Option<Vec<Claim>>, String> {
    let before = load(provider, machine).and_then(|record| record.took_over);
    let before = before.map(|it| (it.provider, it.machine));
    let start = Starts::here().read().of(provider, &machine.id).cloned();
    let comes = start.and_then(|start| start.moves);
    let comes = comes.map(|it| (it.provider, it.machine));
    let own = (provider.to_owned(), machine.id.clone());
    let all: BTreeSet<_> = [Some(own), before, comes].into_iter().flatten().collect();
    let claims = all.iter().map(|(provider, id)| claim_move(provider, id));
    let claims: Option<Vec<_>> = claims.collect::<Result<_, _>>()?;
    if claims.is_some() {
        is_same(provider, machine)?;
    }
    Ok(claims)
}

/// Hold this while a machine is deleted that the user named: no work arrives there, or leaves it, for as
/// long.
///
/// # Errors
/// When its name means another one by now, as its work moved on since the user named it.
pub fn is_to_end(provider: &str, machine: &Machine) -> Result<Option<Claim>, String> {
    let _alone = alone()?;
    is_same(provider, machine)?;
    claim_file(&claimed(provider, &machine.id, "ends"))
}

/// Fails when the name of a machine means another one by now, as its work moved on since it was looked up.
fn is_same(provider: &str, machine: &Machine) -> Result<(), String> {
    let name = &machine.name;
    let is_other = load(provider, machine).is_some_and(|record| {
        let is_over = record.is_over(provider, &machine.id);
        match record.called {
            Some(called) if is_over => format!("{called}{BEFORE}") != *name,
            Some(called) => called != *name,
            None => is_over && !name.ends_with(BEFORE),
        }
    });
    if is_other {
        Err(has_moved(name))
    } else {
        Ok(())
    }
}

/// As `is_to_end`, for saved work whose machine is gone.
///
/// # Errors
/// When the work is on another machine by now.
pub fn work_is_to_end(work: &Work) -> Result<Option<Claim>, String> {
    let _alone = alone()?;
    let has_left = read(&file(&work.provider, &work.machine)).is_some_and(|it| it.left.is_some());
    if !has_left && after(&work.provider, &work.machine).is_some() {
        return Err(has_moved(&work.name));
    }
    claim_file(&claimed(&work.provider, &work.machine, "ends"))
}

fn has_moved(name: &str) -> String {
    format!(
        "the work of {name} just moved on to another machine, which has that name now, so nothing was \
         done. Try again to mean that one"
    )
}

/// Whether the user deletes this machine just now.
fn ends(provider: &str, id: &str) -> Result<bool, String> {
    let path = claimed(provider, id, "ends");
    Ok(path.exists() && claim_file(&path)?.is_none())
}

/// What looks at a machine told about its use. Apart from its record, as each look writes it.
pub fn idle_file(provider: &str, id: &str) -> PathBuf {
    directory().join(format!("{}-{id}.idle", safe(provider)))
}

/// What looks at a machine told about its memory and disk, for the same reason.
pub fn short_file(provider: &str, id: &str) -> PathBuf {
    directory().join(format!("{}-{id}.short", safe(provider)))
}

/// How the user names a machine: its name, which may follow its provider, as in `boat/web`.
#[derive(Clone, Copy, Debug)]
pub struct Named<'a> {
    pub provider: Option<&'a str>,
    pub name: &'a str,
}

impl<'a> Named<'a> {
    pub fn new(text: &'a str) -> Self {
        match text.split_once('/') {
            Some((provider, name)) => Self {
                provider: Some(provider),
                name,
            },
            None => Self {
                provider: None,
                name: text,
            },
        }
    }

    pub fn may_be_on(&self, provider: &str) -> bool {
        self.provider
            .is_none_or(|named| safe(named) == safe(provider))
    }

    /// Whether a provider's machine of this name is meant.
    pub fn is(&self, provider: &str, name: &str) -> bool {
        self.name == name && self.may_be_on(provider)
    }

    /// Whether this work was done on that machine.
    pub fn did(&self, work: &Work) -> bool {
        self.is(&work.provider, &work.name)
    }
}

/// A machine that a record is about.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct Known {
    /// As in the file's name.
    pub provider: String,
    pub id: String,
    /// Unknown in records of earlier versions.
    pub plugin: Option<String>,
}

impl Known {
    #[cfg(test)]
    pub fn new(provider: &str, id: &str, with_plugin: bool) -> Self {
        Self {
            provider: provider.to_owned(),
            id: id.to_owned(),
            plugin: with_plugin.then(|| format!("plugin.{provider}")),
        }
    }

    pub fn is_of(&self, provider: &Provider<'_>) -> bool {
        self.provider == safe(&provider.info.provider_id)
    }
}

/// The machines recorded under a name, without those that must have ended by now. A record of an
/// earlier version may not tell the name, so that it may be of any machine of its provider.
pub fn named(named: Named<'_>) -> Vec<Known> {
    named_in(&directory(), named)
}

fn named_in(directory: &Path, named: Named<'_>) -> Vec<Known> {
    known(directory, named)
        .filter(|(_, record)| record.is_still_there())
        .map(|(known, _)| known)
        .collect()
}

/// The records that may be of a machine.
fn known(directory: &Path, named: Named<'_>) -> impl Iterator<Item = (Known, Record)> {
    all_in(directory).filter(move |(known, record)| {
        let is_it = record.its_name().is_none_or(|name| name == named.name);
        is_it && named.may_be_on(&known.provider)
    })
}

fn all_in(directory: &Path) -> impl Iterator<Item = (Known, Record)> {
    records(directory).filter_map(|(path, record)| {
        let (provider, id) = path.file_stem()?.to_str()?.split_once('-')?;
        let known = Known {
            provider: provider.to_owned(),
            id: id.to_owned(),
            plugin: record.plugin.clone(),
        };
        Some((known, record))
    })
}

/// Every record, unless it is of a machine whose name is not known.
pub fn all() -> Vec<(Known, Record)> {
    let directory = directory();
    let every = all_in(&directory);
    every.filter(|(_, it)| it.its_name().is_some()).collect()
}

/// Every machine that is remembered, without those that must have ended by now.
pub fn all_still_there() -> Vec<(Known, Record)> {
    all_in(&directory())
        .filter(|(_, record)| record.is_still_there())
        .collect()
}

/// Every machine that is remembered.
pub fn known_all() -> Vec<(Known, Record)> {
    all_in(&directory()).collect()
}

/// Every record of a machine, also of one that must have ended.
///
/// # Errors
/// When machines of several providers are meant.
pub fn all_named(named: Named<'_>) -> Result<Vec<(Known, Record)>, String> {
    all_named_in(&directory(), named)
}

fn all_named_in(directory: &Path, named: Named<'_>) -> Result<Vec<(Known, Record)>, String> {
    let name = named.name;
    let found: Vec<_> = known(directory, named)
        .filter(|(_, record)| record.its_name().is_some())
        .collect();
    let providers: BTreeSet<_> = found.iter().map(|(known, _)| &*known.provider).collect();
    if providers.len() > 1 {
        let each: Vec<_> = providers.iter().map(|on| format!("{on}/{name}")).collect();
        return Err(format!(
            "machines of several providers are remembered as {name}; name one of {}",
            each.join(", ")
        ));
    }
    Ok(found)
}

/// What else is noted of a machine is beside its record, and may be JSON too.
fn records(directory: &Path) -> impl Iterator<Item = (PathBuf, Record)> {
    std::fs::read_dir(directory)
        .into_iter()
        .flatten()
        .filter_map(|entry| {
            let path = entry.ok()?.path();
            if path.extension().is_none_or(|its| its != "json") {
                return None;
            }
            let record = read(&path)?;
            Some((path, record))
        })
}

fn read(path: &Path) -> Option<Record> {
    let mut record: Record = serde_json::from_slice(&std::fs::read(path).ok()?).ok()?;
    if let Some(before) = &mut record.took_over
        && !before.untold.is_empty()
    {
        let untold = std::mem::take(&mut before.untold).into_iter();
        let tells = record.tells.get_or_insert_with(|| {
            Box::new(Tells {
                id: before.its_message(),
                ..Tells::default()
            })
        });
        (tells.texts).extend(untold.map(|session| (session, GO_ON.to_owned())));
    }
    record.as_read = AsRead(Some(path.to_owned()));
    Some(record)
}

/// The names of all machines that are remembered.
pub fn names() -> Vec<String> {
    let directory = directory();
    let names = records(&directory).filter_map(|(_, record)| record.its_name().map(str::to_owned));
    names.collect()
}

/// The machine's record, or nothing when there is none to read, as when another computer set it up.
pub fn load(provider: &str, machine: &Machine) -> Option<Record> {
    read(&file(provider, &machine.id))
}

pub fn save(provider: &Provider<'_>, machine: &Machine, record: &Record) -> Result<(), String> {
    let record = noted(provider, machine, record);
    write(&provider.info.provider_id, &machine.id, &record)
}

/// The machine's record, or a new one that only has its name.
pub fn load_or_new(provider: &str, machine: &Machine) -> Record {
    load(provider, machine).unwrap_or_else(|| Record {
        name: Some(machine.name.clone()),
        ..Record::default()
    })
}

/// Whether there is a record of the machine.
pub fn is_known(provider: &str, id: &str) -> bool {
    file(provider, id).exists()
}

/// Whether the work of this machine moves on by itself.
pub fn moves_on(provider: &str, id: &str) -> bool {
    let mut all = with_work().into_iter();
    all.any(|(work, record)| {
        record.stage() != Stage::Stays && work.provider == provider && work.machine == id
    })
}

impl Record {
    pub fn stage(&self) -> Stage {
        let moves = self.moves_on || self.sizing.moves().is_some();
        match (&self.left, &self.moving) {
            (Some(left), _) if left.is_over => Stage::Stays,
            (Some(_), _) => Stage::Left,
            (None, Some(_)) if moves => Stage::Leaves,
            (None, None) if moves => Stage::Prepares,
            (None, _) => Stage::Stays,
        }
    }

    /// Its work is on this machine now.
    fn leaves_for(&mut self, there: &Known, now: u64) {
        self.moves_on = false;
        self.moving = None;
        self.resting = None;
        self.refused = None;
        self.tells = None;
        *self.sizing = Sizing::default();
        self.left = Some(Box::new(Left {
            provider: there.provider.clone(),
            machine: there.id.clone(),
            plugin: there.plugin.clone(),
            since: now,
            ..Left::default()
        }));
    }
}

/// The machine `there` has the work of the one that its record names. From here on that one only ends.
pub fn has_left(there: &Known, before: &TookOver, now: u64) -> Result<(), String> {
    let _alone = alone()?;
    left_alone(there, before, now)
}

/// The same for whoever is `alone`.
fn left_alone(there: &Known, before: &TookOver, now: u64) -> Result<(), String> {
    let Some(mut record) = read(&file(&before.provider, &before.machine)) else {
        return Ok(());
    };
    if record.left.is_some() {
        return Ok(());
    }
    // An earlier version noted only here that others wait for a usage limit. Whoever starts Bcode there
    // twice does no harm.
    let waits = (record.moving.as_ref()).is_some_and(|in_use| !in_use.limited.is_empty());
    if waits && let Some(mut new) = read(&file(&there.provider, &there.id)) {
        let tells = new.tells.get_or_insert_with(|| {
            Box::new(Tells {
                id: before.its_message(),
                ..Tells::default()
            })
        });
        tells.starts = true;
        write_alone(&there.provider, &there.id, &new)?;
    }
    record.leaves_for(there, now);
    write_alone(&before.provider, &before.machine, &record)
}

/// What became of work that was put onto another machine.
pub enum Arrival {
    /// It is on that one, which has the name now, and this record.
    There(Machine, Box<Record>),
    /// It was there already.
    Left,
    /// It does not move any more: the user deleted its machine, or wants it to stay.
    Stays,
}

/// Note that a machine has this work, if that still moves. `takes` tells the new record what the old one
/// has now. Nobody changes either of them meanwhile.
///
/// # Errors
/// When one of them is being deleted, or that cannot be noted.
pub fn arrives(
    work: &Work,
    provider: &Provider<'_>,
    machine: &Machine,
    takes: impl FnOnce(&Record, &mut Record),
) -> Result<Arrival, String> {
    let own = &provider.info.provider_id;
    let _alone = alone()?;
    if ends(&work.provider, &work.machine)? || ends(own, &machine.id)? {
        return Err(format!("{} is being deleted", work.name));
    }
    let Some(old) = read(&file(&work.provider, &work.machine)) else {
        return Ok(Arrival::Stays);
    };
    match old.stage() {
        Stage::Leaves => {}
        Stage::Left => return Ok(Arrival::Left),
        Stage::Prepares | Stage::Stays => return Ok(Arrival::Stays),
    }
    let ledger = Starts::here().read();
    let next = ledger.of(own, &machine.id);
    if next.is_none_or(|next| next.moves.is_none()) {
        return Err(format!("{} was given up, or is gone", machine.name));
    }
    let mut new = load(own, machine).unwrap_or_default();
    let name = &work.name;
    new.there = Some(machine.name.clone());
    new.called = Some(name.clone());
    if let Some(its) = &mut new.work {
        its.name.clone_from(name);
    }
    takes(&old, &mut new);
    let machine = Machine {
        name: name.clone(),
        ..machine.clone()
    };
    let new = noted(provider, &machine, &new);
    write_alone(own, &machine.id, &new)?;
    Ok(Arrival::There(machine, Box::new(new)))
}

/// The machine that took over the work of this one, with its record.
pub fn after(provider: &str, id: &str) -> Option<(Known, Record)> {
    all_in(&directory()).find(|(_, record)| {
        (record.took_over.as_ref()).is_some_and(|before| before.is_of(provider, id))
    })
}

/// Ends the name of a machine whose work another one has under that name.
const BEFORE: &str = "-before";

/// What machines are called here whose provider has them under other names.
pub struct Called {
    provider: String,
    records: Vec<(Known, Record)>,
}

impl Called {
    pub fn on(provider: &str) -> Self {
        let mut records = known_all();
        records.retain(|(known, record)| {
            record.took_over.is_some() || known.provider == safe(provider)
        });
        Self {
            provider: provider.to_owned(),
            records,
        }
    }

    /// The machine under the name that it has here.
    pub fn name(&self, mut machine: Machine) -> Machine {
        let its = safe(&self.provider);
        let own = (self.records.iter())
            .find(|(known, _)| known.provider == its && known.id == machine.id);
        let Some((_, own)) = own else {
            return machine;
        };
        if let Some(called) = own.called.as_ref().filter(|it| **it != machine.name) {
            let there = format!("called {} there", machine.name);
            machine.detail = Some(match machine.detail {
                Some(detail) => format!("{detail}, {there}"),
                None => there,
            });
            machine.name.clone_from(called);
        }
        // The other one has its name from the moment that it has the work.
        let is_over = own.left.is_some()
            || own.moving.is_some()
                && (self.records.iter())
                    .filter_map(|(_, record)| record.took_over.as_ref())
                    .any(|before| before.is_of(&self.provider, &machine.id));
        if is_over {
            machine.name.push_str(BEFORE);
        }
        machine
    }
}

/// Note which credentials a machine has, if there is a record of it.
pub fn note_holds(
    provider: &Provider<'_>,
    machine: &Machine,
    holds: BTreeMap<String, BTreeSet<String>>,
) -> Result<(), String> {
    let id = &provider.info.provider_id;
    let _alone = alone()?;
    match load(id, machine) {
        Some(record) if record.holds != holds => {
            write_alone(id, &machine.id, &Record { holds, ..record })
        }
        _ => Ok(()),
    }
}

/// Note what a machine has of the sign-in of this name, here and in its `record`, whatever becomes of
/// the command. Without a record there, nobody would know later that it got any.
pub fn note_sign_in(
    provider: &Provider<'_>,
    machine: &Machine,
    record: &mut Record,
    name: &str,
    placed: Option<&Placed>,
) -> Result<(), String> {
    let set = |record: &mut Record| match placed {
        Some(placed) => drop(record.sign_ins.insert(name.to_owned(), placed.clone())),
        None => drop(record.sign_ins.remove(name)),
    };
    set(record);
    let id = &provider.info.provider_id;
    let _alone = alone()?;
    let mut known = load(id, machine).unwrap_or_else(|| Record {
        sent: None,
        ..record.clone()
    });
    set(&mut known);
    write_alone(id, &machine.id, &noted(provider, machine, &known))
}

/// A record with what is known of the machine now.
fn noted(provider: &Provider<'_>, machine: &Machine, record: &Record) -> Record {
    let gone = machine.stops_at.filter(|_| provider.info.disposable);
    Record {
        name: Some(machine.name.clone()),
        plugin: Some(provider.plugin_id().to_owned()),
        gone: gone.or(record.gone),
        ..record.clone()
    }
}

/// What a machine is called at the broker, unless that name is another's: one that was renamed keeps
/// the name that it had, and its identifier may have become free since.
pub fn broker_name(provider: &str, machine: &Machine) -> Option<String> {
    broker_name_in(&directory(), provider, &machine.id)
}

fn broker_name_in(directory: &Path, provider: &str, id: &str) -> Option<String> {
    let own = file_in(directory, provider, id);
    let known = std::fs::read(&own).ok();
    let known = known.and_then(|text| serde_json::from_slice::<Record>(&text).ok());
    if let Some(name) = known.and_then(|record| record.broker) {
        return Some(name);
    }
    let is_free = !records(directory)
        .any(|(path, record)| path != own && record.broker.as_deref() == Some(id));
    is_free.then(|| id.to_owned())
}

/// The same for one that is about to be given access. It gets another name when its own is taken.
pub fn new_broker_name(provider: &Provider<'_>, machine: &Machine) -> String {
    new_broker_name_in(&directory(), &provider.info.provider_id, &machine.id)
}

fn new_broker_name_in(directory: &Path, provider: &str, id: &str) -> String {
    if let Some(name) = broker_name_in(directory, provider, id) {
        return name;
    }
    // One without a name there goes by its identifier.
    let taken: BTreeSet<_> = records(directory)
        .filter_map(|(path, record)| {
            let id = || Some(path.file_stem()?.to_str()?.split_once('-')?.1.to_owned());
            record.broker.or_else(id)
        })
        .collect();
    let names = (2..).map(|number| format!("{id}-{number}"));
    names
        .into_iter()
        .find(|name| !taken.contains(name))
        .unwrap_or_else(|| id.to_owned())
}

/// Have a machine's record go with it when its identifier or name changed. Whatever another process
/// noted meanwhile is kept.
pub fn rename(provider: &Provider<'_>, old: &Machine, new: &Machine) -> Result<bool, String> {
    let id = &provider.info.provider_id;
    let _alone = alone()?;
    let broker = broker_name(id, old);
    let Some(mut record) = load(id, old) else {
        return Ok(false);
    };
    if new.id != old.id {
        record.broker = record.broker.or(broker);
    }
    record.called = None;
    record.there = None;
    if let Some(work) = &mut record.work {
        new.name.clone_into(&mut work.name);
        new.id.clone_into(&mut work.machine);
    }
    write_alone(id, &new.id, &noted(provider, new, &record))?;
    if new.id != old.id {
        follow(id, old, new, &record)?;
        remove(id, &old.id)?;
    }
    Ok(true)
}

/// Have the machines that this one has the work of, or that have its work, know it by its new identifier.
fn follow(id: &str, old: &Machine, new: &Machine, record: &Record) -> Result<(), String> {
    if let Some(before) = &record.took_over {
        let there = Known {
            provider: safe(id),
            id: new.id.clone(),
            plugin: record.plugin.clone(),
        };
        left_alone(&there, before, crate::cli::now())?;
        if let Some(mut other) = read(&file(&before.provider, &before.machine))
            && let Some(left) = other.left.as_mut().filter(|left| left.machine == old.id)
        {
            left.machine.clone_from(&new.id);
            write_alone(&before.provider, &before.machine, &other)?;
        }
    }
    if let Some((known, mut after)) = after(id, &old.id)
        && let Some(before) = &mut after.took_over
    {
        before.machine.clone_from(&new.id);
        write_alone(&known.provider, &known.id, &after)?;
    }
    Ok(())
}

/// A file whose lock ends with this. Closing the file alone may end it later: a program that another
/// thread is just starting has the file too, until that program runs.
#[derive(Debug)]
pub struct Locked(File);

impl Locked {
    /// This file, which is locked already.
    pub const fn new(file: File) -> Self {
        Self(file)
    }
}

impl Drop for Locked {
    fn drop(&mut self) {
        // Closing it ends the lock too, if a little later.
        let _ = self.0.unlock();
    }
}

/// Nobody else on this computer changes a record until the file is dropped.
pub fn alone() -> Result<std::fs::File, String> {
    let path = directory().join("records.lock");
    let lock = || {
        std::fs::create_dir_all(directory())?;
        let file = std::fs::File::create(&path)?;
        file.lock()?;
        Ok(file)
    };
    lock().map_err(|error: std::io::Error| format!("could not lock {}: {error}", path.display()))
}

/// As `save`, for a machine that may be gone.
pub fn save_for(work: &Work, record: &Record) -> Result<(), String> {
    write(&work.provider, &work.machine, record)
}

/// Write what may have been read a while ago. One that was forgotten since stays so.
fn write(provider: &str, id: &str, record: &Record) -> Result<(), String> {
    let _alone = alone()?;
    let path = file(provider, id);
    if record.as_read.0.as_ref() == Some(&path) && !path.exists() {
        return Ok(());
    }
    write_alone(provider, id, record)
}

fn write_alone(provider: &str, id: &str, record: &Record) -> Result<(), String> {
    let path = file(provider, id);
    let text = serde_json::to_string(record).map_err(|error| error.to_string())?;
    crate::claude::write_private(&path, &text)
        .map_err(|error| format!("could not write {}: {error}", path.display()))
}

/// The machines that save their work, also those that ended. The last to end comes first.
pub fn with_work() -> Vec<(Work, Record)> {
    let mut found: Vec<_> = records(&directory())
        .filter_map(|(_, record)| Some((record.work.clone()?, record)))
        .collect();
    found.sort_by_key(|(work, _)| std::cmp::Reverse(work.ends));
    found
}

pub fn forget(provider: &str, id: &str) -> Result<(), String> {
    let _alone = alone()?;
    // With this record goes what tells that it has the work of another machine, which must not move on
    // once more for that.
    let known = known_all().into_iter();
    for (it, record) in known.filter(|(it, _)| it.provider == safe(provider) && it.id == id) {
        if let Some(before) = &record.took_over {
            left_alone(&it, before, crate::cli::now())?;
        }
    }
    // An earlier version may have noted only here what agents on the new one still wait for.
    if let Some((there, new)) = after(provider, id)
        && let Some(before) = &new.took_over
    {
        left_alone(&there, before, crate::cli::now())?;
    }
    remove(provider, id)
}

fn remove(provider: &str, id: &str) -> Result<(), String> {
    crate::look::forget(provider, id);
    // Whoever holds it keeps it.
    let _ = std::fs::remove_file(use_file(provider, id));
    let _ = std::fs::remove_file(idle_file(provider, id));
    let _ = std::fs::remove_file(short_file(provider, id));
    for what in ["claim", "size", "move", "ends"] {
        let _ = std::fs::remove_file(claimed(provider, id, what));
    }
    match std::fs::remove_file(file(provider, id)) {
        Err(error) if error.kind() != ErrorKind::NotFound => Err(error.to_string()),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_lock_ends_with_its_holder_though_another_program_has_the_file() {
        let directory = tempfile::tempdir().expect("directory");
        let path = directory.path().join("lock");
        let file = File::create(&path).expect("file");
        file.lock().expect("locked");
        // As a program has it that is just being started.
        let theirs = file.try_clone().expect("the same file");
        let held = Locked::new(file);
        let next = File::create(&path).expect("file");
        assert!(next.try_lock().is_err());
        drop(held);
        assert!(next.try_lock().is_ok());
        drop(theirs);
    }

    #[test]
    fn a_name_tells_whom_to_ask() {
        let directory = tempfile::tempdir().expect("directory");
        let now = crate::cli::now();
        for (file, text) in [
            (
                "one-bx_a-b.json",
                r#"{"name":"web","plugin":"plugin.one"}"#.to_owned(),
            ),
            (
                "one-bx_c.json",
                r#"{"name":"api","plugin":"plugin.one"}"#.to_owned(),
            ),
            (
                "two-1.json",
                format!(
                    r#"{{"name":"web","plugin":"plugin.two","gone":{}}}"#,
                    now + 60
                ),
            ),
            (
                "two-2.json",
                format!(
                    r#"{{"name":"web","plugin":"plugin.two","gone":{}}}"#,
                    now - 3600
                ),
            ),
            (
                "two-3.json",
                r#"{"profile":"of an earlier version"}"#.to_owned(),
            ),
            ("one-bx_c.idle", r#"{"since":1,"seen":1}"#.to_owned()),
            ("watch.log", "web".to_owned()),
        ] {
            std::fs::write(directory.path().join(file), text).expect("record");
        }
        let found = |text| {
            let mut found = named_in(directory.path(), Named::new(text));
            found.sort_by(|one, other| one.id.cmp(&other.id));
            found
        };
        let web = Known::new("two", "1", true);
        // It may be of any machine there.
        let nameless = Known::new("two", "3", false);
        let other = Known::new("one", "bx_a-b", true);
        assert_eq!(found("web"), [web.clone(), nameless.clone(), other.clone()]);
        assert_eq!(found("two/web"), [web, nameless]);
        assert_eq!(found("one/web"), [other]);

        let all = |text| all_named_in(directory.path(), Named::new(text));
        let error = all("web").expect_err("two providers");
        assert!(error.ends_with("name one of one/web, two/web"));
        assert_eq!(all("two/web").expect("records").len(), 2);
        assert_eq!(all("api").expect("record").len(), 1);
        assert_eq!(all("two/api"), Ok(Vec::new()));
    }
}

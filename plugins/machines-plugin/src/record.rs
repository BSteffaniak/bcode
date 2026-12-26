//! What this computer remembers of each machine it set up. It is kept here, so that a machine cannot
//! ask for more than it was given.
use crate::{
    claude::ClaudeSignIn,
    config::AgentConfig,
    providers::Provider,
    rest::Resting,
    work::{InUse, Work},
};
use bcode_machine_models::Machine;
use bcode_session_models::SessionId;
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeSet,
    io::ErrorKind,
    path::{Path, PathBuf},
};

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(default)]
pub struct Record {
    /// Name of the machine.
    pub name: Option<String>,
    /// Plugin of its provider.
    pub plugin: Option<String>,
    /// UNIX-seconds time after which it is gone, for one that keeps nothing.
    pub gone: Option<u64>,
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
    /// Which agent works on its tasks, where that was chosen for this machine alone.
    pub agent: AgentConfig,
    pub plain: bool,
    pub hours: Option<f64>,
    pub project: Option<String>,
    pub origin: Option<String>,
    /// Where it saves its work, when it does.
    pub work: Option<Work>,
    /// Whether its work moves on by itself when it ends.
    pub moves_on: bool,
    /// Its work is moving on, with these sessions.
    pub moving: Option<InUse>,
    /// Session to show on the machine that work moved on to.
    pub shown: Option<SessionId>,
    /// It is off until a usage limit is reset.
    pub resting: Option<Resting>,
    /// UNIX-seconds time until which it is looked at for that, when it should be.
    pub may_rest_until: Option<u64>,
}

impl Record {
    fn its_name(&self) -> Option<&str> {
        let saved = self.work.as_ref().map(|work| &*work.name);
        self.name.as_deref().or(saved)
    }
}

#[cfg(test)]
thread_local! {
    static DIRECTORY: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
}

/// Have the records of this test elsewhere.
#[cfg(test)]
pub fn use_directory(directory: PathBuf) {
    DIRECTORY.set(Some(directory));
}

pub fn directory() -> PathBuf {
    #[cfg(test)]
    if let Some(directory) = DIRECTORY.with_borrow(Clone::clone) {
        return directory;
    }
    bcode_config::default_state_dir().join("machines")
}

/// A provider's identifier in the names of files. It has no `-`.
fn safe(provider: &str) -> String {
    provider.replace(|letter: char| !letter.is_ascii_alphanumeric(), "_")
}

fn file(provider: &str, id: &str) -> PathBuf {
    directory().join(format!("{}-{id}.json", safe(provider)))
}

/// Locked by whoever uses the machine from this computer.
pub fn use_file(provider: &str, id: &str) -> PathBuf {
    directory().join(format!("{}-{id}.use", safe(provider)))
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

    fn may_be_on(&self, provider: &str) -> bool {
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
#[derive(Clone, Debug, Eq, PartialEq)]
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
        // The two clocks may differ.
        .filter(|(_, record)| (record.gone).is_none_or(|gone| gone + 5 * 60 > crate::cli::now()))
        .map(|(known, _)| known)
        .collect()
}

/// The records that may be of a machine.
fn known(directory: &Path, named: Named<'_>) -> impl Iterator<Item = (Known, Record)> {
    known_in(directory).filter(move |(known, record)| {
        named.may_be_on(&known.provider) && record.its_name().is_none_or(|name| name == named.name)
    })
}

fn known_in(directory: &Path) -> impl Iterator<Item = (Known, Record)> {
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

/// Every machine that is remembered.
pub fn known_all() -> Vec<(Known, Record)> {
    known_in(&directory()).collect()
}

/// Every record of a machine, also of one that must have ended, for dropping them.
pub fn all_named(named: Named<'_>) -> Result<Vec<(Known, Record)>, String> {
    all_named_in(&directory(), named)
}

fn all_named_in(directory: &Path, named: Named<'_>) -> Result<Vec<(Known, Record)>, String> {
    let name = named.name;
    let found: Vec<_> = known(directory, named)
        .filter(|(_, record)| record.its_name().is_some())
        .collect();
    let providers: BTreeSet<_> = found.iter().map(|(known, _)| &*known.provider).collect();
    if providers.is_empty() {
        return Err(format!("this computer remembers no machine called {name}"));
    }
    if providers.len() > 1 {
        let each: Vec<_> = providers.iter().map(|on| format!("{on}/{name}")).collect();
        return Err(format!(
            "machines of several providers are remembered as {name}; name one of {}",
            each.join(", ")
        ));
    }
    Ok(found)
}

fn records(directory: &Path) -> impl Iterator<Item = (PathBuf, Record)> {
    std::fs::read_dir(directory)
        .into_iter()
        .flatten()
        .filter_map(|entry| {
            let path = entry.ok()?.path();
            let record = serde_json::from_slice(&std::fs::read(&path).ok()?).ok()?;
            Some((path, record))
        })
}

/// The machine's record, or nothing when there is none to read, as when another computer set it up.
pub fn load(provider: &str, machine: &Machine) -> Option<Record> {
    let text = std::fs::read(file(provider, &machine.id)).ok()?;
    serde_json::from_slice(&text).ok()
}

pub fn save(provider: &Provider<'_>, machine: &Machine, record: &Record) -> Result<(), String> {
    let info = &provider.info;
    let gone = machine.stops_at.filter(|_| info.disposable);
    let record = Record {
        name: Some(machine.name.clone()),
        plugin: Some(provider.plugin_id().to_owned()),
        gone: gone.or(record.gone),
        ..record.clone()
    };
    write(&info.provider_id, &machine.id, &record)
}

/// As `save`, for a machine that may be gone.
pub fn save_for(work: &Work, record: &Record) -> Result<(), String> {
    write(&work.provider, &work.machine, record)
}

fn write(provider: &str, id: &str, record: &Record) -> Result<(), String> {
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
    // Whoever holds it keeps it.
    let _ = std::fs::remove_file(use_file(provider, id));
    match std::fs::remove_file(file(provider, id)) {
        Err(error) if error.kind() != ErrorKind::NotFound => Err(error.to_string()),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
        assert!(all("two/api").is_err());
    }
}

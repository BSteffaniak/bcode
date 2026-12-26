//! What this computer remembers of each machine it set up. It is kept here, so that a machine cannot
//! ask for more than it was given.
use crate::{
    claude::ClaudeSignIn,
    config::AgentConfig,
    work::{InUse, Work},
};
use bcode_machine_models::Machine;
use bcode_session_models::SessionId;
use serde::{Deserialize, Serialize};
use std::{io::ErrorKind, path::PathBuf};

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(default)]
pub struct Record {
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
}

pub fn directory() -> PathBuf {
    bcode_config::default_state_dir().join("machines")
}

fn file(provider: &str, id: &str) -> PathBuf {
    let safe = |text: &str| text.replace(|letter: char| !letter.is_ascii_alphanumeric(), "_");
    directory().join(format!("{}-{id}.json", safe(provider)))
}

/// The machine's record, or nothing when there is none to read, as when another computer set it up.
pub fn load(provider: &str, machine: &Machine) -> Option<Record> {
    let text = std::fs::read(file(provider, &machine.id)).ok()?;
    serde_json::from_slice(&text).ok()
}

pub fn save(provider: &str, machine: &Machine, record: &Record) -> Result<(), String> {
    write(provider, &machine.id, record)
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
    let mut found: Vec<_> = std::fs::read_dir(directory())
        .into_iter()
        .flatten()
        .filter_map(|entry| {
            let text = std::fs::read(entry.ok()?.path()).ok()?;
            let record: Record = serde_json::from_slice(&text).ok()?;
            Some((record.work.clone()?, record))
        })
        .collect();
    found.sort_by_key(|(work, _)| std::cmp::Reverse(work.ends));
    found
}

pub fn forget(provider: &str, id: &str) -> Result<(), String> {
    match std::fs::remove_file(file(provider, id)) {
        Err(error) if error.kind() != ErrorKind::NotFound => Err(error.to_string()),
        _ => Ok(()),
    }
}

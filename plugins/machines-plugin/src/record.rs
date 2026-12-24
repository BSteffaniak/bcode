//! What this computer remembers of each machine it set up. It is kept here, so that a machine cannot
//! ask for more than it was given.
use crate::claude::ClaudeSignIn;
use bcode_machine_models::Machine;
use serde::{Deserialize, Serialize};
use std::{io::ErrorKind, path::PathBuf};

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default)]
pub struct Record {
    /// Kind of machine.
    pub profile: Option<String>,
    /// What was chosen for Claude Code on this machine alone.
    pub claude: Option<ClaudeSignIn>,
    /// Fingerprint of what it got last.
    pub sent: Option<String>,
}

fn file(provider: &str, machine: &Machine) -> PathBuf {
    let safe = |text: &str| text.replace(|letter: char| !letter.is_ascii_alphanumeric(), "_");
    bcode_config::default_state_dir()
        .join("machines")
        .join(format!("{}-{}.json", safe(provider), machine.id))
}

/// The machine's record, or nothing when another computer set it up.
pub fn load(provider: &str, machine: &Machine) -> Option<Record> {
    let text = std::fs::read(file(provider, machine)).ok()?;
    serde_json::from_slice(&text).ok()
}

pub fn save(provider: &str, machine: &Machine, record: &Record) -> Result<(), String> {
    let path = file(provider, machine);
    let text = serde_json::to_string(record).map_err(|error| error.to_string())?;
    crate::claude::write_private(&path, &text)
        .map_err(|error| format!("could not write {}: {error}", path.display()))
}

pub fn forget(provider: &str, machine: &Machine) -> Result<(), String> {
    match std::fs::remove_file(file(provider, machine)) {
        Err(error) if error.kind() != ErrorKind::NotFound => Err(error.to_string()),
        _ => Ok(()),
    }
}

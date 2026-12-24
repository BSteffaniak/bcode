//! `[plugins.config."bcode.machines"]`. Every setting is optional.
use crate::claude::ClaudeSignIn;
use serde::Deserialize;
use std::path::PathBuf;

const PLUGIN_ID: &str = "bcode.machines";

/// Defaults for new machines.
#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct MachinesConfig {
    /// Provider used when several are ready.
    pub provider: Option<String>,
    /// Name of the machine new ones copy.
    pub copy_of: Option<String>,
    /// Provider's name for the size.
    pub size: Option<String>,
    /// Hours until a machine stops by itself.
    pub hours: Option<f64>,
    /// Bcode for machines that come without it: a Linux program, or a release archive. By default
    /// the published release.
    pub bcode: Option<PathBuf>,
    /// Files and directories to copy, relative to the home directory here and there.
    pub files: Vec<String>,
    /// Whether commits made on a machine carry the author of this one.
    pub git_author: bool,
    /// What Claude Code signs in with. By default a saved subscription token, else the broker.
    pub claude: Option<ClaudeSignIn>,
    /// Local shell script to run on each new machine.
    pub setup: Option<PathBuf>,
    /// Gives each new machine its own access to the owner's auth broker.
    pub broker: Option<BrokerConfig>,
}

/// How new machines sign in.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BrokerConfig {
    /// The broker's origin.
    pub url: String,
    /// Identity file of a device that owns the broker, made by `bcode auth-broker init`.
    pub owner_device: PathBuf,
    /// Broker credential Claude Code uses.
    pub claude: Option<String>,
    /// Broker credential Codex uses.
    pub codex: Option<String>,
    /// Broker credential Git uses for GitHub.
    pub github: Option<String>,
    /// Most input and output tokens each machine may use in a UTC day.
    pub daily_tokens: Option<u64>,
}

impl MachinesConfig {
    /// Read the user's settings.
    pub fn load() -> Result<Self, String> {
        let config = bcode_config::load_config().map_err(|error| error.to_string())?;
        config.plugins.config.get(PLUGIN_ID).map_or_else(
            || Ok(Self::default()),
            |settings| {
                settings
                    .clone()
                    .try_into()
                    .map_err(|error| format!("invalid [plugins.config.\"{PLUGIN_ID}\"]: {error}"))
            },
        )
    }
}

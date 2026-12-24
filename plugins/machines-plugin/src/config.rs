//! `[plugins.config."bcode.machines"]`. Every setting is optional.
use crate::claude::ClaudeSignIn;
use bcode_config::{BcodeConfig, ConfigLoadOverrides};
use serde::Deserialize;
use std::{collections::BTreeMap, path::PathBuf};

const PLUGIN_ID: &str = "bcode.machines";
/// How many of the default configuration files, the last ones, belong to the repository.
const REPOSITORY_FILES: usize = 2;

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
    /// Profile of new machines that are created without naming one.
    pub profile: Option<String>,
    /// Kinds of machines, by name.
    pub profiles: BTreeMap<String, ProfileConfig>,
    /// What profiles are made of, by name.
    pub layers: BTreeMap<String, LayerConfig>,
}

/// One kind of machine. What it leaves out is as in the general settings.
#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ProfileConfig {
    /// Layers its machines have.
    pub layers: Vec<String>,
    /// Provider to create them with.
    pub provider: Option<String>,
    /// Name of the machine they copy.
    pub copy_of: Option<String>,
    /// Provider's name for the size.
    pub size: Option<String>,
    /// Hours until a machine stops by itself.
    pub hours: Option<f64>,
}

/// A script that leaves something useful on a machine: either `run` or `script`.
#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LayerConfig {
    /// Layers that have to be there first.
    pub needs: Vec<String>,
    /// The script itself.
    pub run: Option<String>,
    /// Local file that holds the script.
    pub script: Option<PathBuf>,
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
    /// The settings of new machines with the named profile, or the usual one, and its layers.
    pub fn with_profile(mut self, named: Option<&str>) -> Result<(Self, Vec<String>), String> {
        let Some(name) = named.or(self.profile.as_deref()) else {
            return Ok((self, Vec::new()));
        };
        let profile = self
            .profiles
            .remove(name)
            .ok_or_else(|| format!("no machine profile is called {name}"))?;
        if profile.provider.is_some() && profile.provider != self.provider {
            // Sizes and machines to copy belong to the provider they were meant for.
            self.provider = profile.provider;
            self.size = None;
            self.copy_of = None;
        }
        self.copy_of = profile.copy_of.or(self.copy_of);
        self.size = profile.size.or(self.size);
        self.hours = profile.hours.or(self.hours);
        Ok((self, profile.layers))
    }

    /// Read the user's settings. They decide what runs on machines that are signed in as the user
    /// and what is copied there, so nothing in a repository can set or change them.
    pub fn load() -> Result<Self, String> {
        let mut overrides = ConfigLoadOverrides::from_environment();
        overrides.exclusive_config_path = bcode_config::process_exclusive_config_path();
        let paths = bcode_config::default_config_paths();
        let users = &paths[..paths.len().saturating_sub(REPOSITORY_FILES)];
        let users = bcode_config::load_config_from_paths_with_overrides(users, &overrides)
            .map_err(|error| error.to_string())?;
        Self::read(&users)
    }

    fn read(config: &BcodeConfig) -> Result<Self, String> {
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

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> MachinesConfig {
        serde_json::from_value(serde_json::json!({
            "provider": "one", "size": "big", "copy_of": "base", "hours": 2.0, "profile": "web",
            "profiles": {
                "web": {"layers": ["web"], "hours": 5.0},
                "other": {"provider": "two"},
                "bare": {}
            }
        }))
        .expect("settings")
    }

    #[test]
    fn a_profile_changes_only_what_it_names() {
        let (web, layers) = config().with_profile(None).expect("usual");
        assert_eq!(layers, ["web"]);
        assert_eq!(web.hours, Some(5.0));
        assert_eq!(web.size.as_deref(), Some("big"));
        assert_eq!(web.copy_of.as_deref(), Some("base"));
        let (bare, layers) = config().with_profile(Some("bare")).expect("bare");
        assert_eq!(layers, Vec::<String>::new());
        assert_eq!(bare.hours, Some(2.0));
        assert!(config().with_profile(Some("missing")).is_err());
    }

    #[test]
    fn sizes_and_copies_stay_with_their_provider() {
        let (other, _) = config().with_profile(Some("other")).expect("other");
        assert_eq!(other.provider.as_deref(), Some("two"));
        assert_eq!((other.size, other.copy_of), (None, None));
    }

    #[test]
    fn the_last_files_are_the_repositorys() {
        let repository = tempfile::tempdir().expect("directory");
        std::fs::create_dir(repository.path().join(".git")).expect("repository");
        let paths = bcode_config::default_config_paths_from(repository.path());
        let (users, repositorys) = paths.split_at(paths.len() - REPOSITORY_FILES);
        assert!(
            repositorys
                .iter()
                .all(|path| path.starts_with(repository.path()))
        );
        assert!(!users.iter().any(|path| path.starts_with(repository.path())));
    }
}

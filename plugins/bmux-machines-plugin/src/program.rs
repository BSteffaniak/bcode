//! Which `bmux` is run, and which of its servers it asks.
//!
//! A pane of BMUX has the places of its own server in its environment. This provider answers in a
//! server of Bcode that serves every terminal, but has the environment of the one that happened to
//! start it. So by default nothing of that is passed on, and every terminal gets the same computers.
//! What reaches a computer runs in yet another process, and is told the choice.
use serde::Deserialize;
use std::{
    ffi::OsString,
    path::{Path, PathBuf},
    process::Command,
};

pub const PLUGIN_ID: &str = "bcode.bmux-machines";
/// How many of the default configuration files, the last ones, belong to the repository. What is in
/// one may not name a program.
const REPOSITORY_FILES: usize = 2;
const RUNTIME_DIR: &str = "BMUX_RUNTIME_DIR";
/// What makes a `bmux` use another server, or other files, than those of the user.
const PLACES: [&str; 11] = [
    RUNTIME_DIR,
    "BMUX_RUNTIME_NAME",
    "BMUX_SOCKET",
    "BMUX_TARGET",
    "BMUX_CONFIG",
    "BMUX_CONFIG_DIR",
    "BMUX_CONFIG_TOML",
    "BMUX_DATA_DIR",
    "BMUX_STATE_DIR",
    "BMUX_LOG_DIR",
    "BMUX_SLOT_NAME",
];

/// Which server a `bmux` asks, and whose files it reads.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub enum Server {
    /// The user's own, wherever this runs.
    #[default]
    Usual,
    /// That of the environment, such as of the pane.
    Inherited,
    /// The one with this runtime directory, with the user's own files.
    At(PathBuf),
}

impl Server {
    /// As it is written in the settings and passed on.
    pub fn read(text: &str) -> Result<Self, String> {
        match text {
            "auto" => Ok(Self::Usual),
            "inherit" => Ok(Self::Inherited),
            path if Path::new(path).is_absolute() => Ok(Self::At(path.into())),
            _ => Err(format!(
                "`server` is \"auto\", \"inherit\" or the absolute path of a runtime directory of \
                 bmux, not \"{text}\""
            )),
        }
    }
}

/// A `bmux` to run.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Program {
    pub path: PathBuf,
    pub server: Server,
}

impl Default for Program {
    fn default() -> Self {
        Self::at("bmux")
    }
}

impl Program {
    pub fn at(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            server: Server::default(),
        }
    }

    pub fn command(&self) -> Command {
        let mut command = Command::new(&self.path);
        if self.server != Server::Inherited {
            for name in PLACES {
                command.env_remove(name);
            }
        }
        if let Server::At(directory) = &self.server {
            command.env(RUNTIME_DIR, directory);
        }
        command
    }

    /// The options that tell the choice to `bcode bmux-machines reach`. None for the usual one.
    pub fn words(&self) -> Vec<String> {
        let mut words = Vec::new();
        if self.path != Self::default().path {
            words.extend(["--bmux".to_owned(), self.path.display().to_string()]);
        }
        let server = match &self.server {
            Server::Usual => return words,
            Server::Inherited => "inherit".to_owned(),
            Server::At(directory) => directory.display().to_string(),
        };
        words.extend(["--server".to_owned(), server]);
        words
    }

    /// The user's choice.
    pub fn chosen() -> Result<Self, String> {
        let failed = |error: String| format!("invalid [plugins.config.\"{PLUGIN_ID}\"]: {error}");
        let mut files = bcode_config::default_config_paths();
        files.truncate(files.len().saturating_sub(REPOSITORY_FILES));
        let mut overrides = bcode_config::ConfigLoadOverrides::from_environment();
        overrides.exclusive_config_path = bcode_config::process_exclusive_config_path();
        let config = bcode_config::load_config_from_paths_with_overrides(&files, &overrides)
            .map_err(|error| failed(error.to_string()))?;
        Self::of(config.plugins.config.get(PLUGIN_ID).cloned()).map_err(failed)
    }

    fn of(settings: Option<toml::Value>) -> Result<Self, String> {
        #[derive(Default, Deserialize)]
        #[serde(default, deny_unknown_fields)]
        struct Settings {
            program: Option<PathBuf>,
            server: Option<String>,
        }
        let settings: Settings = match settings {
            Some(settings) => settings
                .try_into()
                .map_err(|error: toml::de::Error| error.message().to_owned())?,
            None => Settings::default(),
        };
        let usual = Self::default();
        let path = settings.program.unwrap_or(usual.path);
        // A relative path would mean another program in every directory.
        if path.components().count() != 1 && !path.is_absolute() {
            return Err("`program` is a name or an absolute path".to_owned());
        }
        let server = settings.server.as_deref().map(Server::read).transpose()?;
        Ok(Self {
            path,
            server: server.unwrap_or(usual.server),
        })
    }
}

impl From<PathBuf> for Program {
    fn from(path: PathBuf) -> Self {
        Self::at(path)
    }
}

impl From<OsString> for Program {
    fn from(path: OsString) -> Self {
        Self::at(path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{collections::BTreeMap, ffi::OsStr};

    fn read(text: &str) -> Result<Program, String> {
        Program::of(Some(toml::Value::Table(
            toml::from_str(text).expect("toml"),
        )))
    }

    #[test]
    fn it_can_be_chosen() {
        assert_eq!(Program::of(None), Ok(Program::default()));
        assert_eq!(read(""), Ok(Program::default()));
        let chosen = read("program = \"/opt/bmux\"\nserver = \"/run/bmux\"").expect("settings");
        assert_eq!(chosen.path, Path::new("/opt/bmux"));
        assert_eq!(chosen.server, Server::At("/run/bmux".into()));
        assert_eq!(
            read("server = \"inherit\"").expect("settings").server,
            Server::Inherited
        );
        for wrong in [
            "server = \"newest\"",
            "server = \"run/bmux\"",
            "program = \"./bmux\"",
            "programm = \"bmux\"",
        ] {
            assert!(read(wrong).is_err(), "{wrong}");
        }
    }

    #[test]
    fn the_pane_that_started_bcode_does_not_choose_the_server() {
        let changes = |server| {
            let command = Program {
                server,
                ..Program::default()
            }
            .command();
            let changes = command.get_envs();
            changes
                .map(|(name, value)| (name.to_owned(), value.map(OsStr::to_owned)))
                .collect::<BTreeMap<_, _>>()
        };
        let usual = changes(Server::Usual);
        assert!(usual.values().all(Option::is_none));
        for name in PLACES {
            assert!(usual.contains_key(OsStr::new(name)), "{name}");
        }
        assert!(changes(Server::Inherited).is_empty());
        let mut there = changes(Server::At("/run/bmux".into()));
        let directory = there.remove(OsStr::new(RUNTIME_DIR));
        assert_eq!(directory, Some(Some("/run/bmux".into())));
        assert!(there.values().all(Option::is_none));
    }
}

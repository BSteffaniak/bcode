#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Whether the plugins that a repository brings may run.
//!
//! A repository can hold plugins in `.bcode/plugins`, and its `bcode.toml` can enable them. They are
//! native code with the rights of the user, so who clones a repository must not run them by
//! starting Bcode in it. [`standing`] is the one place that decides: every process asks it for the
//! directory to load them from, and gets one only for what the user approved.
//!
//! An answer belongs to the plugin directory, by its canonical path, and an approval also to the
//! contents of every file below it. The approved files are copied into the user's state and load
//! from there, so nothing that changes in the repository after the check can take their place; a
//! change there is another set of plugins, which nobody approved yet.
//!
//! This crate loads and runs nothing, and does not know what a plugin is: it compares and copies
//! files.

mod contents;
mod store;

use std::collections::BTreeSet;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use bcode_config::{BcodeConfig, RepositoryPlugins as Policy};
use bcode_plugin_models::PluginSelection;

pub use contents::Contents;
pub use store::{Answer, Candidate, PluginName, Record, records};

/// Where a repository has its plugins, below its root.
const PLUGIN_DIRECTORY: [&str; 2] = [".bcode", "plugins"];

/// The plugin directory of a repository.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Repository {
    /// The canonical path of the plugin directory.
    directory: PathBuf,
    /// The repository as it was asked for, canonical.
    root: PathBuf,
}

/// What may happen with the plugins of the repository that Bcode runs in.
#[derive(Debug)]
pub enum Standing {
    /// There are none.
    Absent,
    /// They load from `root`, and from nowhere else.
    Loads {
        /// Whose they are.
        repository: Repository,
        /// The directory to discover them in.
        root: PathBuf,
        /// Identifies their files.
        digest: String,
    },
    /// The user has not said yet whether they may load.
    Unanswered {
        /// Whose they are.
        repository: Repository,
        /// The user approved other files there before.
        changed: bool,
    },
    /// The user said that they never load, for this repository or for all.
    Refused,
    /// What is there cannot be read, so it does not load.
    Unreadable {
        /// Whose they are.
        repository: Repository,
        /// Why.
        error: io::Error,
    },
}

impl Repository {
    /// The plugin directory of the repository at `root`, or `None` when it has none or has the
    /// user's own there.
    ///
    /// # Errors
    ///
    /// Returns an error when the directory cannot be resolved.
    pub fn at(root: &Path) -> io::Result<Option<Self>> {
        let found = |result: io::Result<PathBuf>| match result {
            Ok(path) => Ok(Some(path)),
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                ) =>
            {
                Ok(None)
            }
            Err(error) => Err(error),
        };
        let Some(directory) = found(
            root.join(PLUGIN_DIRECTORY[0])
                .join(PLUGIN_DIRECTORY[1])
                .canonicalize(),
        )?
        else {
            return Ok(None);
        };
        let own = found(
            bcode_config::default_config_dir()
                .join("plugins")
                .canonicalize(),
        )?;
        if own.as_ref() == Some(&directory) || !directory.is_dir() {
            return Ok(None);
        }
        Ok(Some(Self {
            directory,
            root: root.canonicalize()?,
        }))
    }

    /// The canonical path of the plugin directory.
    #[must_use]
    pub fn directory(&self) -> &Path {
        &self.directory
    }

    /// The canonical path of the repository.
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The names of the directories that may hold a plugin each. They are the plugins' ids.
    #[must_use]
    pub fn plugin_ids(&self) -> BTreeSet<String> {
        plugin_ids(&self.directory)
    }

    /// Whether `selection` enables any plugin that may be there.
    #[must_use]
    pub fn is_selected(&self, selection: &PluginSelection) -> bool {
        self.plugin_ids().iter().any(|id| selection.is_enabled(id))
    }

    /// Whether its plugins may load, by `policy` and the answers in `state`.
    fn standing(self, policy: Policy, state: &Path) -> Standing {
        if policy == Policy::Never {
            return Standing::Refused;
        }
        let record = store::read(state, &self.directory);
        if record
            .as_ref()
            .is_some_and(|record| record.answer == Answer::Never)
        {
            return Standing::Refused;
        }
        let files = match Contents::of(&self.directory) {
            Ok(files) if files.is_empty() => return Standing::Absent,
            Ok(files) => files,
            Err(error) => {
                return Standing::Unreadable {
                    repository: self,
                    error,
                };
            }
        };
        if policy == Policy::Allow {
            return Standing::Loads {
                root: self.directory.clone(),
                digest: files.digest(),
                repository: self,
            };
        }
        let approved = record.map(|record| record.files);
        if approved.as_ref() == Some(&files) {
            let root = store::copy(state, &self.directory, &files);
            // What is loaded is what was approved, also when the copy was damaged since.
            if Contents::of(&root).is_ok_and(|copied| copied == files) {
                return Standing::Loads {
                    root,
                    digest: files.digest(),
                    repository: self,
                };
            }
        }
        Standing::Unanswered {
            changed: approved.is_some_and(|approved| approved != files),
            repository: self,
        }
    }

    /// Copy what is there now into the user's state, to look at it and to approve exactly that.
    ///
    /// # Errors
    ///
    /// Returns an error when a file cannot be read or copied, or there are too many.
    pub fn candidate(&self) -> io::Result<Candidate> {
        Candidate::of(self, &bcode_config::default_state_dir())
    }

    /// Never load the plugins of this repository, whatever they become.
    ///
    /// # Errors
    ///
    /// Returns an error when the answer cannot be written.
    pub fn refuse(&self) -> io::Result<()> {
        let refused = store::refuse(&bcode_config::default_state_dir(), &self.directory);
        decide_again();
        refused
    }
}

/// Forget the answer for the plugin directory `directory`, which may be gone by now. Returns whether
/// there was one.
///
/// # Errors
///
/// Returns an error when the answer cannot be removed.
pub fn forget(directory: &Path) -> io::Result<bool> {
    let forgotten = store::forget(&bcode_config::default_state_dir(), directory);
    decide_again();
    forgotten
}

/// Everything that a decision depends on besides the files.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Question {
    root: PathBuf,
    policy: Policy,
    state: PathBuf,
}

/// The last decision of this process.
static DECIDED: Mutex<Option<(Question, Arc<Standing>)>> = Mutex::new(None);

fn decided() -> MutexGuard<'static, Option<(Question, Arc<Standing>)>> {
    DECIDED.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The next [`standing`] looks at the files and the answer anew.
fn decide_again() {
    *decided() = None;
}

/// Whether the plugins of the repository that this process runs in may load, and from where.
///
/// A process decides once and keeps to it, so that all its parts have the same plugins, until it
/// gives an answer itself. [`standing_now`] looks again.
#[must_use]
pub fn standing() -> Arc<Standing> {
    let Some(question) = Question::here() else {
        return Arc::new(Standing::Absent);
    };
    let mut decided = decided();
    if let Some((earlier, standing)) = decided.as_ref()
        && *earlier == question
    {
        return Arc::clone(standing);
    }
    let standing = Arc::new(question.decide());
    *decided = Some((question, Arc::clone(&standing)));
    drop(decided);
    standing
}

/// [`standing`], as a process that starts now decides it.
#[must_use]
pub fn standing_now() -> Standing {
    Question::here().map_or(Standing::Absent, |question| question.decide())
}

impl Question {
    fn here() -> Option<Self> {
        Some(Self {
            root: std::env::current_dir().ok()?,
            policy: bcode_config::repository_plugins(),
            state: bcode_config::default_state_dir(),
        })
    }

    fn decide(&self) -> Standing {
        standing_at(&self.root, self.policy, &self.state)
    }
}

fn standing_at(root: &Path, policy: Policy, state: &Path) -> Standing {
    match Repository::at(root) {
        Ok(None) => Standing::Absent,
        Ok(Some(repository)) => repository.standing(policy, state),
        Err(error) => Standing::Unreadable {
            repository: Repository {
                directory: root.join(PLUGIN_DIRECTORY[0]).join(PLUGIN_DIRECTORY[1]),
                root: root.to_owned(),
            },
            error,
        },
    }
}

impl Standing {
    /// Identifies the plugins of a repository that a process with `config` runs: empty when it
    /// runs none. A client and its daemon run the same ones when these are equal.
    #[must_use]
    pub fn identity(&self, config: &BcodeConfig) -> String {
        // Without the bundled plugins, which no plugin of a repository stands in for.
        let selection = PluginSelection::from(config);
        match self {
            Self::Loads { root, digest, .. }
                if plugin_ids(root).iter().any(|id| selection.is_enabled(id)) =>
            {
                digest.clone()
            }
            _ => String::new(),
        }
    }
}

fn plugin_ids(directory: &Path) -> BTreeSet<String> {
    std::fs::read_dir(directory)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| entry.path().is_dir())
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| !name.starts_with('.'))
        .collect()
}

#[cfg(test)]
mod tests;

//! A small versioned file in which a terminal client remembers how the user arranged it.
//!
//! The file is TOML with a `version` at its top, and holds presentation choices only. What it
//! means belongs to the client. This module owns when it is read, written and left alone.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize, de::DeserializeOwned};

use crate::{LayersError, user_state::write_atomically};

/// The part of every such file that this module reads itself.
#[derive(Default, Deserialize)]
#[serde(default)]
struct Versioned {
    version: u32,
}

/// The file of one client, or of one of its places.
///
/// * It is replaced as a whole, so that no reader ever sees half of it.
/// * What did not change is not written again.
/// * A file that a newer version of the client wrote is neither read nor replaced. Only
///   [`Self::remove`] ends that.
#[derive(Debug)]
pub struct StateFile {
    path: PathBuf,
    /// Versions that the client reads.
    versions: &'static [u32],
    /// What is in the file, as far as this client knows.
    last: Option<String>,
    /// The file is from a newer version of the client.
    newer: bool,
}

impl StateFile {
    /// The file at `path`, of which the client reads these `versions`.
    #[must_use]
    pub const fn new(path: PathBuf, versions: &'static [u32]) -> Self {
        Self {
            path,
            versions,
            last: None,
            newer: false,
        }
    }

    /// Where it is.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// What was saved. Nothing when the file is missing, cannot be read, is damaged or has a
    /// version that the client does not read.
    pub fn load<T: DeserializeOwned>(&mut self) -> Option<T> {
        let text = std::fs::read_to_string(&self.path).ok()?;
        let version = toml::from_str::<Versioned>(&text).ok()?.version;
        if !self.versions.contains(&version) {
            self.newer = self.versions.iter().all(|known| version > *known);
            return None;
        }
        toml::from_str(&text).ok()
    }

    /// Take `state` for what is in the file already, so that it is written once it changes.
    pub fn assume_saved(&mut self, state: &impl Serialize) {
        self.last = toml::to_string(state).ok();
    }

    /// Save `state`, which must have a `version`. Returns whether the file was written.
    ///
    /// # Errors
    ///
    /// * [`LayersError::Io`] when the file cannot be written.
    /// * [`LayersError::Composition`] when `state` has no TOML form.
    pub fn save(&mut self, state: &impl Serialize) -> Result<bool, LayersError> {
        let text = toml::to_string(state).map_err(|error| LayersError::Composition {
            message: format!("{}: {error}", self.path.display()),
        })?;
        if self.newer || self.last.as_deref() == Some(&*text) {
            return Ok(false);
        }
        write_atomically(&self.path, text.as_bytes()).map_err(|source| LayersError::Io {
            path: self.path.clone(),
            source,
        })?;
        self.last = Some(text);
        Ok(true)
    }

    /// Forget what was saved, whichever version wrote it.
    ///
    /// # Errors
    ///
    /// * [`LayersError::Io`] when the file is there and cannot be removed.
    pub fn remove(&mut self) -> Result<(), LayersError> {
        match std::fs::remove_file(&self.path) {
            Err(source) if source.kind() != std::io::ErrorKind::NotFound => Err(LayersError::Io {
                path: self.path.clone(),
                source,
            }),
            _ => {
                self.last = None;
                self.newer = false;
                Ok(())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, Deserialize, PartialEq, Serialize)]
    struct Arranged {
        version: u32,
        width: u16,
    }

    const WIDE: Arranged = Arranged {
        version: 2,
        width: 80,
    };

    fn file(directory: &tempfile::TempDir) -> StateFile {
        StateFile::new(directory.path().join("client/layout.toml"), &[1, 2])
    }

    #[test]
    fn what_was_saved_is_there_again_and_written_once() {
        let directory = tempfile::tempdir().expect("directory");
        let mut first = file(&directory);
        assert_eq!(first.load::<Arranged>(), None);
        assert!(first.save(&WIDE).expect("saved"));
        assert!(!first.save(&WIDE).expect("nothing changed"));
        assert_eq!(file(&directory).load(), Some(WIDE));
    }

    #[test]
    fn what_is_assumed_to_be_saved_is_not_written() {
        let directory = tempfile::tempdir().expect("directory");
        let mut state = file(&directory);
        state.assume_saved(&WIDE);
        assert!(!state.save(&WIDE).expect("nothing changed"));
        assert!(!state.path().exists());
    }

    #[test]
    fn the_file_of_a_newer_version_is_left_alone_until_it_is_removed() {
        let directory = tempfile::tempdir().expect("directory");
        let mut state = file(&directory);
        std::fs::create_dir_all(state.path().parent().expect("parent")).expect("directory");
        let newer = "version = 3\nwidth = \"wide\"\n";
        std::fs::write(state.path(), newer).expect("written");
        assert_eq!(state.load::<Arranged>(), None);
        assert!(!state.save(&WIDE).expect("left alone"));
        assert_eq!(std::fs::read_to_string(state.path()).expect("read"), newer);
        state.remove().expect("removed");
        assert!(state.save(&WIDE).expect("saved"));
    }

    #[test]
    fn a_damaged_file_is_replaced() {
        let directory = tempfile::tempdir().expect("directory");
        let mut state = file(&directory);
        std::fs::create_dir_all(state.path().parent().expect("parent")).expect("directory");
        std::fs::write(state.path(), "version = [").expect("written");
        assert_eq!(state.load::<Arranged>(), None);
        assert!(state.save(&WIDE).expect("saved"));
        assert_eq!(state.load(), Some(WIDE));
    }
}

//! A small versioned file in which a terminal client remembers how the user arranged it.
//!
//! The file is TOML with a `version` at its top, and holds presentation choices only. What it
//! means belongs to the client. This module owns when it is read, written and left alone.

use std::{
    path::{Path, PathBuf},
    sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError},
    thread::JoinHandle,
    time::Duration,
};

use serde::{Deserialize, Serialize, de::DeserializeOwned};

use crate::{LayersError, user_state::write_atomically};

/// The part of every such file that this module reads itself.
#[derive(Default, Deserialize)]
#[serde(default)]
struct Versioned {
    version: u32,
}

/// How long further changes are waited for before one is written.
const PAUSE: Duration = Duration::from_millis(300);

/// What a [`StateFile`] and the thread that writes it share.
#[derive(Debug, Default)]
struct Desk {
    waiting: Mutex<Waiting>,
    /// Somebody waits for the thread to be done.
    hurry: Condvar,
}

#[derive(Debug, Default)]
struct Waiting {
    /// What is to be written. Only the newest matters.
    text: Option<String>,
    /// A thread takes that up.
    writes: bool,
    hurries: bool,
    failed: Option<std::io::Error>,
}

impl Desk {
    fn waiting(&self) -> MutexGuard<'_, Waiting> {
        self.waiting.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Write what waits, each time after a pause, until nothing does.
    fn write(&self, path: &Path) {
        loop {
            let (mut waiting, _) = self
                .hurry
                .wait_timeout_while(self.waiting(), PAUSE, |waiting| !waiting.hurries)
                .unwrap_or_else(PoisonError::into_inner);
            let Some(text) = waiting.text.take() else {
                waiting.writes = false;
                return;
            };
            drop(waiting);
            let failed = write_atomically(path, text.as_bytes()).err();
            self.waiting().failed = failed;
        }
    }
}

/// The file of one client, or of one of its places.
///
/// * It is replaced as a whole, so that no reader ever sees half of it.
/// * What did not change is not written again.
/// * It is written on a thread of its own and after a short pause, so that nobody waits for the disk
///   and many changes in a row are written once. Dropping this writes what still waits.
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
    desk: Arc<Desk>,
    thread: Option<JoinHandle<()>>,
}

impl StateFile {
    /// The file at `path`, of which the client reads these `versions`.
    #[must_use]
    pub fn new(path: PathBuf, versions: &'static [u32]) -> Self {
        Self {
            path,
            versions,
            last: None,
            newer: false,
            desk: Arc::default(),
            thread: None,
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

    /// Save `state`, which must have a `version`. Returns whether the file is written for it. When
    /// that fails, [`Self::take_failure`] tells it.
    ///
    /// # Errors
    ///
    /// * [`LayersError::Composition`] when `state` has no TOML form.
    pub fn save(&mut self, state: &impl Serialize) -> Result<bool, LayersError> {
        let text = toml::to_string(state).map_err(|error| LayersError::Composition {
            message: format!("{}: {error}", self.path.display()),
        })?;
        if self.newer || self.last.as_deref() == Some(&*text) {
            return Ok(false);
        }
        self.last = Some(text.clone());
        let mut waiting = self.desk.waiting();
        waiting.text = Some(text);
        if waiting.writes {
            return Ok(true);
        }
        waiting.writes = true;
        drop(waiting);
        let (desk, path) = (Arc::clone(&self.desk), self.path.clone());
        let thread = std::thread::Builder::new().name("state-file".to_owned());
        match thread.spawn(move || desk.write(&path)) {
            Ok(thread) => self.thread = Some(thread),
            // Then whoever saves has to wait for the disk.
            Err(_) => self.write_now(),
        }
        Ok(true)
    }

    /// Why what was saved last could not be written, once. It is tried again with the next change.
    ///
    /// The error is [`LayersError::Io`].
    pub fn take_failure(&mut self) -> Option<LayersError> {
        let source = self.desk.waiting().failed.take()?;
        self.last = None;
        Some(LayersError::Io {
            path: self.path.clone(),
            source,
        })
    }

    /// Wait until everything that was saved is in the file.
    pub fn finish(&mut self) {
        self.desk.waiting().hurries = true;
        self.desk.hurry.notify_all();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        self.desk.waiting().hurries = false;
    }

    fn write_now(&self) {
        self.desk.waiting().hurries = true;
        self.desk.write(&self.path);
        self.desk.waiting().hurries = false;
    }

    /// Forget what was saved, whichever version wrote it.
    ///
    /// # Errors
    ///
    /// * [`LayersError::Io`] when the file is there and cannot be removed.
    pub fn remove(&mut self) -> Result<(), LayersError> {
        self.desk.waiting().text = None;
        self.finish();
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

impl Drop for StateFile {
    fn drop(&mut self) {
        self.finish();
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
        drop(first);
        assert_eq!(file(&directory).load(), Some(WIDE));
    }

    #[test]
    fn many_changes_are_written_once_and_nobody_waits_for_them() {
        let directory = tempfile::tempdir().expect("directory");
        let mut state = file(&directory);
        for width in 1..=50 {
            assert!(state.save(&Arranged { version: 2, width }).expect("saved"));
        }
        assert!(!state.path().exists(), "it waits for more");
        state.finish();
        let last = Arranged {
            version: 2,
            width: 50,
        };
        assert_eq!(state.load(), Some(last));
    }

    #[test]
    fn it_is_written_without_anybody_asking_again() {
        let directory = tempfile::tempdir().expect("directory");
        let mut state = file(&directory);
        assert!(state.save(&WIDE).expect("saved"));
        let began = std::time::Instant::now();
        while !state.path().exists() {
            assert!(began.elapsed() < Duration::from_secs(20), "never written");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(state.load(), Some(WIDE));
    }

    #[test]
    fn a_failure_is_told_once_and_the_next_change_tries_again() {
        let directory = tempfile::tempdir().expect("directory");
        let mut state = file(&directory);
        let parent = directory.path().join("client");
        std::fs::write(&parent, "in the way").expect("written");
        assert!(state.save(&WIDE).expect("begun"));
        state.finish();
        assert!(matches!(state.take_failure(), Some(LayersError::Io { .. })));
        assert!(state.take_failure().is_none());
        std::fs::remove_file(&parent).expect("removed");
        assert!(state.save(&WIDE).expect("begun"));
        state.finish();
        assert!(state.take_failure().is_none());
        assert_eq!(state.load(), Some(WIDE));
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
        state.finish();
        assert_eq!(state.load(), Some(WIDE));
    }
}

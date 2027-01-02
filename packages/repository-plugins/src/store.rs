//! The user's answers, one directory for each plugin directory of a repository.
//!
//! ```text
//! <state>/repository-plugins/<SHA-256 of the plugin directory's path>/
//!     answer.json     a [`Record`], replaced atomically
//!     <digest>/       the approved files
//!     .pending-*/     files that a question is about
//! ```

use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use crate::Repository;
use crate::contents::{self, Contents};

const STORE: &str = "repository-plugins";
const RECORD: &str = "answer.json";
const PENDING: &str = ".pending-";
const VERSION: u32 = 1;
/// After this, nobody looks at a question any more whose process was killed.
const PENDING_FOR: Duration = Duration::from_hours(24);

/// What the user said about the plugins of a repository.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Answer {
    /// The recorded files may load.
    Approved,
    /// Nothing from there ever loads.
    Never,
}

/// A plugin as it was named to the user.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginName {
    /// Its id.
    pub id: String,
    /// Its name.
    pub name: String,
    /// Its version.
    pub version: String,
}

/// An answer of the user.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Record {
    version: u32,
    /// The canonical path of the plugin directory.
    pub directory: PathBuf,
    /// What the user said.
    pub answer: Answer,
    /// The approved plugins, for people.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub plugins: Vec<PluginName>,
    /// The approved files.
    #[serde(default, skip_serializing_if = "Contents::is_empty")]
    pub files: Contents,
}

impl Record {
    /// Whether an approval no longer covers what is in the directory.
    #[must_use]
    pub fn is_outdated(&self) -> bool {
        self.answer == Answer::Approved
            && !Contents::of(&self.directory).is_ok_and(|files| files == self.files)
    }
}

fn place(state: &Path, directory: &Path) -> PathBuf {
    let key = Sha256::digest(directory.as_os_str().as_encoded_bytes());
    state.join(STORE).join(hex::encode(key))
}

/// Where the approved `files` of `directory` are kept.
pub fn copy(state: &Path, directory: &Path, files: &Contents) -> PathBuf {
    place(state, directory).join(files.digest())
}

/// The answer for `directory`. One that cannot be read, or that another user could have written, is
/// none: the user is asked again.
pub fn read(state: &Path, directory: &Path) -> Option<Record> {
    read_in(&place(state, directory)).filter(|record| record.directory == directory)
}

fn read_in(place: &Path) -> Option<Record> {
    if !is_private(place).is_ok_and(|private| private) {
        return None;
    }
    let record: Record = serde_json::from_slice(&std::fs::read(place.join(RECORD)).ok()?).ok()?;
    (record.version == VERSION).then_some(record)
}

fn is_private(place: &Path) -> io::Result<bool> {
    bcode_confined_fs::Dir::open(place)?.is_private()
}

/// Every answer in the user's state, by directory.
#[must_use]
pub fn records() -> Vec<Record> {
    let store = bcode_config::default_state_dir().join(STORE);
    let mut records: Vec<_> = std::fs::read_dir(store)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| read_in(&entry.path()))
        .collect();
    records.sort_by(|first, second| first.directory.cmp(&second.directory));
    records
}

fn write(state: &Path, record: &Record) -> io::Result<()> {
    let place = place(state, &record.directory);
    let mut file = tempfile::Builder::new()
        .prefix(PENDING)
        .tempfile_in(&place)?;
    serde_json::to_writer_pretty(&mut file, record)?;
    file.write_all(b"\n")?;
    file.as_file().sync_all()?;
    bcode_confined_fs::persist(file, &place.join(RECORD))?;
    bcode_confined_fs::sync_directory_path(&place)
}

fn create(state: &Path, directory: &Path) -> io::Result<PathBuf> {
    bcode_config::create_state_directory(state)?;
    let place = place(state, directory);
    bcode_confined_fs::create_private_dir_all(&place)?;
    if !is_private(&place)? {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("{} must be accessible to you alone", place.display()),
        ));
    }
    Ok(place)
}

/// Remove the copies in `place`, but for the one named `kept`. A copy that another process still
/// uses may stay, and is removed with the next answer.
fn remove_copies(place: &Path, kept: Option<&str>) {
    for entry in std::fs::read_dir(place).into_iter().flatten().flatten() {
        let name = entry.file_name();
        let copy = name.to_string_lossy();
        if !copy.starts_with('.') && copy != RECORD && Some(copy.as_ref()) != kept {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

pub fn refuse(state: &Path, directory: &Path) -> io::Result<()> {
    let place = create(state, directory)?;
    write(
        state,
        &Record {
            version: VERSION,
            directory: directory.to_owned(),
            answer: Answer::Never,
            plugins: Vec::new(),
            files: Contents::default(),
        },
    )?;
    remove_copies(&place, None);
    Ok(())
}

pub fn forget(state: &Path, directory: &Path) -> io::Result<bool> {
    let place = place(state, directory);
    match std::fs::remove_file(place.join(RECORD)) {
        Ok(()) => {
            bcode_confined_fs::sync_directory_path(&place)?;
            remove_copies(&place, None);
            Ok(true)
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

/// The files that a question is about, in a copy of the user's own. They are removed unless they
/// are approved.
#[derive(Debug)]
pub struct Candidate {
    copy: tempfile::TempDir,
    files: Contents,
    directory: PathBuf,
    state: PathBuf,
}

impl Candidate {
    pub(crate) fn of(repository: &Repository, state: &Path) -> io::Result<Self> {
        let place = create(state, &repository.directory)?;
        remove_abandoned(&place);
        let copy = tempfile::Builder::new().prefix(PENDING).tempdir_in(place)?;
        contents::copy(&repository.directory, copy.path())?;
        Ok(Self {
            // Of the copy: what is shown and approved is what will load.
            files: Contents::of(copy.path())?,
            copy,
            directory: repository.directory.clone(),
            state: state.to_owned(),
        })
    }

    /// The directory to read the plugins' declarations from.
    #[must_use]
    pub fn root(&self) -> &Path {
        self.copy.path()
    }

    /// The directory in the repository that the files were copied from.
    #[must_use]
    pub fn directory(&self) -> &Path {
        &self.directory
    }

    /// Whether there is no file.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    /// Let exactly these files load from now on. `plugins` names them for people.
    ///
    /// # Errors
    ///
    /// Returns an error when the approval cannot be written.
    pub fn approve(self, plugins: Vec<PluginName>) -> io::Result<()> {
        let approved = copy(&self.state, &self.directory, &self.files);
        // The same files may be there from before.
        if !Contents::of(&approved).is_ok_and(|files| files == self.files) {
            match std::fs::remove_dir_all(&approved) {
                Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
                _ => std::fs::rename(self.copy.path(), &approved)?,
            }
        }
        write(
            &self.state,
            &Record {
                version: VERSION,
                directory: self.directory.clone(),
                answer: Answer::Approved,
                plugins,
                files: self.files.clone(),
            },
        )?;
        remove_copies(
            &place(&self.state, &self.directory),
            Some(&self.files.digest()),
        );
        crate::decide_again();
        Ok(())
    }
}

/// Remove the copies of questions whose process was killed.
fn remove_abandoned(place: &Path) {
    for entry in std::fs::read_dir(place).into_iter().flatten().flatten() {
        let abandoned = entry.file_name().to_string_lossy().starts_with(PENDING)
            && entry
                .metadata()
                .and_then(|metadata| metadata.modified())
                .is_ok_and(|then| then.elapsed().is_ok_and(|age| age > PENDING_FOR));
        if abandoned {
            let _ = std::fs::remove_dir_all(entry.path());
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

//! What this computer remembers of the credentials that it made for machines. This is state and no
//! configuration, which can be read-only.
use super::placed::Secret;
use crate::{claude::write_private, cli::now, record};
use serde::{Deserialize, Serialize};
use std::{fs::File, io::ErrorKind, path::PathBuf};

/// How the names of temporary files begin that hold a secret.
pub const TEMPORARY: &str = "secret-";

/// One credential. The secret is not in here.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default)]
pub struct Entry {
    pub kind: String,
    pub title: String,
    /// What signs in with it on a machine.
    pub used_by: String,
    pub fingerprint: String,
    pub account: Option<String>,
    /// UNIX seconds, as all times here. When it was saved, for one of an earlier version.
    pub created: u64,
    /// When it ends by itself, where that is known.
    pub ends: Option<u64>,
    /// It was made to replace another one, and is not in use yet.
    pub pending: bool,
    /// A newer one takes its place, which is not done yet.
    pub replacing: bool,
    pub forgotten: Option<u64>,
    pub ended: Option<Ended>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Ended {
    pub at: u64,
    pub how: How,
}

/// How far it is known that a credential has ended.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum How {
    /// Its service refuses it.
    Confirmed,
    /// Its service agreed to end it.
    Accepted,
    /// The user says that they ended it.
    ByUser,
}

impl Entry {
    /// Whether nobody can sign in with it any more, as far as anybody can tell.
    pub const fn has_ended(&self) -> bool {
        self.ended.is_some()
    }

    /// Whether there is nothing left to do to end it.
    pub fn is_done(&self) -> bool {
        self.ended.is_some_and(|ended| ended.how != How::Accepted)
    }
}

/// Beside the records of machines, which are files.
pub fn directory() -> PathBuf {
    record::directory().join("credentials")
}

fn file() -> PathBuf {
    directory().join("ledger.json")
}

fn failed(path: &std::path::Path) -> impl Fn(std::io::Error) -> String {
    let path = path.display().to_string();
    move |error| format!("{path}: {error}")
}

pub fn read() -> Result<Vec<Entry>, String> {
    let path = file();
    match std::fs::read(&path) {
        Ok(text) => {
            serde_json::from_slice(&text).map_err(|_| format!("{} is damaged", path.display()))
        }
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(failed(&path)(error)),
    }
}

fn lock(name: &str) -> Result<(PathBuf, File), String> {
    let path = directory().join(name);
    let open = || {
        bcode_confined_fs::create_private_dir_all(&directory())?;
        File::create(&path)
    };
    let file = open().map_err(failed(&path))?;
    Ok((path, file))
}

/// Change what is remembered, with what other commands noted meanwhile.
pub fn change<T>(change: impl FnOnce(&mut Vec<Entry>) -> T) -> Result<T, String> {
    let (path, lock) = lock("ledger.lock")?;
    lock.lock().map_err(failed(&path))?;
    let before = read()?;
    let mut entries = before.clone();
    let result = change(&mut entries);
    if entries != before {
        let text = serde_json::to_string_pretty(&entries).map_err(|error| error.to_string())?;
        write_private(&file(), &text).map_err(failed(&file()))?;
    }
    Ok(result)
}

/// Change one entry.
pub fn note(fingerprint: &str, note: impl Fn(&mut Entry)) -> Result<(), String> {
    change(|entries| {
        for entry in entries {
            if entry.fingerprint == fingerprint {
                note(entry);
            }
        }
    })
}

/// No other command makes, replaces or ends a credential until this is dropped.
pub fn alone() -> Result<record::Locked, String> {
    let (_, lock) = lock("work.lock")?;
    lock.try_lock()
        .map_err(|_| "another command is changing the credentials of machines".to_owned())?;
    let lock = record::Locked::new(lock);
    // One that was killed may have left a secret in a temporary file. Only who has the lock makes any.
    for entry in std::fs::read_dir(directory())
        .into_iter()
        .flatten()
        .flatten()
    {
        if entry.file_name().to_string_lossy().starts_with(TEMPORARY) {
            let path = entry.path();
            let is_directory = entry.file_type().is_ok_and(|kind| kind.is_dir());
            let _ = if is_directory {
                std::fs::remove_dir_all(path)
            } else {
                std::fs::remove_file(path)
            };
        }
    }
    Ok(lock)
}

fn secret_file(fingerprint: &str) -> PathBuf {
    directory().join("secrets").join(fingerprint)
}

/// Keep the secret of one that is not the saved one, until it has ended.
pub fn keep(secret: &Secret) -> Result<(), String> {
    let path = secret_file(&secret.fingerprint());
    let text = serde_json::to_string(secret).map_err(|error| error.to_string())?;
    write_private(&path, &text).map_err(failed(&path))
}

pub fn kept(fingerprint: &str) -> Option<Secret> {
    let text = std::fs::read(secret_file(fingerprint)).ok()?;
    serde_json::from_slice(&text).ok()
}

pub fn drop_kept(fingerprint: &str) -> Result<(), String> {
    let path = secret_file(fingerprint);
    match std::fs::remove_file(&path) {
        Err(error) if error.kind() != ErrorKind::NotFound => Err(failed(&path)(error)),
        _ => Ok(()),
    }
}

/// Note how one ended. Its secret is of no use then, unless it still has to be looked at again.
pub fn end(fingerprint: &str, how: How) -> Result<(), String> {
    note(fingerprint, |entry| {
        entry.ended = Some(Ended { at: now(), how });
        entry.pending = false;
        entry.replacing = false;
    })?;
    if how == How::Accepted {
        return Ok(());
    }
    drop_kept(fingerprint)
}

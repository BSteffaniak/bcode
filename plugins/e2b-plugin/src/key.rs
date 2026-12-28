//! The key of a service: from the environment, or in a private file.
use crate::config::Entry;
use std::{
    io::{ErrorKind, Write as _},
    path::{Path, PathBuf},
};

/// Where the keys are saved.
pub fn directory() -> PathBuf {
    bcode_config::default_config_dir()
}

fn file(directory: &Path, entry: &Entry) -> PathBuf {
    directory.join(format!("e2b-{}-key", entry.id))
}

/// Whether this can be a key at all.
pub fn is_key(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_graphic())
}

/// The key of the environment, if there is one.
pub fn in_environment(entry: &Entry) -> Option<String> {
    let text = std::env::var(entry.key_env.as_deref()?).ok()?;
    let text = text.trim();
    is_key(text).then(|| text.to_owned())
}

/// The key to use.
pub fn find(directory: &Path, entry: &Entry) -> Result<Option<String>, String> {
    if let Some(key) = in_environment(entry) {
        return Ok(Some(key));
    }
    let path = file(directory, entry);
    match std::fs::read_to_string(&path) {
        Ok(text) => Ok(Some(text.trim().to_owned()).filter(|text| is_key(text))),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!("could not read {}: {error}", path.display())),
    }
}

/// Save the key where only this user can read it.
pub fn save(directory: &Path, entry: &Entry, key: &str) -> Result<(), String> {
    let path = file(directory, entry);
    let save = || {
        bcode_confined_fs::create_private_dir_all(directory)?;
        // Only the owner can read a named temporary file, also once it has its final name.
        let mut file = tempfile::NamedTempFile::new_in(directory)?;
        file.write_all(key.as_bytes())?;
        file.persist(&path)?;
        Ok::<_, std::io::Error>(())
    };
    save().map_err(|error| format!("could not write {}: {error}", path.display()))
}

/// Forget the saved key. It is still valid at the service.
pub fn forget(directory: &Path, entry: &Entry) -> Result<(), String> {
    let path = file(directory, entry);
    match std::fs::remove_file(&path) {
        Err(error) if error.kind() != ErrorKind::NotFound => {
            Err(format!("could not remove {}: {error}", path.display()))
        }
        _ => Ok(()),
    }
}

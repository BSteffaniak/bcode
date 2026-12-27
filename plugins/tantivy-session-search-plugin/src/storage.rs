//! Which files in the storage root belong to this provider.
//!
//! The storage root is a setting, so it can name a directory with other files by mistake. The
//! provider writes its first files only where nothing else is, and deletes only what it made.

use crate::{CHECKPOINT_FILE, INDEX_DIRECTORY, ProviderError, REBUILD_MARKER_FILE};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

/// The file in which Tantivy lists the segments of an index.
const INDEX_LIST_FILE: &str = "meta.json";

/// List the files that may be deleted with this provider: its own, and those that macOS adds.
///
/// The checkpoint and then the list of index segments come first. They say what is indexed, so an
/// interruption while the others are deleted leaves an empty index, and not one that lacks records.
///
/// # Errors
///
/// Fails when the directory cannot be read, or when it holds anything else.
pub fn own_files(root: &Path) -> Result<Vec<PathBuf>, ProviderError> {
    let mut files = Vec::new();
    for (path, name, kind) in entries(root)? {
        if kind.is_file() && is_system_file(&name) {
            files.push(path);
        } else if name == INDEX_DIRECTORY && kind.is_dir() {
            for (path, name, kind) in entries(&path)? {
                if !kind.is_file() || !(is_index_file(&name) || is_system_file(&name)) {
                    return Err(foreign(&path));
                }
                files.push(path);
            }
        } else if kind.is_file()
            && (name == REBUILD_MARKER_FILE
                || name.strip_suffix(".tmp").unwrap_or(&name) == CHECKPOINT_FILE)
        {
            files.push(path);
        } else {
            return Err(foreign(&path));
        }
    }
    let claims = [
        root.join(CHECKPOINT_FILE),
        root.join(INDEX_DIRECTORY).join(INDEX_LIST_FILE),
    ];
    files.sort_by_key(|file| claims.iter().position(|claim| claim == file).unwrap_or(2));
    Ok(files)
}

/// Delete the files of [`own_files`], but not `root` itself.
///
/// # Errors
///
/// Fails when something cannot be deleted, and before it deletes anything when `root` holds other
/// files.
pub fn delete_own_files(root: &Path, keep: Option<&Path>) -> Result<(), ProviderError> {
    for file in own_files(root)? {
        if Some(file.as_path()) != keep {
            std::fs::remove_file(file).map_err(ProviderError::index)?;
        }
    }
    remove_empty_directory(&root.join(INDEX_DIRECTORY))
}

/// Remove a directory that is empty, if it is there.
pub fn remove_empty_directory(directory: &Path) -> Result<(), ProviderError> {
    match std::fs::remove_dir(directory) {
        Err(error) if error.kind() != ErrorKind::NotFound => Err(ProviderError::index(error)),
        _ => Ok(()),
    }
}

/// The entries of a directory. A missing directory has none, and links are not followed.
fn entries(directory: &Path) -> Result<Vec<(PathBuf, String, std::fs::FileType)>, ProviderError> {
    let entries = match std::fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(ProviderError::index(error)),
    };
    entries
        .map(|entry| {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().into_owned();
            Ok((entry.path(), name, entry.file_type()?))
        })
        .collect::<std::io::Result<_>>()
        .map_err(ProviderError::index)
}

/// Whether Tantivy gives this name to a file of an index.
fn is_index_file(name: &str) -> bool {
    let segment = name.split('.').next().unwrap_or_default();
    matches!(
        name,
        INDEX_LIST_FILE | ".managed.json" | ".tantivy-writer.lock" | ".tantivy-meta.lock"
    ) || name.starts_with(".tmp")
        || (segment.len() == 32 && segment.bytes().all(|byte| byte.is_ascii_hexdigit()))
}

/// Whether macOS adds a file of this name to any directory that it shows or copies to.
fn is_system_file(name: &str) -> bool {
    name == ".DS_Store" || name.starts_with("._")
}

fn foreign(path: &Path) -> ProviderError {
    ProviderError::configuration(format!(
        "storage_root holds '{}', which this provider did not make; nothing was changed. Set storage_root to a directory of its own",
        path.display()
    ))
}

//! Exclusive staging directories and the journal inside them.

use super::transfer::{directory_identity, entry_exists, inventory, sync_directory, tree_bytes};
use super::{MoveError, same_root};
use bcode_session_models::SessionId;
use serde::{Deserialize, Serialize};
use std::fs::{self, File, OpenOptions};
use std::io::{self, ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Directory name prefix for in-progress relocation staging.
///
/// Staging lives inside the sessions root so that publishing from it is a same-filesystem rename,
/// which is what makes publication atomic. It is deliberately not a valid session ID, so canonical
/// session discovery ignores it.
const RELOCATION_STAGING_PREFIX: &str = "relocating-";

/// File name of the relocation journal inside a staging directory.
pub(super) const RELOCATION_JOURNAL_FILE: &str = "relocation-journal.json";

/// Name of the advisory lock inside a staging directory.
///
/// Held for as long as the directory is in use, through publication and removal of the source.
/// The operating system releases it when the holder dies, so acquiring it proves that the previous
/// user is gone.
pub(super) const RELOCATION_LOCK_FILE: &str = "relocation.lock";

/// Name of the staged, or retired, canonical session directory inside a staging directory.
const STAGED_SESSION: &str = "session";

/// Attempts to take a contended staging lock, so that a passing probe is not mistaken for a move.
const CLAIM_ATTEMPTS: u32 = 20;
const CLAIM_RETRY_INTERVAL: Duration = Duration::from_millis(50);

/// Durable record of one in-flight relocation.
///
/// It serves diagnosis, and proves after an interruption that the session at the destination was
/// published by this relocation, so the source may be removed. It never makes a partial copy
/// usable: an interrupted copy is discarded and made again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct SessionRelocationJournal {
    /// Journal schema version.
    pub schema_version: u32,
    /// Session being relocated.
    pub session_id: SessionId,
    /// Source sessions root, as supplied by the caller.
    pub source_root: PathBuf,
    /// Destination sessions root, as supplied by the caller.
    pub destination_root: PathBuf,
    /// Stage reached before the process last stopped.
    pub stage: SessionRelocationStage,
    /// File ID of the directory about to be published, which a rename preserves.
    ///
    /// The volume is left out because device numbers can change across a reboot.
    #[serde(default)]
    pub published_file_id: Option<String>,
    /// Digest of the source at the time it was copied. Absent when the source itself is renamed.
    #[serde(default)]
    pub source_digest: Option<String>,
}

/// Current journal schema version.
pub(super) const SESSION_RELOCATION_JOURNAL_SCHEMA_VERSION: u32 = 2;

/// Stages recorded in the journal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum SessionRelocationStage {
    /// Copy not finished.
    Copying,
    /// Verified and synced; publication is next or has happened.
    Verified,
}

pub(super) fn staging_path(root: &Path, session_id: SessionId) -> PathBuf {
    root.join(format!("{RELOCATION_STAGING_PREFIX}{session_id}"))
}

/// Return the file ID that a journal records for a directory.
pub(super) fn recorded_file_id(directory: &Path) -> Result<String, MoveError> {
    directory_identity(directory).map(|identity| identity.file().to_string())
}

/// An exclusively held staging directory.
///
/// Dropping the claim releases the lock and leaves the contents for a later run.
#[derive(Debug)]
pub(super) struct StagingClaim {
    root: PathBuf,
    path: PathBuf,
    lock: File,
}

impl StagingClaim {
    /// Take the staging directory for a session, creating it if needed.
    ///
    /// Returns `None` when another process holds it. Existing contents are kept.
    pub(super) fn acquire(
        root: &Path,
        session_id: SessionId,
        wait: bool,
    ) -> Result<Option<Self>, MoveError> {
        let path = staging_path(root, session_id);
        let lock_path = path.join(RELOCATION_LOCK_FILE);
        for attempt in 0..CLAIM_ATTEMPTS {
            if attempt > 0 {
                std::thread::sleep(CLAIM_RETRY_INTERVAL);
            }
            match bcode_confined_fs::create_private_dir(&path) {
                Ok(()) => {}
                Err(error) if error.kind() == ErrorKind::AlreadyExists => {
                    let metadata = match fs::symlink_metadata(&path) {
                        Err(error) if error.kind() == ErrorKind::NotFound => continue,
                        result => result.map_err(|error| MoveError::io(&path, error))?,
                    };
                    if !metadata.is_dir() {
                        return Err(MoveError::io(&path, ErrorKind::NotADirectory.into()));
                    }
                }
                Err(error) => return Err(MoveError::io(&path, error)),
            }
            let lock = match OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(&lock_path)
            {
                // The previous holder removed the directory after we saw it.
                Err(error) if error.kind() == ErrorKind::NotFound => continue,
                result => result.map_err(|error| MoveError::io(&lock_path, error))?,
            };
            match lock.try_lock() {
                Ok(()) => {}
                Err(fs::TryLockError::WouldBlock) if wait => continue,
                Err(fs::TryLockError::WouldBlock) => return Ok(None),
                Err(fs::TryLockError::Error(error)) => {
                    return Err(MoveError::io(&lock_path, error));
                }
            }
            // The previous holder may have removed the file between our open and our lock. Only a
            // lock on the file that is still in place excludes others.
            if is_same_file(&lock, &lock_path).map_err(|error| MoveError::io(&lock_path, error))? {
                return Ok(Some(Self {
                    root: root.to_path_buf(),
                    path,
                    lock,
                }));
            }
        }
        Ok(None)
    }

    pub(super) fn session(&self) -> PathBuf {
        self.path.join(STAGED_SESSION)
    }

    pub(super) fn artifacts(&self) -> PathBuf {
        self.path.join("artifacts")
    }

    pub(super) fn sync(&self) -> Result<(), MoveError> {
        sync_directory(&self.path)
    }

    /// Delete everything except the lock, the journal first.
    pub(super) fn clear(&self) -> Result<(), MoveError> {
        remove_entry(&self.path.join(RELOCATION_JOURNAL_FILE))?;
        let entries = fs::read_dir(&self.path)
            .and_then(Iterator::collect::<Result<Vec<_>, _>>)
            .map_err(|error| MoveError::io(&self.path, error))?;
        for entry in entries {
            if entry.file_name() != RELOCATION_LOCK_FILE {
                remove_entry(&entry.path())?;
            }
        }
        Ok(())
    }

    /// Delete the staging directory and release it.
    pub(super) fn remove(self) -> Result<(), MoveError> {
        self.clear()?;
        // Unlink while holding the lock: whoever opened this file before finds it replaced.
        remove_entry(&self.path.join(RELOCATION_LOCK_FILE))?;
        match fs::remove_dir(&self.path) {
            Ok(()) => {}
            // Another process has already started to use the directory again.
            Err(error)
                if matches!(
                    error.kind(),
                    ErrorKind::DirectoryNotEmpty | ErrorKind::AlreadyExists | ErrorKind::NotFound
                ) => {}
            Err(error) => return Err(MoveError::io(&self.path, error)),
        }
        drop(self.lock);
        sync_directory(&self.root)
    }

    /// Replace the journal atomically and durably.
    pub(super) fn write_journal(
        &self,
        journal: &SessionRelocationJournal,
    ) -> Result<(), MoveError> {
        let path = self.path.join(RELOCATION_JOURNAL_FILE);
        let pending = self.path.join("relocation-journal.pending");
        let write = || {
            let encoded = serde_json::to_vec_pretty(journal).map_err(io::Error::other)?;
            let mut file = File::create(&pending)?;
            file.write_all(&encoded)?;
            file.sync_all()?;
            fs::rename(&pending, &path)
        };
        write().map_err(|error| MoveError::io(&path, error))?;
        self.sync()
    }
}

fn remove_entry(path: &Path) -> Result<(), MoveError> {
    let result = match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_dir() => fs::remove_dir_all(path),
        Ok(_) => fs::remove_file(path),
        Err(error) => Err(error),
    };
    match result {
        Err(error) if error.kind() != ErrorKind::NotFound => Err(MoveError::io(path, error)),
        _ => Ok(()),
    }
}

fn is_same_file(file: &File, path: &Path) -> io::Result<bool> {
    let current = match File::open(path) {
        Ok(current) => current,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    Ok(bcode_confined_fs::file_metadata(file)?.identity()
        == bcode_confined_fs::file_metadata(&current)?.identity())
}

/// Read a staging directory's journal.
///
/// A missing or undecodable journal proves nothing and reads as `None`. An unknown future schema
/// version is surfaced as an error rather than guessed (`Unknown future state is not guessed`).
pub(super) fn read_relocation_journal(
    staging: &Path,
) -> io::Result<Option<SessionRelocationJournal>> {
    let contents = match fs::read(staging.join(RELOCATION_JOURNAL_FILE)) {
        Ok(contents) => contents,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(&contents) else {
        return Ok(None);
    };
    if let Some(version) = value["schema_version"].as_u64()
        && version > u64::from(SESSION_RELOCATION_JOURNAL_SCHEMA_VERSION)
    {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            format!(
                "relocation journal schema version {version} is newer than supported version {SESSION_RELOCATION_JOURNAL_SCHEMA_VERSION}"
            ),
        ));
    }
    Ok(serde_json::from_value(value).ok())
}

/// Return the journal of a relocation that published the session now at the destination.
///
/// Its staging directory still exists only because the relocation was not finished.
pub(super) fn published_journal(
    destination_root: &Path,
    session_id: SessionId,
) -> Result<Option<SessionRelocationJournal>, MoveError> {
    let staging = staging_path(destination_root, session_id);
    let Some(journal) =
        read_relocation_journal(&staging).map_err(|error| MoveError::io(&staging, error))?
    else {
        return Ok(None);
    };
    let destination = destination_root.join(session_id.to_string());
    if journal.stage != SessionRelocationStage::Verified
        || journal.session_id != session_id
        || journal.published_file_id.is_none()
        || entry_exists(&staging.join(STAGED_SESSION))?
        || !fs::symlink_metadata(&destination).is_ok_and(|metadata| metadata.is_dir())
    {
        return Ok(None);
    }
    let is_published = journal.published_file_id == Some(recorded_file_id(&destination)?);
    Ok(is_published.then_some(journal))
}

/// Sessions published from `source_root` whose relocation has not finished.
pub(super) fn unfinished_sessions(source_root: &Path, destination_root: &Path) -> Vec<SessionId> {
    staged_sessions(destination_root)
        .unwrap_or_default()
        .into_iter()
        .filter(|session_id| {
            published_journal(destination_root, *session_id).is_ok_and(|journal| {
                journal.is_some_and(|journal| same_root(&journal.source_root, source_root))
            })
        })
        .collect()
}

/// Sessions that have a staging directory in `root`.
fn staged_sessions(root: &Path) -> io::Result<Vec<SessionId>> {
    let mut sessions = fs::read_dir(root)?
        .flatten()
        .filter_map(|entry| {
            entry.file_type().ok().filter(fs::FileType::is_dir)?;
            entry
                .file_name()
                .to_str()?
                .strip_prefix(RELOCATION_STAGING_PREFIX)?
                .parse::<SessionId>()
                .ok()
        })
        .collect::<Vec<_>>();
    sessions.sort_unstable();
    Ok(sessions)
}

/// One staging directory found in a sessions root.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RelocationStagingEntry {
    /// Session the staging directory belongs to.
    pub session_id: SessionId,
    /// Stage the interrupted relocation had reached, when its journal is readable.
    pub stage: Option<String>,
    /// Bytes currently staged.
    pub staged_bytes: u64,
    /// Whether a live relocation still holds this staging directory's advisory lock.
    ///
    /// A live entry is never pruned: doing so would delete a running relocation's working
    /// directory out from under it.
    pub live: bool,
}

/// Inventory and optional cleanup outcome for staging directories.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RelocationStagingReport {
    /// Abandoned staging directories that can be pruned, including those that this call pruned.
    pub prunable: Vec<RelocationStagingEntry>,
    /// Staging directories skipped because a live relocation still owns them.
    pub live: Vec<RelocationStagingEntry>,
    /// Staging directories kept because a repeated relocation still needs their journal: the
    /// session is published but its source remains, or this build cannot tell.
    #[serde(default)]
    pub unfinished: Vec<RelocationStagingEntry>,
    /// Sessions whose staging directories were actually removed.
    pub pruned: Vec<SessionId>,
}

impl RelocationStagingReport {
    /// Return whether nothing needs attention.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.prunable.is_empty() && self.live.is_empty() && self.unfinished.is_empty()
    }

    /// Return total bytes held by prunable staging directories.
    #[must_use]
    pub fn prunable_bytes(&self) -> u64 {
        self.prunable
            .iter()
            .fold(0, |total, entry| total.saturating_add(entry.staged_bytes))
    }
}

/// Inventory staging directories left behind by interrupted relocations, optionally pruning them.
///
/// A staging directory never holds the only copy of a session: before publication the source is
/// complete, and a source is retired into staging only after its copy is published and synced.
/// Canonical session directories are never touched, because only names carrying the staging prefix
/// are considered.
///
/// Liveness is decided by advisory lock, not elapsed time. A relocation holds the lock for as long
/// as it uses the directory, and pruning holds the same lock while it deletes. With `apply` false
/// this mutates nothing, matching the inventory-then-apply shape of other explicit maintenance
/// operations (`Repair is explicit`).
///
/// # Errors
///
/// Returns an error when the root cannot be enumerated, a lock probe fails, or a prune fails.
pub fn prune_relocation_staging(root: &Path, apply: bool) -> io::Result<RelocationStagingReport> {
    let mut report = RelocationStagingReport::default();
    if !root.exists() {
        return Ok(report);
    }
    for session_id in staged_sessions(root)? {
        let path = staging_path(root, session_id);
        // Classify under the lock when about to delete, so that the answer cannot go stale.
        let claim = if apply {
            StagingClaim::acquire(root, session_id, false).map_err(io::Error::other)?
        } else {
            None
        };
        let live = if apply {
            claim.is_none()
        } else {
            staging_is_live(&path)?
        };
        let entry = RelocationStagingEntry {
            session_id,
            stage: read_relocation_journal(&path)
                .ok()
                .flatten()
                .map(|journal| match journal.stage {
                    SessionRelocationStage::Copying => "copying".to_owned(),
                    SessionRelocationStage::Verified => "verified".to_owned(),
                }),
            staged_bytes: inventory(&path).map_or(0, |entries| tree_bytes(&entries)),
            live,
        };
        if live {
            report.live.push(entry);
        } else if is_unfinished(root, session_id) {
            report.unfinished.push(entry);
        } else {
            report.prunable.push(entry);
            if let Some(claim) = claim {
                claim.remove().map_err(io::Error::other)?;
                report.pruned.push(session_id);
            }
        }
    }
    Ok(report)
}

/// Return whether a repeated relocation may still need the staging directory.
fn is_unfinished(root: &Path, session_id: SessionId) -> bool {
    match published_journal(root, session_id) {
        Ok(Some(journal)) => {
            // An unreachable source may still exist.
            entry_exists(&journal.source_root.join(session_id.to_string())).unwrap_or(true)
        }
        Ok(None) => false,
        Err(_) => true,
    }
}

/// Report, without changing anything, whether a staging directory's lock is held.
fn staging_is_live(staging: &Path) -> io::Result<bool> {
    let file = match File::open(staging.join(RELOCATION_LOCK_FILE)) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    match file.try_lock_shared() {
        Ok(()) => Ok(false),
        Err(fs::TryLockError::WouldBlock) => Ok(true),
        Err(fs::TryLockError::Error(error)) => Err(error),
    }
}

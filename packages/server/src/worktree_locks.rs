//! Order between the creation and the removal of worktrees.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError, Weak};

use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};

/// One lock for each directory in use. Directories do not wait for each other.
#[derive(Debug, Default)]
pub struct DirectoryLocks(Mutex<BTreeMap<PathBuf, Weak<AsyncMutex<()>>>>);

/// Holds a directory until it is dropped.
#[derive(Debug)]
pub struct DirectoryGuard {
    _lock: OwnedMutexGuard<()>,
    /// Whether somebody else held the directory first. What was read before may be out of date.
    pub waited: bool,
}

impl DirectoryLocks {
    /// Wait for `directory`, which the caller has resolved, and hold it.
    pub async fn lock(&self, directory: PathBuf) -> DirectoryGuard {
        let lock = {
            let mut locks = self.0.lock().unwrap_or_else(PoisonError::into_inner);
            locks.retain(|_, lock| lock.strong_count() > 0);
            let known = locks.get(&directory).and_then(Weak::upgrade);
            known.unwrap_or_else(|| {
                let lock = Arc::new(AsyncMutex::new(()));
                locks.insert(directory, Arc::downgrade(&lock));
                lock
            })
        };
        match Arc::clone(&lock).try_lock_owned() {
            Ok(lock) => DirectoryGuard {
                _lock: lock,
                waited: false,
            },
            Err(_) => DirectoryGuard {
                _lock: lock.lock_owned().await,
                waited: true,
            },
        }
    }
}

/// The locks of worktree operations.
#[derive(Debug, Default)]
pub struct WorktreeLocks {
    /// By repository. A creation holds it until the session that the worktree is for has moved in,
    /// a removal while it takes its last look at the sessions, but not while it deletes.
    repositories: DirectoryLocks,
    /// By worktree. A removal holds it to its end, so that a second one waits.
    pub removals: DirectoryLocks,
}

impl WorktreeLocks {
    /// Wait for the repository that contains `directory`, and hold it.
    pub async fn repository(&self, directory: PathBuf) -> DirectoryGuard {
        let fallback = directory.clone();
        let repository = tokio::task::spawn_blocking(move || {
            // Without a repository, Git reports that itself.
            bcode_worktree::repository_directory(&directory).unwrap_or(directory)
        })
        .await
        .unwrap_or(fallback);
        self.repositories.lock(repository).await
    }

    /// Whether somebody waits for a repository that is held.
    #[cfg(test)]
    pub fn repository_is_awaited(&self) -> bool {
        self.repositories
            .0
            .lock()
            .unwrap()
            .values()
            .any(|lock| lock.strong_count() > 1)
    }
}

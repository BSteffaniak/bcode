//! Free-space readings for delegation resource budgets.
//!
//! Worktree creation for a delegated child refuses to start below a configured free-space floor
//! on the filesystem that receives the worktree, and `harness.context` reports free space so a
//! coordinator can size its fan-out. A reading is an observation, not a reservation: other
//! writers can consume space between the reading and the work it admits.

use std::io;
use std::path::Path;

/// One filesystem's free space, as observed through an open directory handle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Reading {
    /// Device or volume identity, to tell whether two paths share a filesystem.
    pub volume: u64,
    /// Bytes available to this daemon's user.
    pub available_bytes: u64,
}

/// Reads free space for paths; tests can substitute a fixed reading. Clones share the
/// substitution, so a clone can move into blocking work.
#[derive(Debug, Clone, Default)]
pub struct DiskSpace {
    #[cfg(test)]
    fixed: std::sync::Arc<std::sync::Mutex<Option<u64>>>,
}

impl DiskSpace {
    /// Free space on the filesystem holding `path`, or its nearest existing ancestor when
    /// `path` does not exist yet (a worktree root created on first use). Blocking; bounded by
    /// the path's depth.
    ///
    /// # Errors
    ///
    /// Returns an error when no ancestor of `path` can be opened as a directory or its volume
    /// cannot be queried.
    #[cfg_attr(
        not(test),
        allow(
            clippy::unused_self,
            reason = "tests substitute readings through the instance"
        )
    )]
    pub fn read(&self, path: &Path) -> io::Result<Reading> {
        let mut candidate = Some(path);
        let dir = loop {
            let Some(current) = candidate else {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    "no existing directory holds the path",
                ));
            };
            match bcode_confined_fs::Dir::open_following_links(current) {
                Ok(dir) => break dir,
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    candidate = current.parent();
                }
                Err(error) => return Err(error),
            }
        };
        let volume = dir.metadata()?.identity().volume();
        #[cfg(test)]
        let fixed = *self
            .fixed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        #[cfg(test)]
        if let Some(fixed) = fixed {
            return Ok(Reading {
                volume,
                available_bytes: fixed,
            });
        }
        Ok(Reading {
            volume,
            available_bytes: dir.available_bytes()?,
        })
    }

    /// Report `bytes` free on every filesystem from now on (`None` restores real readings).
    #[cfg(test)]
    pub fn set_fixed(&self, bytes: Option<u64>) {
        *self
            .fixed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = bytes;
    }
}

/// Human-readable size in GiB with one decimal, for failure messages.
#[must_use]
pub fn gib(bytes: u64) -> String {
    #[allow(
        clippy::cast_precision_loss,
        reason = "a one-decimal display value tolerates rounding"
    )]
    let value = bytes as f64 / (1024.0 * 1024.0 * 1024.0);
    format!("{value:.1} GiB")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_paths_read_their_nearest_existing_ancestor() {
        let root = tempfile::tempdir().unwrap();
        let space = DiskSpace::default();
        let existing = space.read(root.path()).unwrap();
        let missing = space
            .read(&root.path().join("not").join("created").join("yet"))
            .unwrap();
        assert_eq!(existing.volume, missing.volume);
        assert!(existing.available_bytes > 0);
        space.set_fixed(Some(7));
        assert_eq!(space.read(root.path()).unwrap().available_bytes, 7);
    }

    #[test]
    fn sizes_display_in_gibibytes() {
        assert_eq!(gib(4 * 1024 * 1024 * 1024), "4.0 GiB");
        assert_eq!(gib(1536 * 1024 * 1024), "1.5 GiB");
    }
}

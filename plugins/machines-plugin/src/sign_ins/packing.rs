//! Private directories of this computer, into which plugins write what machines get.
//!
//! They are below Bcode's own state and not where temporary files are: the plugins run in Bcode's
//! server, which may not reach the temporary directory of whoever runs a command.
use crate::record::{self, Locked};
use std::{
    fs::File,
    path::{Path, PathBuf},
};

/// One of them, which goes with this.
pub struct Private {
    directory: tempfile::TempDir,
    /// Ends after the directory is gone, as the fields go in this order.
    _used: Locked,
}

/// Where all of them are.
fn all() -> PathBuf {
    record::directory().join("packing")
}

/// Delete those of commands that were killed, unless another command uses one now. Returns the lock,
/// in which everybody who uses one has a share.
pub fn sweep() -> std::io::Result<File> {
    bcode_confined_fs::create_private_dir_all(&all())?;
    let lock = File::create(record::directory().join("packing.lock"))?;
    if lock.try_lock().is_ok() {
        for left in std::fs::read_dir(all())?.flatten() {
            std::fs::remove_dir_all(left.path())?;
        }
        lock.unlock()?;
    }
    Ok(lock)
}

impl Private {
    /// A new one.
    pub fn new() -> std::io::Result<Self> {
        let lock = sweep()?;
        lock.lock_shared()?;
        let used = Locked::new(lock);
        // Only its user can read it.
        let directory = tempfile::tempdir_in(all())?;
        Ok(Self {
            directory,
            _used: used,
        })
    }

    pub fn path(&self) -> &Path {
        self.directory.path()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_a_killed_command_left_goes_and_what_is_in_use_stays() {
        let first = Private::new().expect("first");
        assert!(first.path().starts_with(record::directory()));
        let left = record::directory().join("packing/left");
        std::fs::create_dir(&left).expect("left");
        std::fs::write(left.join("key"), "secret").expect("key");
        let second = Private::new().expect("second");
        assert!(first.path().exists() && left.exists(), "one is in use");
        let paths = [first.path().to_owned(), second.path().to_owned()];
        drop((first, second));
        assert!(paths.iter().all(|path| !path.exists()));
        drop(sweep().expect("swept"));
        assert!(!left.exists(), "nobody used any");
    }
}

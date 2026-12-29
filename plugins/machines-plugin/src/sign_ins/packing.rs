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
/// in which everybody who uses one has a share, and what could not be deleted, with the reason.
pub fn sweep() -> std::io::Result<(File, Vec<String>)> {
    bcode_confined_fs::create_private_dir_all(&all())?;
    let lock = File::create(record::directory().join("packing.lock"))?;
    let mut stays = Vec::new();
    if lock.try_lock().is_ok() {
        for left in std::fs::read_dir(all())?.flatten() {
            let path = left.path();
            let gone = if left.file_type().is_ok_and(|kind| kind.is_dir()) {
                std::fs::remove_dir_all(&path)
            } else {
                std::fs::remove_file(&path)
            };
            if let Err(error) = gone {
                stays.push(format!("{}: {error}", path.display()));
            }
        }
        lock.unlock()?;
    }
    Ok((lock, stays))
}

impl Private {
    /// A new one.
    pub fn new() -> std::io::Result<Self> {
        // What stays of others is in the way of nothing here.
        let (lock, _) = sweep()?;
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

    #[cfg(unix)]
    #[test]
    fn what_cannot_be_deleted_is_told_and_stops_nothing() {
        use std::os::unix::fs::PermissionsExt as _;
        drop(Private::new().expect("first"));
        std::fs::write(all().join(".DS_Store"), "x").expect("file");
        let left = all().join("left");
        std::fs::create_dir_all(left.join("in")).expect("left");
        std::fs::write(left.join("in/key"), "secret").expect("key");
        let mode = |mode| {
            let mode = std::fs::Permissions::from_mode(mode);
            std::fs::set_permissions(left.join("in"), mode).expect("mode");
        };
        mode(0o500);
        // Whoever may do everything can delete it.
        let is_root = std::fs::write(left.join("in/new"), "").is_ok();
        let new = Private::new().expect("another one");
        assert!(new.path().exists() && !all().join(".DS_Store").exists());
        drop(new);
        let (_, stays) = sweep().expect("swept");
        assert_eq!(stays.len(), usize::from(!is_root), "{stays:?}");
        assert!(is_root || stays[0].contains("packing/left"));
        if !is_root {
            mode(0o700);
        }
        assert_eq!(sweep().expect("swept").1, Vec::<String>::new());
    }
}

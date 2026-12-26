//! Cheap detection of changes to one session's canonical storage.

use crate::db_path::session_db_path;
use bcode_session_models::SessionId;
use std::path::Path;
use std::time::{Duration, SystemTime};

/// Files written later than this before a stamp can change again without a visible difference,
/// because file systems record times coarsely.
const SETTLING_TIME: Duration = Duration::from_millis(100);

/// Size and modification time of the files that hold one session.
///
/// Every process that appends to the session changes them, so an equal stamp means that nothing was
/// appended since. A different stamp does not mean that events were added.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionStoreStamp {
    files: Vec<Option<(u64, SystemTime)>>,
}

impl SessionStoreStamp {
    /// Read the stamp of `session_id` without opening its database.
    ///
    /// Returns `None` when the session has no storage under `root`, when its files cannot be
    /// inspected, or when they were written so recently that a further write could go unnoticed.
    #[must_use]
    pub fn read(root: &Path, session_id: SessionId) -> Option<Self> {
        let database = session_db_path(root, session_id);
        let inner = database.join("data.db");
        let files = [
            database.clone(),
            database.with_extension("db-wal"),
            inner.clone(),
            inner.with_extension("db-wal"),
        ]
        .iter()
        .map(|path| match std::fs::symlink_metadata(path) {
            Ok(metadata) => Ok(Some((metadata.len(), metadata.modified()?))),
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                ) =>
            {
                Ok(None)
            }
            Err(error) => Err(error),
        })
        .collect::<std::io::Result<Vec<_>>>()
        .ok()?;
        let newest = files
            .iter()
            .flatten()
            .map(|(_, modified)| *modified)
            .max()?;
        let settled = SystemTime::now()
            .duration_since(newest)
            .is_ok_and(|age| age >= SETTLING_TIME);
        settled.then_some(Self { files })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stamp_changes_with_every_file_of_the_session_and_not_with_time() {
        let root = tempfile::tempdir().expect("root");
        let session = SessionId::new();
        assert_eq!(SessionStoreStamp::read(root.path(), session), None);

        let database = session_db_path(root.path(), session);
        std::fs::create_dir_all(database.parent().expect("directory")).expect("directory");
        std::fs::write(&database, b"events").expect("database");
        assert_eq!(
            SessionStoreStamp::read(root.path(), session),
            None,
            "a file that was just written can change unnoticed"
        );
        std::thread::sleep(SETTLING_TIME * 2);
        let stamp = SessionStoreStamp::read(root.path(), session).expect("stamp");
        assert_eq!(
            SessionStoreStamp::read(root.path(), session).as_ref(),
            Some(&stamp)
        );

        std::fs::write(database.with_extension("db-wal"), b"appended").expect("log");
        std::thread::sleep(SETTLING_TIME * 2);
        let appended = SessionStoreStamp::read(root.path(), session).expect("stamp");
        assert_ne!(appended, stamp);
    }
}

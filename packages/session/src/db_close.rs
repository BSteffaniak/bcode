//! Ends a database connection, and tells whether its checkpoint completed.
//!
//! Bcode counts on a commit when the commit itself succeeds: the engine then has synced it to the
//! write-ahead log. Closing also tries to move the log into the database file, and a reader of the
//! same database is enough to prevent that. So a close whose checkpoint did not complete does not
//! undo or fail the work before it.
//!
//! It proves nothing either. The engine reports I/O errors, failed syncs and corruption in the same
//! way as a reader, so nobody may conclude from it that the data is safe. Whoever copies, moves or
//! removes the database file next needs that proof, and uses [`close_with_empty_log`].

use std::{path::Path, sync::Arc};

use switchy::database::{Database, DatabaseError};

use crate::db::{SessionDbError, SessionDbResult};

/// How large a log may be before an open for writing empties it: about the 1000 pages after which
/// the engine moves the log by itself.
const LARGE_LOG_BYTES: u64 = 4 * 1024 * 1024;

/// How a database connection ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DatabaseClose {
    /// The database file holds every commit, and the log is empty.
    Checkpointed,
    /// The checkpoint did not complete, and the cause is unknown: usually a reader, but also a
    /// failing disk or a damaged database. This says nothing about the data.
    CheckpointIncomplete,
}

/// Close `db`, reporting an incomplete checkpoint as [`DatabaseClose::CheckpointIncomplete`].
///
/// Never call this again for a connection after any failure. The engine starts its log over in
/// memory before it syncs the database file. If that sync fails, another checkpoint of the same
/// connection finds nothing to copy and can truncate the only durable copy of the commits. The
/// caller drops the last handle instead, which ends the connection without a checkpoint. Once the
/// process has no other handle to the file either, the next open reads the log from disk again.
///
/// # Errors
///
/// Returns every other failure unchanged.
pub async fn close(db: &dyn Database) -> Result<DatabaseClose, DatabaseError> {
    match db.close().await {
        Ok(()) => Ok(DatabaseClose::Checkpointed),
        Err(DatabaseError::CheckpointIncomplete) => Ok(DatabaseClose::CheckpointIncomplete),
        Err(error) => Err(error),
    }
}

/// Close `db`, which should be the last handle of its connection, and require that its log is empty.
///
/// This tries once. Another try would be a second checkpoint, also with a new connection: that one
/// shares the state of the engine with every other handle of the process to the same file.
///
/// # Errors
///
/// Returns [`SessionDbError::LogNotEmptied`] if the checkpoint did not complete, and any other
/// failure of the close.
pub async fn close_with_empty_log(db: Arc<Box<dyn Database>>) -> SessionDbResult<()> {
    match close(&**db).await? {
        DatabaseClose::Checkpointed => Ok(()),
        DatabaseClose::CheckpointIncomplete => Err(SessionDbError::LogNotEmptied),
    }
}

/// Try to empty a large log before more is written to it.
///
/// The engine moves a long log into the database file by itself, but it only reuses the log on a
/// later write of the same open database. Without this, opens that write once and whose checkpoint
/// at close does not complete would let the log grow without limit.
///
/// `db` must not have been closed before. This returns it if its log is small. Otherwise this closed
/// and dropped it, for the reason given at [`close`], and the caller opens the database again.
///
/// # Errors
///
/// Returns an error if the log cannot be inspected or the close fails.
pub async fn empty_large_log(
    db: Arc<Box<dyn Database>>,
    path: &Path,
) -> SessionDbResult<Option<Arc<Box<dyn Database>>>> {
    let bytes = log_bytes(path)?;
    if bytes <= LARGE_LOG_BYTES {
        return Ok(Some(db));
    }
    if close(&**db).await? == DatabaseClose::CheckpointIncomplete {
        tracing::warn!(
            bytes,
            "the large log of a database could not be emptied, for an unknown reason; usually \
             another reader uses the database"
        );
    }
    Ok(None)
}

/// Refuse a database file whose log is not empty, just before the file is moved.
///
/// # Errors
///
/// Returns [`SessionDbError::LogNotEmptied`] if the log is not empty, and filesystem errors.
pub fn require_empty_log(session_db: &Path) -> SessionDbResult<()> {
    if log_bytes(session_db)? > 0 {
        return Err(SessionDbError::LogNotEmptied);
    }
    Ok(())
}

fn log_bytes(session_db: &Path) -> std::io::Result<u64> {
    let mut log = crate::db_path::resolve_existing_session_db(session_db)?.into_os_string();
    log.push("-wal");
    match std::fs::metadata(log) {
        Ok(metadata) => Ok(metadata.len()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(0),
        Err(error) => Err(error),
    }
}

#[cfg(test)]
#[path = "db_close_tests.rs"]
mod tests;

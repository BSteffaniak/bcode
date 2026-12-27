use std::{
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use switchy::database::{
    Database, DatabaseError, DatabaseTransaction, DatabaseValue, Row,
    query::{
        DeleteStatement, InsertStatement, SelectQuery, UpdateStatement, UpsertMultiStatement,
        UpsertStatement,
    },
    schema::{self, Column, DataType, create_table},
};

use super::{
    DatabaseClose, LARGE_LOG_BYTES, close, close_with_empty_log, empty_large_log, require_empty_log,
};
use crate::{SessionState, actor::SessionOwnershipRelease, db::SessionDbError};

const ROUNDS: i64 = 40;
const ROUND_BYTES: usize = 512 * 1024;

fn column(name: &str, data_type: DataType) -> Column {
    Column {
        name: name.to_owned(),
        data_type,
        nullable: false,
        auto_increment: false,
        default: None,
    }
}

async fn open(path: &Path) -> Box<dyn Database> {
    crate::db_connection::init_turso_local_with_retry(path)
        .await
        .expect("open database")
}

async fn open_shared(path: &Path) -> Arc<Box<dyn Database>> {
    Arc::new(open(path).await)
}

async fn create(path: &Path) -> Box<dyn Database> {
    let db = open(path).await;
    create_table("notes")
        .column(column("id", DataType::BigInt))
        .primary_key("id")
        .column(column("body", DataType::Text))
        .execute(&*db)
        .await
        .expect("create table");
    db
}

async fn write(db: &dyn Database, id: i64, bytes: usize) {
    db.insert("notes")
        .value("id", DatabaseValue::Int64(id))
        .value("body", "x".repeat(bytes))
        .execute(db)
        .await
        .expect("commit a note");
}

async fn ids(db: &dyn Database) -> Vec<i64> {
    let mut ids = db
        .select("notes")
        .columns(&["id"])
        .execute(db)
        .await
        .expect("read notes")
        .iter()
        .map(|row| crate::db_row::required_i64(row, "id").expect("id"))
        .collect::<Vec<_>>();
    ids.sort_unstable();
    ids
}

/// Read inside a transaction that stays open, so that the log cannot be emptied.
async fn hold_reader(db: &dyn Database) -> Box<dyn DatabaseTransaction> {
    let reader = db.begin_transaction().await.expect("begin reader");
    reader
        .select("notes")
        .columns(&["id"])
        .execute(&*reader)
        .await
        .expect("read inside the transaction");
    reader
}

fn log_path(path: &Path) -> PathBuf {
    let mut log = path.as_os_str().to_owned();
    log.push("-wal");
    PathBuf::from(log)
}

fn log_bytes(path: &Path) -> u64 {
    std::fs::metadata(log_path(path)).map_or(0, |metadata| metadata.len())
}

/// Commit with a second connection reading, close with a busy checkpoint, and drop the writer.
async fn close_with_busy_checkpoint(
    path: &Path,
) -> (Box<dyn Database>, Box<dyn DatabaseTransaction>) {
    let writer = create(path).await;
    assert_eq!(close(&*writer).await.unwrap(), DatabaseClose::Checkpointed);
    drop(writer);

    let writer = open(path).await;
    let other = open(path).await;
    let reader = hold_reader(&*other).await;
    write(&*writer, 1, 10).await;
    assert_eq!(
        close(&*writer).await.unwrap(),
        DatabaseClose::CheckpointIncomplete
    );
    drop(writer);
    assert!(log_bytes(path) > 0, "the commit is only in the log");
    (other, reader)
}

#[tokio::test]
async fn a_commit_survives_a_close_with_a_busy_checkpoint() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("notes.db");
    let (other, reader) = close_with_busy_checkpoint(&path).await;

    // With the reader still there.
    let next = open(&path).await;
    assert_eq!(ids(&*next).await, [1]);
    drop(next);

    // And after every connection is gone.
    drop(reader);
    drop(other);
    let next = open(&path).await;
    assert_eq!(ids(&*next).await, [1]);
    assert_eq!(close(&*next).await.unwrap(), DatabaseClose::Checkpointed);
    drop(next);
    assert_eq!(log_bytes(&path), 0, "the next close empties the log");
    assert_eq!(ids(&*open(&path).await).await, [1]);
}

#[tokio::test]
#[ignore = "subprocess helper for a_commit_survives_a_busy_close_and_a_killed_process"]
async fn busy_close_until_killed_helper() {
    let root = PathBuf::from(std::env::var_os("BCODE_BUSY_CLOSE_ROOT").expect("root"));
    let _held = close_with_busy_checkpoint(&root.join("notes.db")).await;
    std::fs::write(root.join("closed"), b"").unwrap();
    std::future::pending::<()>().await;
}

/// A killed process keeps what the system has cached, so this shows where the commit is, not that it
/// was synced. The engine syncs the log at each commit.
#[tokio::test]
async fn a_commit_survives_a_busy_close_and_a_killed_process() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("notes.db");
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "db_close::tests::busy_close_until_killed_helper",
            "--ignored",
            "--nocapture",
        ])
        .env("BCODE_BUSY_CLOSE_ROOT", root.path())
        .spawn()
        .unwrap();
    while !root.path().join("closed").exists() {
        assert!(
            child.try_wait().unwrap().is_none(),
            "the helper ended early"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    child.kill().unwrap();
    child.wait().unwrap();
    assert!(log_bytes(&path) > 0, "the commit is only in the log");

    // The log is what carries the commit: a copy of the database file alone does not have it.
    let copy = root.path().join("copy.db");
    std::fs::copy(&path, &copy).unwrap();
    assert_eq!(ids(&*open(&copy).await).await, [] as [i64; 0]);

    let next = open(&path).await;
    assert_eq!(ids(&*next).await, [1]);
    assert_eq!(close(&*next).await.unwrap(), DatabaseClose::Checkpointed);
    drop(next);
    assert_eq!(log_bytes(&path), 0);
    assert_eq!(ids(&*open(&path).await).await, [1]);
}

/// Write `ROUNDS` times, each with its own open and a busy close, and return the largest log.
async fn largest_log_of_busy_closes(path: &Path) -> u64 {
    let mut largest = 0;
    for round in 0..ROUNDS {
        let writer = match empty_large_log(open_shared(path).await, path)
            .await
            .unwrap()
        {
            Some(writer) => writer,
            None => open_shared(path).await,
        };
        write(&**writer, round, ROUND_BYTES).await;
        let other = open(path).await;
        let reader = hold_reader(&*other).await;
        assert_eq!(
            close(&**writer).await.unwrap(),
            DatabaseClose::CheckpointIncomplete
        );
        drop(writer);
        drop(reader);
        drop(other);
        largest = largest.max(log_bytes(path));
    }
    largest
}

#[tokio::test]
async fn busy_closes_do_not_let_the_log_grow_without_limit() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("notes.db");
    drop(create(&path).await);

    let largest = largest_log_of_busy_closes(&path).await;

    // Large, and one more round on top of it.
    let limit = LARGE_LOG_BYTES + 2 * u64::try_from(ROUND_BYTES).unwrap();
    assert!(largest <= limit, "the log grew to {largest} bytes");
    let last = open(&path).await;
    assert_eq!(ids(&*last).await.len(), usize::try_from(ROUNDS).unwrap());
    assert_eq!(close(&*last).await.unwrap(), DatabaseClose::Checkpointed);
    drop(last);
    assert_eq!(log_bytes(&path), 0);
}

const SMALL_ROUNDS: usize = 16;
const LOG_LIMIT: u64 = LARGE_LOG_BYTES + 2 * 1024 * 1024;

#[tokio::test]
async fn busy_releases_of_a_session_do_not_let_its_log_grow_without_limit() {
    let root = tempfile::tempdir().unwrap();
    let manager = crate::SessionManager::persistent(root.path()).unwrap();
    let session = manager
        .create_session(None, root.path().to_path_buf())
        .await
        .unwrap();
    let path = crate::db::session_db_path(root.path(), session.id);
    for _ in 0..SMALL_ROUNDS {
        let client = bcode_session_models::ClientId::new();
        manager
            .attach_session_recent(session.id, client, 1)
            .await
            .unwrap();
        manager
            .append_event(
                session.id,
                bcode_session_models::SessionEventKind::SystemMessage {
                    text: "x".repeat(ROUND_BYTES),
                },
            )
            .await
            .unwrap();
        let other = open(&path).await;
        let reader = other.begin_transaction().await.unwrap();
        reader.select("events").execute(&*reader).await.unwrap();
        manager.detach_session(session.id, client).await.unwrap();
        assert!(
            !manager.session_is_owned(session.id).await,
            "a busy checkpoint does not keep the ownership"
        );
        assert!(log_bytes(&path) > 0);
        drop(reader);
        drop(other);
        assert!(log_bytes(&path) <= LOG_LIMIT, "{}", log_bytes(&path));
    }
}

#[tokio::test]
async fn busy_closes_of_the_catalog_do_not_let_its_log_grow_without_limit() {
    let root = tempfile::tempdir().unwrap();
    let path = crate::db::global_catalog_db_path(root.path());
    for round in 0..SMALL_ROUNDS {
        let catalog = crate::db::GlobalSessionDb::initialize_turso_in_root(root.path())
            .await
            .unwrap();
        catalog
            .set_draft_session_composer_draft(
                root.path(),
                &"x".repeat(ROUND_BYTES),
                u64::try_from(round).unwrap(),
            )
            .await
            .unwrap();
        let other = open(&path).await;
        let reader = other.begin_transaction().await.unwrap();
        reader.select("sessions").execute(&*reader).await.unwrap();
        assert_eq!(
            catalog.close().await.unwrap(),
            DatabaseClose::CheckpointIncomplete
        );
        drop(reader);
        drop(other);
        assert!(log_bytes(&path) <= LOG_LIMIT, "{}", log_bytes(&path));
    }
}

#[tokio::test]
async fn a_close_for_a_move_refuses_a_log_that_a_reader_keeps() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("notes.db");
    let (other, reader) = close_with_busy_checkpoint(&path).await;
    assert!(matches!(
        require_empty_log(&path),
        Err(SessionDbError::LogNotEmptied)
    ));
    assert!(matches!(
        close_with_empty_log(open_shared(&path).await).await,
        Err(SessionDbError::LogNotEmptied)
    ));

    drop(reader);
    drop(other);
    close_with_empty_log(open_shared(&path).await)
        .await
        .expect("the log empties once the reader is gone");
    require_empty_log(&path).expect("the file can move");
}

#[tokio::test]
async fn a_busy_catalog_keeps_its_lock_until_its_last_handle_is_dropped() {
    let root = tempfile::tempdir().unwrap();
    let catalog = crate::db::GlobalSessionDb::initialize_turso_in_root(root.path())
        .await
        .unwrap();
    catalog
        .set_draft_session_composer_draft(root.path(), "draft", 1)
        .await
        .unwrap();
    let other = open(&crate::db::global_catalog_db_path(root.path())).await;
    let reader = other.begin_transaction().await.unwrap();
    reader.select("sessions").execute(&*reader).await.unwrap();

    let clone = catalog.clone();
    assert_eq!(
        catalog.close().await.unwrap(),
        DatabaseClose::CheckpointIncomplete
    );
    assert!(crate::lease::acquire_catalog_lock(root.path()).is_err());
    drop(clone);
    crate::lease::acquire_catalog_lock(root.path()).expect("the lock is free");
}

#[tokio::test]
async fn closing_a_closed_database_is_not_a_busy_checkpoint() {
    let root = tempfile::tempdir().unwrap();
    let db = create(&root.path().join("notes.db")).await;
    assert_eq!(close(&*db).await.unwrap(), DatabaseClose::Checkpointed);
    assert_eq!(close(&*db).await.unwrap(), DatabaseClose::Checkpointed);
    assert!(db.check_connection().await.is_err());
}

/// A database whose close fails with the error that `failure` makes. It counts how often the log
/// could have been truncated.
#[derive(Debug)]
struct FailingClose {
    failure: fn() -> DatabaseError,
    truncations: Arc<AtomicUsize>,
}

impl FailingClose {
    fn new(failure: fn() -> DatabaseError) -> Self {
        Self {
            failure,
            truncations: Arc::default(),
        }
    }
}

#[async_trait::async_trait]
impl Database for FailingClose {
    async fn close(&self) -> Result<(), DatabaseError> {
        self.truncations.fetch_add(1, Ordering::SeqCst);
        Err((self.failure)())
    }
    async fn sqlite_checkpoint_truncate(&self) -> Result<Vec<Row>, DatabaseError> {
        self.truncations.fetch_add(1, Ordering::SeqCst);
        Ok(Vec::new())
    }
    async fn query(&self, _: &SelectQuery<'_>) -> Result<Vec<Row>, DatabaseError> {
        Err(DatabaseError::UnexpectedResult)
    }
    async fn query_first(&self, _: &SelectQuery<'_>) -> Result<Option<Row>, DatabaseError> {
        Err(DatabaseError::UnexpectedResult)
    }
    async fn exec_update(&self, _: &UpdateStatement<'_>) -> Result<Vec<Row>, DatabaseError> {
        Err(DatabaseError::UnexpectedResult)
    }
    async fn exec_update_first(
        &self,
        _: &UpdateStatement<'_>,
    ) -> Result<Option<Row>, DatabaseError> {
        Err(DatabaseError::UnexpectedResult)
    }
    async fn exec_insert(&self, _: &InsertStatement<'_>) -> Result<Row, DatabaseError> {
        Err(DatabaseError::UnexpectedResult)
    }
    async fn exec_upsert(&self, _: &UpsertStatement<'_>) -> Result<Vec<Row>, DatabaseError> {
        Err(DatabaseError::UnexpectedResult)
    }
    async fn exec_upsert_first(&self, _: &UpsertStatement<'_>) -> Result<Row, DatabaseError> {
        Err(DatabaseError::UnexpectedResult)
    }
    async fn exec_upsert_multi(
        &self,
        _: &UpsertMultiStatement<'_>,
    ) -> Result<Vec<Row>, DatabaseError> {
        Err(DatabaseError::UnexpectedResult)
    }
    async fn exec_delete(&self, _: &DeleteStatement<'_>) -> Result<Vec<Row>, DatabaseError> {
        Err(DatabaseError::UnexpectedResult)
    }
    async fn exec_delete_first(
        &self,
        _: &DeleteStatement<'_>,
    ) -> Result<Option<Row>, DatabaseError> {
        Err(DatabaseError::UnexpectedResult)
    }
    async fn exec_create_table(
        &self,
        _: &schema::CreateTableStatement<'_>,
    ) -> Result<(), DatabaseError> {
        Err(DatabaseError::UnexpectedResult)
    }
    async fn exec_drop_table(
        &self,
        _: &schema::DropTableStatement<'_>,
    ) -> Result<(), DatabaseError> {
        Err(DatabaseError::UnexpectedResult)
    }
    async fn exec_create_index(
        &self,
        _: &schema::CreateIndexStatement<'_>,
    ) -> Result<(), DatabaseError> {
        Err(DatabaseError::UnexpectedResult)
    }
    async fn exec_drop_index(
        &self,
        _: &schema::DropIndexStatement<'_>,
    ) -> Result<(), DatabaseError> {
        Err(DatabaseError::UnexpectedResult)
    }
    async fn exec_alter_table(
        &self,
        _: &schema::AlterTableStatement<'_>,
    ) -> Result<(), DatabaseError> {
        Err(DatabaseError::UnexpectedResult)
    }
    async fn table_exists(&self, _: &str) -> Result<bool, DatabaseError> {
        Err(DatabaseError::UnexpectedResult)
    }
    async fn list_tables(&self) -> Result<Vec<String>, DatabaseError> {
        Err(DatabaseError::UnexpectedResult)
    }
    async fn get_table_info(&self, _: &str) -> Result<Option<schema::TableInfo>, DatabaseError> {
        Err(DatabaseError::UnexpectedResult)
    }
    async fn get_table_columns(&self, _: &str) -> Result<Vec<schema::ColumnInfo>, DatabaseError> {
        Err(DatabaseError::UnexpectedResult)
    }
    async fn column_exists(&self, _: &str, _: &str) -> Result<bool, DatabaseError> {
        Err(DatabaseError::UnexpectedResult)
    }
    async fn begin_transaction(&self) -> Result<Box<dyn DatabaseTransaction>, DatabaseError> {
        Err(DatabaseError::UnexpectedResult)
    }
}

/// After a failed sync of the database file, the log on disk is the only durable copy, and another
/// checkpoint of the same connection would truncate it.
#[tokio::test]
async fn a_failed_close_never_truncates_the_log_again() {
    let failing = FailingClose::new(|| DatabaseError::CheckpointIncomplete);
    assert_eq!(
        close(&failing).await.unwrap(),
        DatabaseClose::CheckpointIncomplete
    );
    assert_eq!(failing.truncations.load(Ordering::SeqCst), 1);

    // Every other failure is returned as it is, also one that merely mentions a busy database.
    let failures: [fn() -> DatabaseError; 3] = [
        || DatabaseError::QueryFailed("Checkpoint failed: input/output error".to_owned()),
        || DatabaseError::QueryFailed("the disk is busy".to_owned()),
        || DatabaseError::Busy,
    ];
    for failure in failures {
        let failing = FailingClose::new(failure);
        let error = close(&failing).await.unwrap_err();
        assert_eq!(error.to_string(), failure().to_string());
        assert_eq!(failing.truncations.load(Ordering::SeqCst), 1);
    }
}

#[tokio::test]
async fn a_failed_close_for_a_move_stops_the_move_at_once() {
    let failing = FailingClose::new(|| DatabaseError::CheckpointIncomplete);
    let truncations = Arc::clone(&failing.truncations);
    let closed = close_with_empty_log(Arc::new(Box::new(failing))).await;
    assert!(matches!(closed, Err(SessionDbError::LogNotEmptied)));
    assert_eq!(truncations.load(Ordering::SeqCst), 1);

    let failing = FailingClose::new(|| DatabaseError::QueryFailed("i/o error".to_owned()));
    let truncations = Arc::clone(&failing.truncations);
    let closed = close_with_empty_log(Arc::new(Box::new(failing))).await;
    assert!(matches!(closed, Err(SessionDbError::Database(_))));
    assert_eq!(truncations.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_session_whose_connection_stays_shared_is_closed_only_once() {
    let failing = FailingClose::new(|| DatabaseError::CheckpointIncomplete);
    let truncations = Arc::clone(&failing.truncations);
    let summary = crate::SessionManager::default()
        .create_session(None, PathBuf::from("/tmp"))
        .await
        .unwrap();
    let db = crate::db::SessionDb::from_connection(summary.id, Box::new(failing));
    let clone = db.clone();
    let session = crate::actor::SessionHandle::new_with_db(
        SessionState::from_catalog_summary(summary),
        None,
        None,
        Some(db),
    );

    for _ in 0..2 {
        assert!(matches!(
            session.release_ownership_if_quiescent().await.unwrap(),
            SessionOwnershipRelease::Blocked(_)
        ));
    }
    drop(clone);
    assert_eq!(
        session.release_ownership_if_quiescent().await.unwrap(),
        SessionOwnershipRelease::Released
    );
    assert_eq!(truncations.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_large_log_is_emptied_by_a_connection_that_ends() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("notes.db");
    let writer = create(&path).await;
    let small = empty_large_log(Arc::new(writer), &path).await.unwrap();
    let writer = small.expect("a small log leaves the connection alone");

    let other = open(&path).await;
    let reader = hold_reader(&*other).await;
    let bytes = usize::try_from(LARGE_LOG_BYTES).unwrap() + ROUND_BYTES;
    write(&**writer, 1, bytes).await;
    assert!(log_bytes(&path) > LARGE_LOG_BYTES);
    assert!(
        empty_large_log(writer, &path).await.unwrap().is_none(),
        "a busy checkpoint also ends the connection"
    );
    drop(reader);
    drop(other);
    let writer = open_shared(&path).await;
    assert_eq!(ids(&**writer).await, [1]);
    assert!(empty_large_log(writer, &path).await.unwrap().is_none());
    assert_eq!(log_bytes(&path), 0);
    assert_eq!(ids(&*open(&path).await).await, [1]);
}

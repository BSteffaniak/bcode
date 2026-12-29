//! Databases whose migrations an earlier version recorded, without an order or a key.

use std::path::Path;

use switchy::database::{
    Database, DatabaseValue,
    query::FilterableQuery as _,
    schema::{Column, DataType, alter_table, create_table, drop_index, drop_table},
};

use crate::repair::RepairStatus;

use super::{GlobalSessionDb, SessionDb, SessionStorageCompatibility, global_catalog_db_path};

const CATALOG_RECORDS: &str = "__bcode_global_migrations";
const SESSION_RECORDS: &str = "__bcode_session_migrations";
/// The migrations of the catalog that come after the two of the first version.
const LATER_CATALOG_MIGRATIONS: [&str; 3] = [
    "003_global_composer_drafts_table",
    "004_global_session_parent_column",
    "005_global_session_parent_index",
];

/// Bring the records of `table` into the form of the earlier version, without those of `pending`.
async fn to_earlier_records(db: &dyn Database, table: &str, pending: &[&str]) {
    let rows = db
        .select(table)
        .columns(&["id", "up_checksum", "down_checksum"])
        .execute(db)
        .await
        .unwrap();
    drop_table(table).execute(db).await.unwrap();
    let mut earlier = create_table(table);
    for (name, data_type, nullable) in [
        ("id", DataType::Text, false),
        ("run_on", DataType::DateTime, false),
        ("finished_on", DataType::DateTime, true),
        ("up_checksum", DataType::VarChar(64), false),
        ("down_checksum", DataType::VarChar(64), false),
        ("status", DataType::Text, false),
        ("failure_reason", DataType::Text, true),
    ] {
        earlier = earlier.column(Column {
            name: name.to_owned(),
            nullable,
            auto_increment: false,
            data_type,
            default: (name == "run_on").then_some(DatabaseValue::Now),
        });
    }
    earlier.execute(db).await.unwrap();
    for row in rows {
        let id = row.get("id").unwrap();
        if pending.contains(&id.as_str().unwrap()) {
            continue;
        }
        db.insert(table)
            .value("id", id)
            .value("finished_on", DatabaseValue::Now)
            .value("up_checksum", row.get("up_checksum").unwrap())
            .value("down_checksum", row.get("down_checksum").unwrap())
            .value("status", "completed")
            .execute(db)
            .await
            .unwrap();
    }
}

/// Bring the catalog in `db` back to the first version.
async fn to_earlier_catalog(db: &dyn Database) {
    to_earlier_records(db, CATALOG_RECORDS, &LATER_CATALOG_MIGRATIONS).await;
    drop_table("composer_drafts").execute(db).await.unwrap();
    drop_index("idx_sessions_parent_id", "sessions")
        .execute(db)
        .await
        .unwrap();
    drop_parent_column(db).await;
}

async fn add_parent_column(db: &dyn Database) {
    alter_table("sessions")
        .add_column("parent_id".to_owned(), DataType::Text, true, None)
        .execute(db)
        .await
        .unwrap();
}

async fn drop_parent_column(db: &dyn Database) {
    alter_table("sessions")
        .drop_column("parent_id".to_owned())
        .execute(db)
        .await
        .unwrap();
}

async fn record_count(db: &dyn Database) -> usize {
    db.select(CATALOG_RECORDS).execute(db).await.unwrap().len()
}

async fn has_order(db: &dyn Database, table: &str) -> bool {
    db.column_exists(table, "run_order").await.unwrap()
}

fn bytes(path: &Path) -> [Vec<u8>; 2] {
    let mut log = path.as_os_str().to_owned();
    log.push("-wal");
    [
        std::fs::read(path).unwrap(),
        std::fs::read(log).unwrap_or_default(),
    ]
}

#[tokio::test]
async fn a_catalog_without_pending_migrations_is_not_written() {
    let root = tempfile::tempdir().unwrap();
    let path = global_catalog_db_path(root.path());
    let catalog = GlobalSessionDb::open_turso_in_root(root.path())
        .await
        .unwrap();
    to_earlier_records(catalog.database(), CATALOG_RECORDS, &[]).await;
    drop(catalog);
    let before = bytes(&path);

    drop(
        GlobalSessionDb::open_turso_in_root(root.path())
            .await
            .unwrap(),
    );
    let is_unchanged = bytes(&path) == before;
    assert!(is_unchanged);
}

#[tokio::test]
async fn an_earlier_catalog_gets_all_pending_migrations_or_none() {
    let root = tempfile::tempdir().unwrap();
    let catalog = GlobalSessionDb::open_turso_in_root(root.path())
        .await
        .unwrap();
    let db = catalog.database();
    let count = record_count(db).await;
    to_earlier_catalog(db).await;
    // The second one that is pending fails, since its column is there.
    add_parent_column(db).await;
    super::run_global_migrations(db).await.unwrap_err();
    assert!(!db.table_exists("composer_drafts").await.unwrap());
    assert!(!has_order(db, CATALOG_RECORDS).await);
    drop_parent_column(db).await;
    drop(catalog);

    let catalog = GlobalSessionDb::open_turso_in_root(root.path())
        .await
        .unwrap();
    let db = catalog.database();
    assert!(db.table_exists("composer_drafts").await.unwrap());
    assert!(db.column_exists("sessions", "parent_id").await.unwrap());
    assert!(has_order(db, CATALOG_RECORDS).await);
    let lock = format!("{CATALOG_RECORDS}_lock");
    assert!(!db.table_exists(&lock).await.unwrap());
    assert_eq!(record_count(db).await, count);
}

#[tokio::test]
async fn the_doctor_changes_nothing_in_an_earlier_catalog() {
    let root = tempfile::tempdir().unwrap();
    let path = global_catalog_db_path(root.path());
    let files = || {
        let mut names: Vec<_> = std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        names.sort();
        (names, bytes(&path))
    };
    let catalog = GlobalSessionDb::open_turso_in_root(root.path())
        .await
        .unwrap();
    to_earlier_catalog(catalog.database()).await;
    drop(catalog);
    let before = files();

    let report = crate::repair::doctor_catalog(root.path()).await.unwrap();
    assert_eq!(report.status, RepairStatus::Ok, "{report:?}");
    let is_unchanged = files() == before;
    assert!(is_unchanged);

    // An open can't go on from a migration that was left in progress, which the doctor tells.
    let catalog = GlobalSessionDb::open_turso_without_catalog_lock(&path)
        .await
        .unwrap();
    let db = catalog.database();
    db.update(CATALOG_RECORDS)
        .value("status", "in_progress")
        .where_eq("id", LATER_CATALOG_MIGRATIONS[2])
        .execute(db)
        .await
        .unwrap();
    drop(catalog);
    let before = files();
    let report = crate::repair::doctor_catalog(root.path()).await.unwrap();
    assert_eq!(report.status, RepairStatus::ManualRequired);
    let error = report.final_error.unwrap();
    assert!(error.contains(LATER_CATALOG_MIGRATIONS[2]), "{error}");
    let is_unchanged = files() == before;
    assert!(is_unchanged);
}

#[tokio::test]
async fn the_records_of_an_earlier_session_are_read_and_upgraded_in_its_migration() {
    let root = tempfile::tempdir().unwrap();
    let id = bcode_session_models::SessionId::new();
    let session = SessionDb::open_turso_in_root(id, root.path())
        .await
        .unwrap();
    let db = session.database();
    // The tables of the last epoch are empty in a new session.
    let last = [
        ("084_session_storage_features", "session_storage_features"),
        ("085_session_schema_steps", "__bcode_session_schema_steps"),
    ];
    for (_, table) in last {
        drop_table(table).execute(db).await.unwrap();
    }
    to_earlier_records(db, SESSION_RECORDS, &last.map(|(id, _)| id)).await;
    db.update("session_storage_contract")
        .value("writer_epoch", 30_i64)
        .where_eq("contract_id", 1_i64)
        .execute(db)
        .await
        .unwrap();
    assert_eq!(
        session.storage_compatibility().await.unwrap(),
        SessionStorageCompatibility::KnownLegacy { writer_epoch: 30 }
    );

    // As a crash before the commit
    let transaction = db.begin_transaction().await.unwrap();
    super::run_session_migrations(&*transaction).await.unwrap();
    assert!(has_order(&*transaction, SESSION_RECORDS).await);
    transaction.rollback().await.unwrap();
    assert!(!has_order(db, SESSION_RECORDS).await);
    assert!(!db.table_exists(last[0].1).await.unwrap());

    let transaction = db.begin_transaction().await.unwrap();
    super::run_session_migrations(&*transaction).await.unwrap();
    transaction.commit().await.unwrap();
    assert!(has_order(db, SESSION_RECORDS).await);
    assert!(db.table_exists(last[1].1).await.unwrap());
    let lock = format!("{SESSION_RECORDS}_lock");
    assert!(!db.table_exists(&lock).await.unwrap());
}

//! Writer-30 stores enter the feature era through the 30-to-31 edge.
//!
//! Writer 30 and writer 31 share event schema 61. Writer 31 adds the session storage feature
//! record and the schema-step ledger and is the last writer epoch. The edge preserves canonical
//! payloads, rebuilds every current projection, and records no feature: entering the feature era
//! never narrows which feature-era builds can use the session.
//! The writer-30 state is reconstructed from a current store by removing the feature-era tables and
//! their ledger rows and relabeling the contract. No raw SQL or alternate projector is used.

#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

use bcode_session::{
    SessionManager,
    db::{SessionDb, SessionStorageCompatibility},
    lease::{acquire_maintenance_session_write_lock, acquire_session_maintenance_guard},
};
use bcode_session_migration::{build_target_receipt, normalize_canonical_row_for_writer_epoch};
use bcode_session_migration_target::{
    CURRENT_EVENT_SCHEMA, CURRENT_WRITER_EPOCH, MigrationPolicyCallbacks,
};
use bcode_session_models::{ClientId, SessionEventKind, SessionId, TurnAdmissionMetadata};
use std::{path::Path, sync::Arc};
use switchy::database::{DatabaseValue, query::FilterableQuery};

const SOURCE_WRITER: u32 = 30;
const FEATURE_ERA_TABLES: [(&str, &str); 2] = [
    ("084_session_storage_features", "session_storage_features"),
    ("085_session_schema_steps", "__bcode_session_schema_steps"),
];

fn user_message(text: &str) -> SessionEventKind {
    SessionEventKind::UserMessage {
        client_id: ClientId::new(),
        text: text.into(),
        admission: TurnAdmissionMetadata::default(),
    }
}

async fn session_with_messages(root: &Path, count: usize) -> SessionId {
    let manager = SessionManager::persistent(root).unwrap();
    let session = manager.create_session(None, root.into()).await.unwrap();
    for index in 0..count {
        manager
            .append_event(session.id, user_message(&format!("released-{index}")))
            .await
            .unwrap();
    }
    manager.shutdown_catalog_updates().await;
    drop(manager);
    session.id
}

/// Reconstruct a writer-30 store: no feature-era tables or ledger rows, contract epoch 30.
async fn reconstruct_writer_30(root: &Path, session: SessionId) {
    let db = SessionDb::open_turso_in_root(session, root).await.unwrap();
    for (migration, table) in FEATURE_ERA_TABLES {
        switchy::database::schema::drop_table(table)
            .execute(db.database())
            .await
            .unwrap();
        db.database()
            .delete("__bcode_session_migrations")
            .where_eq("id", migration)
            .execute(db.database())
            .await
            .unwrap();
    }
    db.database()
        .update("session_storage_contract")
        .value(
            "writer_epoch",
            DatabaseValue::Int64(i64::from(SOURCE_WRITER)),
        )
        .where_eq("contract_id", 1)
        .execute(db.database())
        .await
        .unwrap();
}

async fn migrate(root: &Path, session: SessionId) -> SessionDb {
    let maintenance = acquire_session_maintenance_guard(root, session).unwrap();
    let write = acquire_maintenance_session_write_lock(&maintenance, root, session).unwrap();
    SessionDb::migrate_turso_in_root_observed_with_operation(
        session,
        root,
        &maintenance,
        &write,
        bcode_metrics::MetricsRegistry::disabled(),
        None,
        None,
        MigrationPolicyCallbacks {
            normalize: Arc::new(|row| {
                normalize_canonical_row_for_writer_epoch(row, SOURCE_WRITER)
                    .map_err(|error| error.to_string())
            }),
            build_receipt: Arc::new(build_target_receipt),
        },
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn writer_30_store_enters_the_feature_era_losslessly_without_recording_features() {
    assert_eq!(CURRENT_WRITER_EPOCH, 31);
    let root = tempfile::tempdir().unwrap();
    let session = session_with_messages(root.path(), 3).await;
    reconstruct_writer_30(root.path(), session).await;

    let legacy = SessionDb::open_existing_turso_in_root(session, root.path())
        .await
        .unwrap();
    assert_eq!(
        legacy.storage_compatibility().await.unwrap(),
        SessionStorageCompatibility::KnownLegacy {
            writer_epoch: u64::from(SOURCE_WRITER)
        }
    );
    let source = legacy.canonical_rows_page(0, 64).await.unwrap();
    drop(legacy);

    let db = migrate(root.path(), session).await;
    assert_eq!(
        db.storage_writer_epoch().await.unwrap(),
        u64::from(CURRENT_WRITER_EPOCH)
    );
    let rows = db.canonical_rows_page(0, 64).await.unwrap();
    assert_eq!(
        rows.iter().map(|row| &row.payload).collect::<Vec<_>>(),
        source.iter().map(|row| &row.payload).collect::<Vec<_>>(),
        "canonical payloads are unchanged"
    );
    assert!(
        rows.iter()
            .all(|row| row.schema_version == CURRENT_EVENT_SCHEMA)
    );
    let features = db
        .database()
        .select("session_storage_features")
        .execute(db.database())
        .await
        .unwrap();
    assert_eq!(
        features.len(),
        0,
        "entering the feature era records no feature"
    );
    drop(db);

    let manager = SessionManager::persistent(root.path()).unwrap();
    manager
        .append_event(session, user_message("current"))
        .await
        .unwrap();
    manager.shutdown_catalog_updates().await;
    drop(manager);

    let reopened = SessionDb::open_existing_turso_in_root(session, root.path())
        .await
        .unwrap();
    reopened.validate_write_readiness().await.unwrap();
    assert_eq!(
        reopened.canonical_rows_page(0, 64).await.unwrap().len(),
        source.len() + 1
    );
}

//! Upgrading a session adds schema and catches extension projections up without recording a
//! storage feature.
//!
//! A newer build is reproduced by passing this build's upgrade functions a schema step and an
//! extension projection that production does not define; appends through the session manager
//! act as an older build that maintains neither.

#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

use std::sync::atomic::{AtomicU64, Ordering};

use bcode_session::SessionManager;
use bcode_session::db::{SessionDb, SessionDbError, SessionDbResult};
use bcode_session::storage_upgrade::{
    AdditiveSchemaOperation, ExtensionProjection, SchemaStep, apply_schema_steps,
    catch_up_extension_projections, project_extension_projections,
};
use bcode_session_models::{ClientId, SessionEvent, SessionEventKind, SessionId};
use switchy::database::schema::{Column, DataType, create_table};
use switchy::database::{Database, DatabaseValue, query::FilterableQuery as _};

const TABLE: &str = "test_extension_events";

fn create_events_table() -> AdditiveSchemaOperation {
    AdditiveSchemaOperation::CreateTable(
        create_table(TABLE)
            .if_not_exists(true)
            .column(Column {
                name: "event_seq".into(),
                data_type: DataType::BigInt,
                nullable: false,
                auto_increment: false,
                default: None,
            })
            .primary_key("event_seq"),
    )
}

fn add_required_column() -> AdditiveSchemaOperation {
    AdditiveSchemaOperation::AddColumn {
        table: "session_state",
        column: Column {
            name: "required_without_default".into(),
            data_type: DataType::Text,
            nullable: false,
            auto_increment: false,
            default: None,
        },
    }
}

const STEPS: &[SchemaStep] = &[SchemaStep {
    id: "test.extension_events.table",
    feature: "test.extension",
    operation: create_events_table,
}];

/// Records every event it sees, and counts how many it was given.
struct EventLog {
    projected: AtomicU64,
}

impl ExtensionProjection for EventLog {
    fn id(&self) -> &'static str {
        "test.extension_events"
    }

    fn version(&self) -> u32 {
        1
    }

    fn project<'a>(
        &'a self,
        db: &'a dyn Database,
        event: &'a SessionEvent,
    ) -> std::pin::Pin<Box<dyn Future<Output = SessionDbResult<()>> + Send + 'a>> {
        Box::pin(async move {
            self.projected.fetch_add(1, Ordering::SeqCst);
            db.insert(TABLE)
                .value(
                    "event_seq",
                    DatabaseValue::Int64(i64::try_from(event.sequence).unwrap()),
                )
                .execute(db)
                .await?;
            Ok(())
        })
    }

    fn reset<'a>(
        &'a self,
        db: &'a dyn Database,
    ) -> std::pin::Pin<Box<dyn Future<Output = SessionDbResult<()>> + Send + 'a>> {
        Box::pin(async move {
            db.delete(TABLE).execute(db).await?;
            Ok(())
        })
    }
}

async fn session_with_messages(root: &std::path::Path, count: usize) -> SessionId {
    let manager = SessionManager::persistent(root).unwrap();
    let session = manager.create_session(None, root.into()).await.unwrap();
    append_messages(&manager, session.id, count).await;
    manager.shutdown_catalog_updates().await;
    session.id
}

async fn append_messages(manager: &SessionManager, session: SessionId, count: usize) {
    for index in 0..count {
        manager
            .append_event(
                session,
                SessionEventKind::UserMessage {
                    client_id: ClientId::new(),
                    text: format!("message-{index}"),
                    admission: bcode_session_models::TurnAdmissionMetadata::default(),
                },
            )
            .await
            .unwrap();
    }
}

async fn logged(db: &SessionDb) -> Vec<i64> {
    db.database()
        .select(TABLE)
        .columns(&["event_seq"])
        .sort("event_seq", switchy::database::query::SortDirection::Asc)
        .execute(db.database())
        .await
        .unwrap()
        .iter()
        .map(|row| row.get("event_seq").unwrap().as_i64().unwrap())
        .collect()
}

async fn tail(db: &SessionDb) -> i64 {
    i64::try_from(db.last_event_sequence().await.unwrap().unwrap()).unwrap()
}

#[tokio::test]
async fn schema_steps_apply_once_and_leave_feature_records_alone() {
    let root = tempfile::tempdir().unwrap();
    let session = session_with_messages(root.path(), 1).await;
    let db = SessionDb::open_existing_turso_in_root(session, root.path())
        .await
        .unwrap();
    assert_eq!(apply_schema_steps(db.database(), STEPS).await.unwrap(), 1);
    assert_eq!(apply_schema_steps(db.database(), STEPS).await.unwrap(), 0);
    assert_eq!(logged(&db).await, Vec::<i64>::new());
    let features = db
        .database()
        .select("session_storage_features")
        .execute(db.database())
        .await
        .unwrap();
    assert_eq!(features.len(), 0);
    db.validate_write_readiness().await.unwrap();
}

#[tokio::test]
async fn a_non_additive_schema_step_is_refused_and_nothing_is_applied() {
    let root = tempfile::tempdir().unwrap();
    let session = session_with_messages(root.path(), 1).await;
    let db = SessionDb::open_existing_turso_in_root(session, root.path())
        .await
        .unwrap();
    let steps = [
        SchemaStep {
            id: "test.extension_events.table",
            feature: "test.extension",
            operation: create_events_table,
        },
        SchemaStep {
            id: "test.required_column",
            feature: "test.extension",
            operation: add_required_column,
        },
    ];
    assert!(apply_schema_steps(db.database(), &steps).await.is_err());
    let applied = db
        .database()
        .select("__bcode_session_schema_steps")
        .where_eq("feature_id", "test.extension")
        .execute(db.database())
        .await
        .unwrap();
    assert_eq!(applied.len(), 0);
}

#[tokio::test]
async fn an_extension_projection_backfills_then_catches_up_after_an_older_build_appends() {
    let root = tempfile::tempdir().unwrap();
    let session = session_with_messages(root.path(), 3).await;
    let projection = EventLog {
        projected: AtomicU64::new(0),
    };
    let projections: [&dyn ExtensionProjection; 1] = [&projection];

    let db = SessionDb::open_existing_turso_in_root(session, root.path())
        .await
        .unwrap();
    apply_schema_steps(db.database(), STEPS).await.unwrap();
    let backfilled = catch_up_extension_projections(db.database(), session, &projections, 2)
        .await
        .unwrap();
    let first_tail = tail(&db).await;
    assert_eq!(backfilled, u64::try_from(first_tail + 1).unwrap());
    assert_eq!(logged(&db).await, (0..=first_tail).collect::<Vec<_>>());
    drop(db);

    // An older build appends without maintaining the projection.
    let manager = SessionManager::persistent(root.path()).unwrap();
    append_messages(&manager, session, 2).await;
    manager.shutdown_catalog_updates().await;
    drop(manager);

    let db = SessionDb::open_existing_turso_in_root(session, root.path())
        .await
        .unwrap();
    db.validate_write_readiness().await.unwrap();
    let before = projection.projected.load(Ordering::SeqCst);
    let caught_up = catch_up_extension_projections(db.database(), session, &projections, 2)
        .await
        .unwrap();
    let second_tail = tail(&db).await;
    assert_eq!(caught_up, u64::try_from(second_tail - first_tail).unwrap());
    assert_eq!(
        projection.projected.load(Ordering::SeqCst) - before,
        caught_up,
        "only the events after the checkpoint are projected"
    );
    assert_eq!(logged(&db).await, (0..=second_tail).collect::<Vec<_>>());
    assert_eq!(
        catch_up_extension_projections(db.database(), session, &projections, 2)
            .await
            .unwrap(),
        0
    );

    // A build that maintains the projection keeps it current as it appends.
    let next = SessionEvent {
        schema_version: bcode_session_models::CURRENT_SESSION_EVENT_SCHEMA_VERSION,
        sequence: u64::try_from(second_tail + 1).unwrap(),
        timestamp_ms: 0,
        session_id: session,
        provenance: None,
        kind: SessionEventKind::SessionRenamed { name: None },
    };
    project_extension_projections(db.database(), &projections, &next)
        .await
        .unwrap();
    assert_eq!(logged(&db).await.last(), Some(&(second_tail + 1)));

    // The checkpoint now names that event: it is not projected twice, and none is skipped.
    let event = |sequence: i64| SessionEvent {
        sequence: u64::try_from(sequence).unwrap(),
        ..next.clone()
    };
    for refused in [second_tail + 1, second_tail + 3] {
        assert!(matches!(
            project_extension_projections(db.database(), &projections, &event(refused)).await,
            Err(SessionDbError::ProjectionStale { .. })
        ));
    }
    project_extension_projections(db.database(), &projections, &event(second_tail + 2))
        .await
        .unwrap();
    assert_eq!(logged(&db).await, (0..=second_tail + 2).collect::<Vec<_>>());
}

#[tokio::test]
async fn an_extension_checkpoint_ahead_of_history_is_damage() {
    let root = tempfile::tempdir().unwrap();
    let session = session_with_messages(root.path(), 1).await;
    let projection = EventLog {
        projected: AtomicU64::new(0),
    };
    let projections: [&dyn ExtensionProjection; 1] = [&projection];
    let db = SessionDb::open_existing_turso_in_root(session, root.path())
        .await
        .unwrap();
    apply_schema_steps(db.database(), STEPS).await.unwrap();
    catch_up_extension_projections(db.database(), session, &projections, 8)
        .await
        .unwrap();
    db.database()
        .update("projection_checkpoints")
        .value("last_event_seq", DatabaseValue::Int64(tail(&db).await + 5))
        .where_eq("projection_name", projection.id())
        .execute(db.database())
        .await
        .unwrap();
    assert!(matches!(
        catch_up_extension_projections(db.database(), session, &projections, 8).await,
        Err(SessionDbError::ProjectionStale { .. })
    ));
}

#[tokio::test]
async fn an_extension_checkpoint_of_another_version_is_incompatible() {
    let root = tempfile::tempdir().unwrap();
    let session = session_with_messages(root.path(), 1).await;
    let projection = EventLog {
        projected: AtomicU64::new(0),
    };
    let projections: [&dyn ExtensionProjection; 1] = [&projection];
    let db = SessionDb::open_existing_turso_in_root(session, root.path())
        .await
        .unwrap();
    apply_schema_steps(db.database(), STEPS).await.unwrap();
    catch_up_extension_projections(db.database(), session, &projections, 8)
        .await
        .unwrap();
    db.database()
        .update("projection_checkpoints")
        .value("projection_version", DatabaseValue::Int64(2))
        .where_eq("projection_name", projection.id())
        .execute(db.database())
        .await
        .unwrap();
    assert!(matches!(
        catch_up_extension_projections(db.database(), session, &projections, 8).await,
        Err(SessionDbError::ProjectionIncompatible { .. })
    ));
}

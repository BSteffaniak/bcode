//! Sessions decide what a build may do with them from the storage features they record.
//!
//! A newer build's features are reproduced here by recording, or listing in an event, feature
//! identifiers this build does not implement.

#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

use bcode_session::db::{SessionDb, SessionDbError};
use bcode_session::persisted::{PersistedSessionEventError, decode_session_event};
use bcode_session_models::{CURRENT_SESSION_EVENT_SCHEMA_VERSION, SessionEventKind, SessionId};
use switchy::database::DatabaseValue;

async fn session_recording(class: &str) -> (tempfile::TempDir, SessionDb) {
    let root = tempfile::tempdir().unwrap();
    let db = SessionDb::open_turso_in_root(SessionId::new(), root.path())
        .await
        .unwrap();
    db.database()
        .insert("session_storage_features")
        .value("feature_id", format!("newer.{class}"))
        .value("class", class)
        .value("first_event_seq", DatabaseValue::Int64(0))
        .value("introduced_by", "newer-build")
        .value("recorded_at_ms", DatabaseValue::Int64(0))
        .execute(db.database())
        .await
        .unwrap();
    (root, db)
}

fn missing(error: &SessionDbError) -> Option<(Vec<String>, bool)> {
    match error {
        SessionDbError::RequiresStorageFeatures { features, readable } => Some((
            features.iter().map(|feature| feature.id.clone()).collect(),
            *readable,
        )),
        _ => None,
    }
}

#[tokio::test]
async fn a_session_without_features_is_fully_usable() {
    let root = tempfile::tempdir().unwrap();
    let db = SessionDb::open_turso_in_root(SessionId::new(), root.path())
        .await
        .unwrap();
    db.validate_write_readiness().await.unwrap();
    db.validate_read_readiness().await.unwrap();
}

#[tokio::test]
async fn an_unknown_compat_feature_never_blocks() {
    let (_root, db) = session_recording("compat").await;
    db.validate_write_readiness().await.unwrap();
    db.validate_read_readiness().await.unwrap();
}

#[tokio::test]
async fn an_unknown_write_incompatible_feature_allows_reads_and_refuses_writes() {
    let (_root, db) = session_recording("write_incompat").await;
    db.validate_read_readiness().await.unwrap();
    let error = db.validate_write_readiness().await.unwrap_err();
    assert_eq!(
        missing(&error),
        Some((vec!["newer.write_incompat".to_owned()], true))
    );
    assert!(
        error.to_string().contains("added by Bcode newer-build"),
        "{error}"
    );
}

#[tokio::test]
async fn an_unknown_read_incompatible_feature_refuses_reads_and_writes() {
    let (_root, db) = session_recording("read_incompat").await;
    for error in [
        db.validate_read_readiness().await.unwrap_err(),
        db.validate_write_readiness().await.unwrap_err(),
    ] {
        assert_eq!(
            missing(&error),
            Some((vec!["newer.read_incompat".to_owned()], false))
        );
    }
}

#[tokio::test]
async fn an_unrecognized_feature_class_is_treated_as_unreadable() {
    let (_root, db) = session_recording("some_future_class").await;
    assert!(missing(&db.validate_read_readiness().await.unwrap_err()).is_some());
}

fn payload(kind: &serde_json::Value, features: &serde_json::Value) -> String {
    serde_json::json!({
        "schema_version": CURRENT_SESSION_EVENT_SCHEMA_VERSION,
        "sequence": 7,
        "timestamp_ms": 1,
        "session_id": SessionId::new(),
        "storage_features": features,
        "kind": kind,
    })
    .to_string()
}

#[test]
fn an_unknown_event_kind_of_a_compat_feature_is_preserved_as_inert_history() {
    let event = decode_session_event(&payload(
        &serde_json::json!({ "newer_kind": { "detail": 1 } }),
        &serde_json::json!([{ "id": "newer.kind", "class": "compat" }]),
    ))
    .unwrap();
    assert_eq!(event.sequence, 7);
    assert_eq!(
        event.kind,
        SessionEventKind::InertHistory {
            event_type: "newer_kind".into(),
            payload: serde_json::json!({ "detail": 1 }),
        }
    );
}

#[test]
fn a_known_event_with_an_unknown_compat_field_decodes_as_itself() {
    let event = decode_session_event(&payload(
        &serde_json::json!({ "session_renamed": { "name": "kept", "newer_field": true } }),
        &serde_json::json!([{ "id": "newer.field", "class": "compat" }]),
    ))
    .unwrap();
    assert_eq!(
        event.kind,
        SessionEventKind::SessionRenamed {
            name: Some("kept".into())
        }
    );
}

#[test]
fn an_event_using_an_unreadable_feature_is_refused() {
    let error = decode_session_event(&payload(
        &serde_json::json!({ "newer_kind": {} }),
        &serde_json::json!([{ "id": "newer.encoding", "class": "read_incompat" }]),
    ))
    .unwrap_err();
    assert!(matches!(
        error,
        PersistedSessionEventError::UnsupportedStorageFeature { .. }
    ));
}

#[test]
fn an_unknown_event_kind_without_a_feature_is_still_damage() {
    let error = decode_session_event(&payload(
        &serde_json::json!({ "newer_kind": {} }),
        &serde_json::json!([]),
    ))
    .unwrap_err();
    assert!(matches!(
        error,
        PersistedSessionEventError::UnsupportedEventKind { .. }
    ));
}

async fn managed_session_recording(class: &str) -> (tempfile::TempDir, SessionId) {
    let root = tempfile::tempdir().unwrap();
    let manager = bcode_session::SessionManager::persistent(root.path()).unwrap();
    let session = manager
        .create_session(None, root.path().into())
        .await
        .unwrap();
    manager
        .append_event(
            session.id,
            SessionEventKind::SessionRenamed {
                name: Some("before".into()),
            },
        )
        .await
        .unwrap();
    manager.shutdown_catalog_updates().await;
    drop(manager);
    let db = SessionDb::open_existing_turso_in_root(session.id, root.path())
        .await
        .unwrap();
    db.database()
        .insert("session_storage_features")
        .value("feature_id", format!("newer.{class}"))
        .value("class", class)
        .value("recorded_at_ms", DatabaseValue::Int64(0))
        .execute(db.database())
        .await
        .unwrap();
    (root, session.id)
}

#[tokio::test]
async fn a_session_this_build_may_not_write_opens_read_only_and_keeps_its_history_readable() {
    use bcode_session_models::SessionOpenTerminalOutcome;
    let (root, session) = managed_session_recording("write_incompat").await;
    let manager = bcode_session::SessionManager::persistent(root.path()).unwrap();
    let snapshot = manager.prepare_session_open(session).await.unwrap();
    match snapshot.outcome {
        Some(SessionOpenTerminalOutcome::DegradedReadOnly {
            issue_count,
            reason,
        }) => {
            assert_eq!(issue_count, 1);
            assert!(reason.unwrap().contains("newer.write_incompat"));
        }
        other => panic!("expected a read-only open, got {other:?}"),
    }
    assert!(
        manager
            .append_event(session, SessionEventKind::SessionRenamed { name: None })
            .await
            .is_err(),
        "writes are refused"
    );
    let history = manager.session_history(session).await.unwrap();
    assert!(history.iter().any(|event| matches!(
        &event.kind,
        SessionEventKind::SessionRenamed { name: Some(name) } if name == "before"
    )));
    manager.shutdown_catalog_updates().await;
}

#[tokio::test]
async fn a_session_this_build_may_not_read_fails_to_open_with_the_features_it_needs() {
    use bcode_session_models::{SessionOpenFailureKind, SessionOpenTerminalOutcome};
    let (root, session) = managed_session_recording("read_incompat").await;
    let manager = bcode_session::SessionManager::persistent(root.path()).unwrap();
    let snapshot = manager.prepare_session_open(session).await.unwrap();
    match snapshot.outcome {
        Some(SessionOpenTerminalOutcome::Failed { kind, message, .. }) => {
            assert_eq!(kind, SessionOpenFailureKind::RequiresStorageFeatures);
            assert!(message.contains("newer.read_incompat"));
        }
        other => panic!("expected a feature failure, got {other:?}"),
    }
    manager.shutdown_catalog_updates().await;
}

/// Events as a newer feature-era writer stores them, one per line.
const NEWER_WRITER_EVENTS: &str = include_str!("fixtures/newer-feature-writer-events.jsonl");

#[test]
fn events_from_a_newer_feature_era_writer_decode_by_feature_class() {
    let decoded = NEWER_WRITER_EVENTS
        .lines()
        .map(decode_session_event)
        .collect::<Vec<_>>();
    assert_eq!(decoded.len(), 5);
    let kind = |index: usize| decoded[index].as_ref().unwrap().kind.clone();
    assert_eq!(
        kind(0),
        SessionEventKind::SessionRenamed {
            name: Some("base event".into())
        }
    );
    // A newer field of a known event is ignored; the event keeps its meaning.
    assert_eq!(
        kind(1),
        SessionEventKind::SessionRenamed {
            name: Some("with a newer field".into())
        }
    );
    // Newer kinds this build may read past are preserved, never interpreted.
    for (index, event_type) in [(2, "newer_annotation"), (3, "newer_checkpoint")] {
        assert!(
            matches!(kind(index), SessionEventKind::InertHistory { event_type: ref found, .. } if found == event_type),
            "{:?}",
            decoded[index]
        );
    }
    // Data this build cannot decode is refused.
    assert!(matches!(
        decoded[4],
        Err(PersistedSessionEventError::UnsupportedStorageFeature { .. })
    ));
}

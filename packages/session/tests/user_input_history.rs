//! Producer submissions stay out of the durable input history and `has_user_message`.
//!
//! A submission whose admission carries a turn origin (a host notification, an observer
//! follow-up, a workflow turn, a CLI producer) is not the user's input. Sessions indexed before
//! the user-input projection existed, or appended by a build that does not maintain it, keep
//! reading from the base index until a write open catches the projection up.

#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

use std::path::Path;

use bcode_session::SessionManager;
use bcode_session::db::SessionDb;
use bcode_session_models::{
    ClientId, PromptSubmission, SessionEventKind, SessionId, SessionInputHistoryEntry,
    SubmissionId, SubmissionPlacement, SubmissionTarget, TurnAdmissionMetadata, TurnId, TurnOrigin,
};
use switchy::database::DatabaseValue;
use switchy::database::query::FilterableQuery as _;
use switchy::database::schema::drop_table;

const PROJECTION: &str = "user_input_history";
const TABLE: &str = "user_input_messages";

fn produced() -> TurnAdmissionMetadata {
    TurnAdmissionMetadata {
        origin: Some(TurnOrigin {
            producer: "bcode.session_notification".to_owned(),
            correlation_id: None,
            display_label: Some("Work queue update".to_owned()),
        }),
        ..TurnAdmissionMetadata::default()
    }
}

fn message(text: &str, admission: TurnAdmissionMetadata) -> SessionEventKind {
    SessionEventKind::UserMessage {
        client_id: ClientId::new(),
        text: text.to_owned(),
        admission,
    }
}

async fn append(manager: &SessionManager, session: SessionId, kind: SessionEventKind) -> u64 {
    manager.append_event(session, kind).await.unwrap().sequence
}

/// Accept a follow-up submission after the event at `previous`.
async fn accept(
    manager: &SessionManager,
    session: SessionId,
    previous: u64,
    text: &str,
    admission: TurnAdmissionMetadata,
) -> u64 {
    let next = previous + 1;
    let turn_id = TurnId::from_accepted_event(session, next);
    append(
        manager,
        session,
        SessionEventKind::SubmissionAccepted {
            submission: PromptSubmission {
                id: SubmissionId::for_queued_turn(&turn_id),
                client_id: ClientId::new(),
                text: text.to_owned(),
                admission,
                requested_placement: SubmissionPlacement::FollowUp,
                target: SubmissionTarget::OwnTurn { turn_id },
                execution_descriptor: None,
                redirected_from: None,
                steering_refusal: None,
                work: None,
            },
        },
    )
    .await
}

async fn close(manager: SessionManager) {
    manager.shutdown_catalog_updates().await;
    drop(manager);
}

fn texts(entries: &[SessionInputHistoryEntry]) -> Vec<&str> {
    entries.iter().map(|entry| entry.text.as_str()).collect()
}

async fn open(root: &Path, session: SessionId) -> SessionDb {
    SessionDb::open_existing_turso_in_root(session, root)
        .await
        .unwrap()
}

async fn has_user_message(root: &Path, session: SessionId) -> bool {
    let db = open(root, session).await;
    db.session_state().await.unwrap().unwrap().has_user_message
}

async fn base_rows(db: &SessionDb) -> usize {
    db.database()
        .select("input_messages")
        .columns(&["event_seq"])
        .execute(db.database())
        .await
        .unwrap()
        .len()
}

/// Reproduce storage written before the user-input projection existed.
async fn remove_projection(db: &SessionDb) {
    drop_table(TABLE).execute(db.database()).await.unwrap();
    for (table, column, value) in [
        ("projection_checkpoints", "projection_name", PROJECTION),
        (
            "__bcode_session_schema_steps",
            "step_id",
            "user_input_history.table",
        ),
    ] {
        db.database()
            .delete(table)
            .where_eq(column, value)
            .execute(db.database())
            .await
            .unwrap();
    }
}

/// Open the session for writing in a new manager, as the next prompt does.
async fn write_open(root: &Path, session: SessionId) {
    let manager = SessionManager::persistent(root).unwrap();
    append(
        &manager,
        session,
        SessionEventKind::SessionRenamed { name: None },
    )
    .await;
    close(manager).await;
}

/// Re-attach in a new manager, as a reconnecting client does.
async fn reattached_history(root: &Path, session: SessionId) -> Vec<String> {
    let manager = SessionManager::persistent(root).unwrap();
    let attachment = manager
        .attach_session(session, ClientId::new())
        .await
        .unwrap();
    let history = attachment
        .input_history
        .iter()
        .map(|entry| entry.text.clone())
        .collect();
    drop(attachment);
    close(manager).await;
    history
}

#[tokio::test]
async fn producer_submissions_stay_out_of_input_history_and_has_user_message() {
    let root = tempfile::tempdir().unwrap();
    let manager = SessionManager::persistent(root.path()).unwrap();
    let session = manager
        .create_session(None, root.path().into())
        .await
        .unwrap()
        .id;
    let previous = append(&manager, session, message("Work queue update", produced())).await;
    accept(&manager, session, previous, "Child finished", produced()).await;
    assert_eq!(
        texts(&manager.session_input_history(session).await.unwrap()),
        Vec::<&str>::new()
    );
    close(manager).await;

    let db = open(root.path(), session).await;
    assert_eq!(
        texts(&db.input_history().await.unwrap()),
        Vec::<&str>::new()
    );
    assert_eq!(
        base_rows(&db).await,
        2,
        "builds that read only the base index keep it complete"
    );
    drop(db);
    assert!(!has_user_message(root.path(), session).await);
    assert_eq!(
        reattached_history(root.path(), session).await,
        Vec::<String>::new()
    );

    let manager = SessionManager::persistent(root.path()).unwrap();
    let previous = append(
        &manager,
        session,
        message("typed prompt", TurnAdmissionMetadata::default()),
    )
    .await;
    accept(
        &manager,
        session,
        previous,
        "typed follow-up",
        TurnAdmissionMetadata::default(),
    )
    .await;
    append(&manager, session, message("Job exited", produced())).await;
    close(manager).await;

    assert!(has_user_message(root.path(), session).await);
    assert_eq!(
        reattached_history(root.path(), session).await,
        ["typed prompt", "typed follow-up"]
    );
    let db = open(root.path(), session).await;
    assert_eq!(
        texts(&db.input_history_page(None, 1).await.unwrap()),
        ["typed follow-up"]
    );
    let all = db.input_history_page(None, 10).await.unwrap();
    assert_eq!(texts(&all), ["typed follow-up", "typed prompt"]);
    assert_eq!(
        texts(
            &db.input_history_page(Some(all[0].sequence), 10)
                .await
                .unwrap()
        ),
        ["typed prompt"]
    );
}

#[tokio::test]
async fn sessions_indexed_before_the_projection_hide_producer_inputs_after_their_next_load() {
    let root = tempfile::tempdir().unwrap();
    let manager = SessionManager::persistent(root.path()).unwrap();
    let session = manager
        .create_session(None, root.path().into())
        .await
        .unwrap()
        .id;
    let previous = append(
        &manager,
        session,
        message("typed prompt", TurnAdmissionMetadata::default()),
    )
    .await;
    accept(&manager, session, previous, "Work queue update", produced()).await;
    close(manager).await;

    let db = open(root.path(), session).await;
    remove_projection(&db).await;

    // Reads stay non-mutating and fall back to the base index every build maintains.
    assert_eq!(
        texts(&db.input_history().await.unwrap()),
        ["typed prompt", "Work queue update"]
    );
    assert!(!db.database().table_exists(TABLE).await.unwrap());
    drop(db);

    // Attaching only reads, so it too falls back until a write open catches the projection up
    // from canonical history.
    assert_eq!(
        reattached_history(root.path(), session).await,
        ["typed prompt", "Work queue update"]
    );
    write_open(root.path(), session).await;
    assert_eq!(
        reattached_history(root.path(), session).await,
        ["typed prompt"]
    );
    let db = open(root.path(), session).await;
    assert_eq!(
        db.database()
            .select("session_storage_features")
            .execute(db.database())
            .await
            .unwrap()
            .len(),
        0,
        "catching up records no storage feature"
    );
    assert_eq!(base_rows(&db).await, 2);
    drop(db);
    assert!(has_user_message(root.path(), session).await);
}

#[tokio::test]
async fn sessions_with_only_producer_inputs_report_no_user_message_after_upgrade() {
    let root = tempfile::tempdir().unwrap();
    let manager = SessionManager::persistent(root.path()).unwrap();
    let session = manager
        .create_session(None, root.path().into())
        .await
        .unwrap()
        .id;
    append(&manager, session, message("Work queue update", produced())).await;
    close(manager).await;

    remove_projection(&open(root.path(), session).await).await;
    // Before the upgrade only the base index is available, which counts every submission.
    assert!(has_user_message(root.path(), session).await);

    write_open(root.path(), session).await;
    assert_eq!(
        reattached_history(root.path(), session).await,
        Vec::<String>::new()
    );
    assert!(!has_user_message(root.path(), session).await);
}

#[tokio::test]
async fn inputs_an_older_build_appended_read_from_the_base_index_until_caught_up() {
    let root = tempfile::tempdir().unwrap();
    let manager = SessionManager::persistent(root.path()).unwrap();
    let session = manager
        .create_session(None, root.path().into())
        .await
        .unwrap()
        .id;
    let first = append(
        &manager,
        session,
        message("first", TurnAdmissionMetadata::default()),
    )
    .await;
    append(&manager, session, message("Work queue update", produced())).await;
    let tail = append(
        &manager,
        session,
        message("second", TurnAdmissionMetadata::default()),
    )
    .await;
    append(&manager, session, message("Job exited", produced())).await;
    let last = append(
        &manager,
        session,
        message("third", TurnAdmissionMetadata::default()),
    )
    .await;
    close(manager).await;

    // An older build appended everything after `tail` without maintaining the projection.
    let db = open(root.path(), session).await;
    db.database()
        .delete(TABLE)
        .where_gt(
            "event_seq",
            DatabaseValue::Int64(i64::try_from(tail).unwrap()),
        )
        .execute(db.database())
        .await
        .unwrap();
    db.database()
        .update("projection_checkpoints")
        .value(
            "last_event_seq",
            DatabaseValue::Int64(i64::try_from(tail).unwrap()),
        )
        .where_eq("projection_name", PROJECTION)
        .execute(db.database())
        .await
        .unwrap();

    // Classified rows come from the projection; the unclassified tail from the base index.
    assert_eq!(
        texts(&db.input_history().await.unwrap()),
        ["first", "second", "Job exited", "third"]
    );
    assert_eq!(
        texts(&db.input_history_page(None, 2).await.unwrap()),
        ["third", "Job exited"]
    );
    assert_eq!(
        texts(&db.input_history_page(Some(last), 2).await.unwrap()),
        ["Job exited", "second"]
    );
    assert_eq!(
        texts(&db.input_history_page(Some(tail), 5).await.unwrap()),
        ["first"]
    );
    assert_eq!(
        db.input_history_page(Some(first), 5).await.unwrap(),
        Vec::new()
    );
    drop(db);

    write_open(root.path(), session).await;
    assert_eq!(
        reattached_history(root.path(), session).await,
        ["first", "second", "third"]
    );
}

#[tokio::test]
async fn storage_free_sessions_leave_producer_inputs_out_of_input_history() {
    let manager = SessionManager::default();
    let session = manager
        .create_session(None, std::env::temp_dir())
        .await
        .unwrap()
        .id;
    append(
        &manager,
        session,
        message("typed prompt", TurnAdmissionMetadata::default()),
    )
    .await;
    append(&manager, session, message("Work queue update", produced())).await;
    assert_eq!(
        texts(&manager.session_input_history(session).await.unwrap()),
        ["typed prompt"]
    );
}

#[tokio::test]
async fn attaching_before_the_first_write_still_catches_the_projection_up() {
    let root = tempfile::tempdir().unwrap();
    let manager = SessionManager::persistent(root.path()).unwrap();
    let session = manager
        .create_session(None, root.path().into())
        .await
        .unwrap()
        .id;
    append(
        &manager,
        session,
        message("typed prompt", TurnAdmissionMetadata::default()),
    )
    .await;
    close(manager).await;
    remove_projection(&open(root.path(), session).await).await;

    // A reconnecting client attaches, then submits in the same manager.
    let manager = SessionManager::persistent(root.path()).unwrap();
    let attachment = manager
        .attach_session(session, ClientId::new())
        .await
        .unwrap();
    append(
        &manager,
        session,
        message("next prompt", TurnAdmissionMetadata::default()),
    )
    .await;
    drop(attachment);
    close(manager).await;

    assert_eq!(
        reattached_history(root.path(), session).await,
        ["typed prompt", "next prompt"]
    );
}

//! Durable lifecycle of queued work: skill invocations and compactions beside messages.

#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

use bcode_session::SessionManager;
use bcode_session::db::{SessionDb, SessionDbError};
use bcode_session_models::storage_features::{StorageFeatureClass, WORK_SUBMISSIONS};
use bcode_session_models::{
    ClientId, PromptSubmission, SessionEventKind, SessionId, SubmissionContextIssue, SubmissionId,
    SubmissionPlacement, SubmissionStatus, SubmissionTarget, SubmissionWork, TurnAdmissionMetadata,
    TurnId, WorkSubmissionChange, WorkSubmissionOutcome,
};
use switchy::database::DatabaseValue;
use switchy::database::query::FilterableQuery as _;

fn submission(id: &str, work: Option<SubmissionWork>) -> PromptSubmission {
    PromptSubmission {
        id: SubmissionId(id.to_owned()),
        client_id: ClientId::new(),
        text: format!("input {id}"),
        admission: TurnAdmissionMetadata::default(),
        requested_placement: SubmissionPlacement::FollowUp,
        target: SubmissionTarget::OwnTurn {
            turn_id: TurnId(format!("turn-{id}")),
        },
        execution_descriptor: None,
        redirected_from: None,
        steering_refusal: None,
        work: work.map(Box::new),
    }
}

fn skill() -> SubmissionWork {
    SubmissionWork::Skill {
        skill_id: bcode_skill_models::SkillId::new("review"),
        arguments: "all".to_owned(),
        source: None,
    }
}

fn id(name: &str) -> SubmissionId {
    SubmissionId(name.to_owned())
}

async fn pending(manager: &SessionManager, session: SessionId) -> Vec<String> {
    let mut names = Vec::new();
    let mut after = None;
    // Pages of one: the merge of messages and work must neither skip nor repeat.
    loop {
        let page = manager
            .pending_submissions(session, after, 1)
            .await
            .unwrap();
        let Some(record) = page.first() else {
            return names;
        };
        after = Some(record.receipt.accepted_event_sequence);
        names.push(record.submission.id.0.clone());
    }
}

async fn session(manager: &SessionManager, root: &std::path::Path) -> SessionId {
    manager
        .create_session(None, root.to_path_buf())
        .await
        .unwrap()
        .id
}

#[tokio::test]
async fn work_and_messages_share_one_order_and_lifecycle_in_both_stores() {
    let root = tempfile::tempdir().unwrap();
    for manager in [
        SessionManager::default(),
        SessionManager::persistent(root.path()).unwrap(),
    ] {
        let session = session(&manager, root.path()).await;
        let accepted = submission("skill", Some(skill()));
        let receipt = manager
            .accept_submission(session, accepted.clone())
            .await
            .unwrap()
            .receipt;
        for (name, work) in [
            ("message", None),
            ("compact", Some(SubmissionWork::Compaction)),
            ("last", None),
        ] {
            manager
                .accept_submission(session, submission(name, work))
                .await
                .unwrap();
        }
        // A repeated delivery is the same submission.
        let repeated = manager.accept_submission(session, accepted).await.unwrap();
        assert_eq!(repeated.receipt, receipt);
        assert_eq!(
            pending(&manager, session).await,
            ["skill", "message", "compact", "last"]
        );
        let head = manager.submission_queue_status(session).await.unwrap();
        assert_eq!(head.oldest.unwrap().submission.id, id("skill"));

        let of_turn = manager
            .pending_submissions_for_turn(session, TurnId("turn-compact".to_owned()), None, 8)
            .await
            .unwrap();
        assert_eq!(of_turn.len(), 1);
        assert_eq!(of_turn[0].submission.id, id("compact"));

        // A repeated start is no second start.
        for _ in 0..2 {
            let record = manager
                .activate_submission(session, id("skill"))
                .await
                .unwrap();
            assert!(matches!(record.status, SubmissionStatus::Activated { .. }));
        }
        let running = manager.started_work_submissions(session).await.unwrap();
        assert_eq!(running.len(), 1);
        assert_eq!(running[0].submission.id, id("skill"));
        manager
            .finish_work_submission(session, id("skill"), WorkSubmissionOutcome::Ended)
            .await
            .unwrap();
        assert_eq!(
            manager.started_work_submissions(session).await.unwrap(),
            Vec::new()
        );
        assert!(
            manager
                .finish_work_submission(session, id("skill"), WorkSubmissionOutcome::Ended)
                .await
                .is_err(),
            "work ends once"
        );

        let compact = manager
            .submission(session, id("compact"))
            .await
            .unwrap()
            .unwrap();
        for duplicate in [false, true] {
            let result = manager
                .cancel_pending_submission(
                    session,
                    id("compact"),
                    compact.receipt.accepted_event_sequence,
                    "cancel".to_owned(),
                )
                .await
                .unwrap();
            assert_eq!(result.duplicate, duplicate);
        }
        assert_eq!(pending(&manager, session).await, ["message", "last"]);

        let history = manager.session_history(session).await.unwrap();
        assert_eq!(
            history
                .iter()
                .filter(|event| matches!(&event.kind,
                    SessionEventKind::WorkSubmissionChanged { change, .. }
                        if matches!(**change, WorkSubmissionChange::Started)))
                .count(),
            1
        );
        // The work itself is no input to the model.
        assert!(
            manager
                .model_context_events(session)
                .await
                .unwrap()
                .iter()
                .all(|event| !matches!(event.kind, SessionEventKind::UserMessage { .. }))
        );
    }
}

#[tokio::test]
async fn a_plain_acceptance_never_carries_work() {
    let root = tempfile::tempdir().unwrap();
    for manager in [
        SessionManager::default(),
        SessionManager::persistent(root.path()).unwrap(),
    ] {
        let session = session(&manager, root.path()).await;
        assert!(
            manager
                .append_event(
                    session,
                    SessionEventKind::SubmissionAccepted {
                        submission: submission("skill", Some(skill())),
                    },
                )
                .await
                .is_err()
        );
    }
}

#[tokio::test]
async fn queued_work_survives_reopening_and_a_build_that_does_not_know_it() {
    // Such a build keeps the events as inert history and may go on writing the session.
    assert_eq!(WORK_SUBMISSIONS.class, StorageFeatureClass::Compat);
    let root = tempfile::tempdir().unwrap();
    let manager = SessionManager::persistent(root.path()).unwrap();
    let session = session(&manager, root.path()).await;
    manager
        .accept_submission(session, submission("skill", Some(skill())))
        .await
        .unwrap();
    let known = manager
        .observe_submission_context(session, id("skill"), SubmissionContextIssue::Unavailable)
        .await
        .unwrap()
        .receipt
        .accepted_event_sequence;
    let tail = manager.current_session_generation(session).await.unwrap();
    manager
        .accept_submission(session, submission("message", None))
        .await
        .unwrap();
    manager.shutdown_catalog_updates().await;
    drop(manager);

    let db = SessionDb::open_existing_turso_in_root(session, root.path())
        .await
        .unwrap();
    // What that build reads as prompts holds the message alone.
    let prompts = db
        .database()
        .select("submissions")
        .columns(&["submission_id"])
        .execute(db.database())
        .await
        .unwrap();
    assert_eq!(prompts.len(), 1);
    // It accepted the message without maintaining the projection of queued work.
    let updated = db
        .database()
        .update("projection_checkpoints")
        .value(
            "last_event_seq",
            DatabaseValue::Int64(i64::try_from(tail).unwrap()),
        )
        .where_eq("projection_name", "work_submissions")
        .execute(db.database())
        .await
        .unwrap();
    assert_eq!(updated.len(), 1);
    drop(db);

    let manager = SessionManager::persistent(root.path()).unwrap();
    assert_eq!(pending(&manager, session).await, ["skill", "message"]);
    let record = manager
        .activate_submission(session, id("skill"))
        .await
        .unwrap();
    assert_eq!(record.receipt.accepted_event_sequence, known);
    assert_eq!(record.submission.work.as_deref(), Some(&skill()));
    assert_eq!(pending(&manager, session).await, ["message"]);
}

async fn forget_checkpoint(db: &SessionDb) {
    let deleted = db
        .database()
        .delete("projection_checkpoints")
        .where_eq("projection_name", "work_submissions")
        .execute(db.database())
        .await
        .unwrap();
    assert_eq!(deleted.len(), 1);
}

#[tokio::test]
async fn a_lost_checkpoint_is_reported_and_a_reindex_brings_the_queue_back() {
    let root = tempfile::tempdir().unwrap();
    let manager = SessionManager::persistent(root.path()).unwrap();
    let session = session(&manager, root.path()).await;
    for (name, work) in [
        ("skill", Some(skill())),
        ("message", None),
        ("compact", Some(SubmissionWork::Compaction)),
    ] {
        manager
            .accept_submission(session, submission(name, work))
            .await
            .unwrap();
    }
    manager
        .activate_submission(session, id("skill"))
        .await
        .unwrap();
    manager.shutdown_catalog_updates().await;
    drop(manager);

    let db = SessionDb::open_existing_turso_in_root(session, root.path())
        .await
        .unwrap();
    forget_checkpoint(&db).await;
    let stale = |error: SessionDbError| {
        assert!(
            matches!(
                error,
                SessionDbError::ProjectionStale {
                    projection: "work_submissions",
                    checkpoint: None,
                    ..
                }
            ),
            "{error:?}"
        );
    };
    stale(db.pending_submissions(None, 8).await.unwrap_err());
    stale(db.submission(&id("compact")).await.unwrap_err());
    // Opening the session for writing neither hides the damage nor replays the history.
    stale(db.upgrade_storage_on_load().await.unwrap_err());
    drop(db);

    let maintenance =
        bcode_session::lease::acquire_session_maintenance_guard(root.path(), session).unwrap();
    let write = bcode_session::lease::acquire_maintenance_session_write_lock(
        &maintenance,
        root.path(),
        session,
    )
    .unwrap();
    let db = SessionDb::open_existing_turso_in_root(session, root.path())
        .await
        .unwrap();
    db.reindex_session_projections(&maintenance, &write)
        .await
        .unwrap();
    drop((db, write, maintenance));

    let manager = SessionManager::persistent(root.path()).unwrap();
    assert_eq!(pending(&manager, session).await, ["message", "compact"]);
    let running = manager.started_work_submissions(session).await.unwrap();
    assert_eq!(running.len(), 1);
    assert_eq!(running[0].submission.id, id("skill"));
    // The rebuilt projection goes on from the tail.
    manager
        .finish_work_submission(session, id("skill"), WorkSubmissionOutcome::Ended)
        .await
        .unwrap();
}

#[tokio::test]
async fn a_session_that_never_held_queued_work_is_not_read_to_learn_so() {
    let root = tempfile::tempdir().unwrap();
    let manager = SessionManager::persistent(root.path()).unwrap();
    let session = session(&manager, root.path()).await;
    manager
        .accept_submission(session, submission("message", None))
        .await
        .unwrap();
    manager.shutdown_catalog_updates().await;
    drop(manager);

    let db = SessionDb::open_existing_turso_in_root(session, root.path())
        .await
        .unwrap();
    // As a session is that no build with this projection has opened for writing.
    forget_checkpoint(&db).await;
    assert_eq!(db.pending_submissions(None, 8).await.unwrap().len(), 1);
    let projected = bcode_session::storage_upgrade::catch_up_extension_projections(
        db.database(),
        session,
        bcode_session::storage_upgrade::EXTENSION_PROJECTIONS,
        8,
    )
    .await
    .unwrap();
    assert_eq!(projected, 0);
    drop(db);

    let manager = SessionManager::persistent(root.path()).unwrap();
    manager
        .accept_submission(session, submission("skill", Some(skill())))
        .await
        .unwrap();
    assert_eq!(pending(&manager, session).await, ["message", "skill"]);
}

#[tokio::test]
async fn a_derived_session_does_not_inherit_queued_work() {
    use bcode_session_models::{
        SESSION_DERIVATION_CONTRACT_VERSION, SessionDerivationLineage,
        SessionDerivationOperationId, SessionDerivationRequest, SessionDerivationSourcePolicy,
        SessionDerivationTerminalOutcome,
    };
    let root = tempfile::tempdir().unwrap();
    let manager = SessionManager::persistent(root.path()).unwrap();
    let source = session(&manager, root.path()).await;
    manager
        .append_user_message(source, ClientId::new(), "prompt".to_owned())
        .await
        .unwrap();
    manager
        .accept_submission(source, submission("skill", Some(skill())))
        .await
        .unwrap();
    let snapshot = manager.session_derivation_snapshot(source).await.unwrap();
    let operation_id = SessionDerivationOperationId::new();
    let outcome = manager
        .derive_session(SessionDerivationRequest {
            version: SESSION_DERIVATION_CONTRACT_VERSION,
            operation_id,
            idempotency_key: format!("work-{operation_id}"),
            cutoff_sequence: snapshot.latest_sequence,
            source: snapshot,
            source_policy: SessionDerivationSourcePolicy::StablePrefix,
            destination_working_directory: None,
            destination_name: None,
            initial_draft: None,
            lineage: SessionDerivationLineage {
                producer: "bcode.test".into(),
                operation_kind: "bcode.test/work".into(),
                selected_source_sequence: None,
            },
        })
        .await
        .unwrap();
    let SessionDerivationTerminalOutcome::Succeeded {
        session: derived, ..
    } = outcome
    else {
        panic!("derivation failed: {outcome:?}");
    };
    assert_eq!(pending(&manager, derived.id).await, Vec::<String>::new());
    assert_eq!(pending(&manager, source).await, ["skill"]);
}

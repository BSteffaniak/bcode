//! Cross-process coverage for actor read-connection lifetimes.

use super::*;
use crate::SessionManager;

#[test]
#[ignore = "subprocess helper for read connection lifetime tests"]
fn read_connection_open_helper() {
    let root = std::env::var_os("BCODE_READ_CONNECTION_TEST_ROOT").expect("test root");
    let session_id = std::env::var("BCODE_READ_CONNECTION_TEST_SESSION")
        .expect("session id")
        .parse()
        .expect("valid session id");
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(crate::db_connection::without_open_retries(async {
            let db =
                SessionDb::open_existing_turso_in_root(session_id, std::path::Path::new(&root))
                    .await
                    .expect("another process must open immediately after the read reply");
            db.validate_read_readiness().await.unwrap();
        }));
}

fn assert_other_process_can_open(root: &std::path::Path, session_id: SessionId) {
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "actor::read_connection_tests::read_connection_open_helper",
            "--ignored",
            "--nocapture",
        ])
        .env("BCODE_READ_CONNECTION_TEST_ROOT", root)
        .env("BCODE_READ_CONNECTION_TEST_SESSION", session_id.to_string())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "subprocess failed: {}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[tokio::test]
async fn released_actor_reads_do_not_retain_database_locks() {
    let root = tempfile::tempdir().unwrap();
    let manager = SessionManager::persistent(root.path()).unwrap();
    let session = manager
        .create_session(None, root.path().into())
        .await
        .unwrap();
    let client = ClientId::new();
    manager
        .attach_session_recent(session.id, client, 8)
        .await
        .unwrap();
    manager.detach_session(session.id, client).await.unwrap();
    assert!(!manager.session_is_owned(session.id).await);
    assert_other_process_can_open(root.path(), session.id);

    let handle = manager.session_handle(session.id).await.unwrap();
    for _ in 0..3 {
        assert_eq!(
            manager.session_health(session.id).await,
            crate::SessionHealth::Ready
        );
        assert!(!manager.session_is_owned(session.id).await);
        assert_other_process_can_open(root.path(), session.id);
        manager
            .session_history_page(
                session.id,
                SessionHistoryQuery {
                    cursor: None,
                    limit: 8,
                    direction: SessionHistoryDirection::Backward,
                },
            )
            .await
            .unwrap();
        assert_other_process_can_open(root.path(), session.id);
    }
    // Exercise separate command families; every reply must end its unowned read lifetime.
    handle.observed_summary().await.unwrap();
    assert_other_process_can_open(root.path(), session.id);
    handle.observed_child_page(None, 8).await.unwrap();
    assert_other_process_can_open(root.path(), session.id);
    handle.composer_draft().await.unwrap();
    assert_other_process_can_open(root.path(), session.id);
    handle.input_history_page(None, 8).await.unwrap();
    assert_other_process_can_open(root.path(), session.id);
    handle.current_context_occupancy().await.unwrap();
    assert_other_process_can_open(root.path(), session.id);
    handle.submission_queue_status().await.unwrap();
    assert_other_process_can_open(root.path(), session.id);
    handle.active_runtime_work().await.unwrap();
    assert_other_process_can_open(root.path(), session.id);
    handle.active_tool_runs().await.unwrap();
    assert_other_process_can_open(root.path(), session.id);
    handle.milestone_evaluation_checkpoint().await.unwrap();
    assert_other_process_can_open(root.path(), session.id);
    handle
        .durable_interaction_source("missing".into(), "missing".into())
        .await
        .unwrap_err();
    assert_other_process_can_open(root.path(), session.id);
    assert!(!manager.session_is_owned(session.id).await);
    manager.shutdown_catalog_updates().await;
    handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn summary_actor_and_abandoned_read_reply_do_not_pin_database() {
    let root = tempfile::tempdir().unwrap();
    let original = SessionManager::persistent(root.path()).unwrap();
    let session = original
        .create_session(None, root.path().into())
        .await
        .unwrap();
    original
        .release_idle_session_resources(session.id)
        .await
        .unwrap();
    original.shutdown_catalog_updates().await;
    original
        .session_handle(session.id)
        .await
        .unwrap()
        .shutdown()
        .await
        .unwrap();

    let manager = SessionManager::persistent(root.path()).unwrap();
    let handle = manager.session_handle(session.id).await.unwrap();
    assert!(!handle.snapshot().owned);
    handle.events_range(0, 0, 1).await.unwrap();
    assert_other_process_can_open(root.path(), session.id);
    let (reply, receiver) = oneshot::channel();
    drop(receiver);
    handle
        .commands
        .send(SessionCommand::Health {
            root: root.path().into(),
            reply,
        })
        .await
        .unwrap();
    // Mailbox barrier: even when delivery is abandoned, the completed read releases its handle.
    handle.summary().await.unwrap();
    assert_other_process_can_open(root.path(), session.id);
    manager
        .attach_session_recent(session.id, ClientId::new(), 8)
        .await
        .unwrap();
    assert!(manager.session_is_owned(session.id).await);
    handle.shutdown().await.unwrap();
    manager.shutdown_catalog_updates().await;
}

#[tokio::test]
async fn unowned_actor_reads_preserve_pending_wal_bytes() {
    let root = tempfile::tempdir().unwrap();
    let manager = SessionManager::persistent(root.path()).unwrap();
    let session = manager
        .create_session(None, root.path().into())
        .await
        .unwrap();
    let handle = manager.session_handle(session.id).await.unwrap();
    let mut event = handle.events_range(0, 0, 1).await.unwrap().remove(0);
    manager
        .release_idle_session_resources(session.id)
        .await
        .unwrap();
    manager.shutdown_catalog_updates().await;

    // Leave committed data in the WAL. Checkpointing close would change these bytes.
    let db = SessionDb::open_existing_turso_in_root(session.id, root.path())
        .await
        .unwrap();
    event.sequence = 1;
    event.kind = SessionEventKind::SystemMessage {
        text: "pending WAL".into(),
    };
    db.append_event(&event).await.unwrap();
    drop(db);
    let files = || {
        let path = crate::db::session_db_path(root.path(), session.id);
        let mut files: Vec<_> = std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(Result::unwrap)
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("session.db")
            })
            .map(|entry| (entry.file_name(), std::fs::read(entry.path()).unwrap()))
            .collect();
        files.sort_by(|a, b| a.0.cmp(&b.0));
        files
    };
    let before = files();
    assert!(
        before
            .iter()
            .any(|(name, bytes)| name == "session.db-wal" && !bytes.is_empty())
    );
    assert_eq!(
        manager.session_health(session.id).await,
        crate::SessionHealth::Ready
    );
    assert_eq!(handle.events_range(1, 1, 1).await.unwrap(), vec![event]);
    assert_eq!(
        files(),
        before,
        "scoped reads must not checkpoint or change sidecars"
    );
    assert_other_process_can_open(root.path(), session.id);
    handle.shutdown().await.unwrap();
}

fn assert_unleased_and_unlocked(root: &std::path::Path, session_id: SessionId, context: &str) {
    assert_eq!(
        crate::lease::active_session_owners(root, session_id).unwrap(),
        Vec::new(),
        "{context}"
    );
    assert_other_process_can_open(root, session_id);
}

async fn seed_session_with_submission(
    root: &std::path::Path,
    turn_id: bcode_session_models::TurnId,
    submission_id: bcode_session_models::SubmissionId,
) -> SessionId {
    let writer = SessionManager::persistent(root).unwrap();
    let session = writer.create_session(None, root.into()).await.unwrap();
    writer
        .accept_submission(
            session.id,
            bcode_session_models::PromptSubmission {
                id: submission_id,
                client_id: ClientId::new(),
                text: "queued input".into(),
                requested_placement: bcode_session_models::SubmissionPlacement::FollowUp,
                target: bcode_session_models::SubmissionTarget::OwnTurn { turn_id },
                admission: bcode_session_models::TurnAdmissionMetadata::default(),
                execution_descriptor: None,
                redirected_from: None,
                steering_refusal: None,
                work: None,
            },
        )
        .await
        .unwrap();
    writer.shutdown_catalog_updates().await;
    writer
        .session_handle(session.id)
        .await
        .unwrap()
        .shutdown()
        .await
        .unwrap();
    session.id
}

#[tokio::test]
async fn unloaded_submission_and_receipt_reads_do_not_acquire_lease_or_retain_db_locks() {
    let root = tempfile::tempdir().unwrap();
    let turn_id = bcode_session_models::TurnId("turn-non-owning".into());
    let submission_id = bcode_session_models::SubmissionId("sub-non-owning".into());
    let session_id =
        seed_session_with_submission(root.path(), turn_id.clone(), submission_id.clone()).await;

    let reader = SessionManager::persistent_with_metrics_and_lease_owner(
        root.path(),
        bcode_metrics::MetricsRegistry::disabled(),
        crate::lease::SessionLeaseOwnerContext {
            daemon_instance_id: Some("passive-reader-daemon".into()),
            ..crate::lease::SessionLeaseOwnerContext::default()
        },
    )
    .unwrap();

    let status = reader.submission_queue_status(session_id).await.unwrap();
    assert_eq!(
        status.oldest.as_ref().map(|r| r.submission.id.clone()),
        Some(submission_id.clone())
    );
    assert!(!reader.session_is_owned(session_id).await);
    assert_unleased_and_unlocked(
        root.path(),
        session_id,
        "submission_queue_status must not acquire a session lease",
    );

    let pending = reader
        .pending_submissions(session_id, None, 16)
        .await
        .unwrap();
    assert_eq!(pending.len(), 1);
    assert_unleased_and_unlocked(
        root.path(),
        session_id,
        "pending_submissions must not acquire a session lease",
    );

    let by_turn = reader
        .pending_submissions_for_turn(session_id, turn_id, None, 16)
        .await
        .unwrap();
    assert_eq!(by_turn.len(), 1);
    assert_unleased_and_unlocked(
        root.path(),
        session_id,
        "pending_submissions_for_turn must not acquire a lease",
    );

    let exact = reader
        .submission(session_id, submission_id.clone())
        .await
        .unwrap();
    assert!(exact.is_some());
    assert_unleased_and_unlocked(
        root.path(),
        session_id,
        "submission lookup must not acquire a lease",
    );

    let retry = reader
        .check_submission_recovery_retry(
            session_id,
            submission_id,
            pending[0].receipt.accepted_event_sequence,
            "op-check-only".into(),
            None,
        )
        .await
        .unwrap();
    assert!(retry.is_none());
    assert_unleased_and_unlocked(
        root.path(),
        session_id,
        "check_submission_recovery_retry must not acquire a lease",
    );

    let receipt = reader
        .turn_receipt(session_id, "producer", "missing-key")
        .await
        .unwrap();
    assert!(receipt.is_none());
    assert_unleased_and_unlocked(
        root.path(),
        session_id,
        "non-owning reads must leave session unleased",
    );

    reader.shutdown_catalog_updates().await;
}

#[tokio::test]
async fn failed_or_noop_mutations_and_actor_shutdown_release_ownership_and_db_locks() {
    let root = tempfile::tempdir().unwrap();
    let writer = SessionManager::persistent(root.path()).unwrap();
    let session = writer
        .create_session(None, root.path().into())
        .await
        .unwrap();
    writer.shutdown_catalog_updates().await;
    writer
        .session_handle(session.id)
        .await
        .unwrap()
        .shutdown()
        .await
        .unwrap();

    let manager = SessionManager::persistent_with_metrics_and_lease_owner(
        root.path(),
        bcode_metrics::MetricsRegistry::disabled(),
        crate::lease::SessionLeaseOwnerContext {
            daemon_instance_id: Some("cold-mutation-daemon".into()),
            ..crate::lease::SessionLeaseOwnerContext::default()
        },
    )
    .unwrap();

    let changed = manager
        .change_session_working_directory(session.id, root.path().into())
        .await
        .unwrap();
    assert!(changed.is_none());
    assert!(!manager.session_is_owned(session.id).await);
    assert_unleased_and_unlocked(
        root.path(),
        session.id,
        "no-op change_session_working_directory must release ownership",
    );

    let err = manager
        .append_event_at_generation(
            session.id,
            SessionEventKind::SystemMessage {
                text: "stale".into(),
            },
            999,
        )
        .await
        .unwrap_err();
    assert!(matches!(err, SessionError::AppendGenerationChanged { .. }));
    assert!(!manager.session_is_owned(session.id).await);
    assert_unleased_and_unlocked(
        root.path(),
        session.id,
        "failed append_event_at_generation must release ownership",
    );

    let _ = manager
        .plugin_status_note_events(session.id, "plugin", "note")
        .await
        .unwrap();
    let _ = manager
        .finalized_artifact_reference(session.id, "art", "ref")
        .await
        .unwrap();
    let _ = manager.runtime_work_history(session.id, 8).await.unwrap();
    assert_unleased_and_unlocked(
        root.path(),
        session.id,
        "non-owning plugin/artifact/runtime-work reads must not acquire a lease",
    );

    let client = ClientId::new();
    manager
        .attach_session_recent(session.id, client, 8)
        .await
        .unwrap();
    assert!(manager.session_is_owned(session.id).await);
    let handle = manager.session_handle(session.id).await.unwrap();
    handle.shutdown().await.unwrap();

    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
    loop {
        if crate::lease::active_session_owners(root.path(), session.id)
            .unwrap()
            .is_empty()
        {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "shut-down actor must release its session lease"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert_other_process_can_open(root.path(), session.id);
    let takeover = crate::lease::acquire_session_lease(
        root.path(),
        session.id,
        &crate::lease::SessionLeaseOwnerContext {
            daemon_instance_id: Some("next-daemon".into()),
            ..crate::lease::SessionLeaseOwnerContext::default()
        },
    )
    .expect("next daemon must be able to acquire lease immediately after actor shutdown");
    drop(takeover);
    manager.shutdown_catalog_updates().await;
}

//! Repeated deliveries of one derivation while an earlier one still runs.

use bcode_session::{SessionError, SessionManager};
use bcode_session_models::{
    ClientId, SESSION_DERIVATION_CONTRACT_VERSION, SessionDerivationLineage,
    SessionDerivationOperationId, SessionDerivationRequest, SessionDerivationSourcePolicy,
    SessionDerivationTerminalOutcome,
};
use std::path::Path;

/// A store with one source session, and a request deriving from it.
async fn fixture(root: &Path) -> (SessionManager, SessionDerivationRequest) {
    let manager = SessionManager::persistent(root).unwrap();
    let source = manager.create_session(None, root.into()).await.unwrap();
    for index in 0..20 {
        manager
            .append_user_message(source.id, ClientId::new(), format!("prompt {index}"))
            .await
            .unwrap();
    }
    let snapshot = manager
        .session_derivation_snapshot(source.id)
        .await
        .unwrap();
    let operation_id = SessionDerivationOperationId::new();
    let request = SessionDerivationRequest {
        version: SESSION_DERIVATION_CONTRACT_VERSION,
        operation_id,
        idempotency_key: format!("retry-{operation_id}"),
        cutoff_sequence: snapshot.latest_sequence,
        source: snapshot,
        source_policy: SessionDerivationSourcePolicy::StablePrefix,
        destination_working_directory: None,
        destination_name: Some("derived".into()),
        initial_draft: None,
        lineage: SessionDerivationLineage {
            producer: "bcode.test".into(),
            operation_kind: "bcode.test/retry".into(),
            selected_source_sequence: None,
        },
    };
    (manager, request)
}

/// The derived session, after checking that it is the only one and complete.
async fn assert_one_derived_session(
    root: &Path,
    manager: &SessionManager,
    outcome: &SessionDerivationTerminalOutcome,
) {
    let SessionDerivationTerminalOutcome::Succeeded { session, .. } = outcome else {
        panic!("derivation failed: {outcome:?}");
    };
    assert_eq!(manager.list_sessions(root).await.len(), 2);
    let prompts = manager
        .session_history(session.id)
        .await
        .unwrap()
        .iter()
        .filter(|event| {
            matches!(
                event.kind,
                bcode_session_models::SessionEventKind::UserMessage { .. }
            )
        })
        .count();
    assert_eq!(prompts, 20);
}

#[tokio::test]
async fn a_retry_joins_the_running_derivation() {
    let root = tempfile::tempdir().unwrap();
    let (manager, request) = fixture(root.path()).await;
    let (first, second, third) = tokio::join!(
        manager.derive_session(request.clone()),
        manager.derive_session(request.clone()),
        manager.derive_session(request.clone()),
    );
    let first = first.unwrap();
    assert_eq!(second.unwrap(), first);
    assert_eq!(third.unwrap(), first);
    assert_one_derived_session(root.path(), &manager, &first).await;
    // A later delivery, even to a restarted daemon, still gets the same session.
    assert_eq!(
        manager.derive_session(request.clone()).await.unwrap(),
        first
    );
    drop(manager);
    let restarted = SessionManager::persistent(root.path()).unwrap();
    assert_eq!(restarted.derive_session(request).await.unwrap(), first);
    assert_one_derived_session(root.path(), &restarted, &first).await;
}

#[tokio::test]
async fn another_request_with_a_running_operations_id_is_refused_without_harm() {
    let root = tempfile::tempdir().unwrap();
    let (manager, request) = fixture(root.path()).await;
    let mut other = request.clone();
    other.destination_name = Some("other".into());
    let (first, second) = tokio::join!(
        manager.derive_session(request),
        manager.derive_session(other)
    );
    assert!(matches!(
        second,
        Err(SessionError::DerivationOperationConflict(_))
    ));
    assert_one_derived_session(root.path(), &manager, &first.unwrap()).await;
}

#[tokio::test]
async fn a_retry_restarts_a_derivation_whose_call_was_dropped() {
    let root = tempfile::tempdir().unwrap();
    let (manager, request) = fixture(root.path()).await;
    let staging = root
        .path()
        .join(".derivation-staging")
        .join(request.operation_id.to_string());
    tokio::select! {
        biased;
        outcome = manager.derive_session(request.clone()) => {
            panic!("finished before it could be dropped: {outcome:?}")
        }
        () = async {
            while !staging.exists() {
                tokio::task::yield_now().await;
            }
        } => {}
    }
    // The retry waits for nobody: no call runs the operation any more.
    let outcome = manager.derive_session(request).await.unwrap();
    assert_one_derived_session(root.path(), &manager, &outcome).await;
}

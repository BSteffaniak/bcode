//! Behavioral tests for non-owning child activity observations.

use super::*;
use bcode_session_models::{
    SessionActivityCoverage, SessionActivityQuery, SessionActivityScope, SessionActivityState,
};

#[tokio::test]
async fn nonresident_session_is_unknown_without_installing_scheduler() {
    let sessions = bcode_session::SessionManager::default();
    let summary = sessions
        .create_session(None, std::env::current_dir().unwrap())
        .await
        .unwrap();
    let state = crate::tests::test_server_state(sessions);
    let page = activity(
        &state,
        summary.id,
        SessionActivityQuery {
            scope: SessionActivityScope::Own,
            after: None,
            limit: 1,
        },
    )
    .await
    .unwrap();
    let no_scheduler = state.session_runtimes.lock().await.is_empty();
    let no_work = state
        .runtime_work
        .activity_count_for_session(summary.id, 1)
        .await
        == (0, true);
    drop(state);
    assert_eq!(page.own.states, vec![SessionActivityState::Unknown]);
    assert_eq!(page.coverage, SessionActivityCoverage::Degraded);
    assert!(no_scheduler);
    assert!(no_work);
}

#[tokio::test]
async fn observed_failure_does_not_conceal_nonresident_unknown() {
    let state = crate::tests::test_server_state(bcode_session::SessionManager::default());
    let summary = state
        .sessions
        .create_session(None, std::env::current_dir().unwrap())
        .await
        .unwrap();
    state
        .sessions
        .append_runtime_work_finished(
            summary.id,
            bcode_session_models::WorkId::new("work"),
            bcode_session_models::RuntimeWorkStatus::Failed,
            None,
            None,
        )
        .await
        .unwrap();
    let mut issues = Vec::new();
    let observed = resolved_activity(&state, &summary, None, &mut issues).await;
    let no_scheduler = state.session_runtimes.lock().await.is_empty();
    drop(state);
    assert_eq!(
        observed.states,
        vec![SessionActivityState::Failed, SessionActivityState::Unknown]
    );
    assert_ne!(issues, [] as [std::string::String; 0]);
    assert!(no_scheduler);
}

#[tokio::test]
async fn complete_empty_evidence_requires_resident_idle_scheduler() {
    let state = crate::tests::test_server_state(bcode_session::SessionManager::default());
    let summary = state
        .sessions
        .create_session(None, std::env::current_dir().unwrap())
        .await
        .unwrap();
    install_idle_scheduler(&state, summary.id).await;
    let page = activity(
        &state,
        summary.id,
        SessionActivityQuery {
            scope: SessionActivityScope::Own,
            after: None,
            limit: 1,
        },
    )
    .await
    .unwrap();
    let observed = page.own;
    let issues = page.issues;
    drop(state);
    assert_eq!(observed.states, vec![SessionActivityState::Idle]);
    assert_eq!(issues, [] as [std::string::String; 0]);
}

async fn install_idle_scheduler(state: &crate::ServerState, id: bcode_session_models::SessionId) {
    use crate::{SessionRuntimeHandle, SessionRuntimePhase};
    use std::sync::Arc;
    use tokio::sync::{Mutex, mpsc};
    let followup_commands = mpsc::channel(1).0;
    let steering_commands = mpsc::channel(1).0;
    let cancel_commands = mpsc::channel(1).0;
    state.session_runtimes.lock().await.insert(
        id,
        SessionRuntimeHandle {
            followup_commands,
            steering_commands,
            cancel_commands,
            queued_followups: Arc::new(crate::activity_changes::ActivityCounter::new(0)),
            queued_steering: Arc::new(crate::activity_changes::ActivityCounter::new(0)),
            phase: Arc::new(crate::activity_changes::ActivityMutex::new(
                SessionRuntimePhase::Idle,
            )),
            current_turn: Arc::new(Mutex::new(None)),
        },
    );
}

#[tokio::test]
async fn resident_idle_scheduler_cannot_keep_a_released_turn_running() {
    let root = tempfile::tempdir().unwrap();
    let state = crate::tests::test_server_state(
        bcode_session::SessionManager::persistent(root.path()).unwrap(),
    );
    let summary = state
        .sessions
        .create_session(None, root.path().to_path_buf())
        .await
        .unwrap();
    let id = summary.id;
    install_idle_scheduler(&state, id).await;
    let guard = state
        .sessions
        .acquire_session_ownership(id, bcode_session::SessionOwnershipKind::RuntimeWork)
        .await
        .unwrap();
    state
        .sessions
        .append_event(
            id,
            bcode_session_models::SessionEventKind::ModelTurnStarted {
                turn_id: "stale".into(),
            },
        )
        .await
        .unwrap();
    let mut issues = Vec::new();
    let active = resolved_activity(&state, &summary, None, &mut issues).await;
    assert_eq!(active.states, vec![SessionActivityState::Running]);
    drop(guard);
    wait_for_settled_ownership(&state, id).await;
    state.sessions.release_session_ownership(id).await.unwrap();
    assert!(!state.sessions.session_is_owned(id).await);
    assert_eq!(
        state
            .activity_observations
            .lock()
            .await
            .evidence(id)
            .running,
        1
    );
    // The scheduler is idle locally, but the durable turn has no finish.
    let page = activity(
        &state,
        id,
        SessionActivityQuery {
            scope: SessionActivityScope::Own,
            after: None,
            limit: 1,
        },
    )
    .await
    .unwrap();
    assert_eq!(page.own.states, [SessionActivityState::Unknown]);
    let idle = resolved_activity(&state, &summary, None, &mut issues).await;
    assert_eq!(idle.states, vec![SessionActivityState::Idle]);
    assert_eq!(idle.evidence.unwrap().running, 0);
    state.release_session_resources_if_idle(id).await;
    let compact = state.activity_observations.lock().await.evidence(id);
    assert_eq!(compact.running, 0);
    assert_eq!(compact.observed_event_sequence, Some(1));
    assert!(compact.counts_complete);
    let released = resolved_activity(&state, &summary, None, &mut issues).await;
    drop(state);
    assert_eq!(released.states, vec![SessionActivityState::Idle]);
    assert_eq!(issues, Vec::<String>::new());
}

async fn owned_terminal_fixture(
    root: &std::path::Path,
) -> (
    crate::ServerState,
    bcode_session_models::SessionId,
    bcode_session::SessionOwnershipGuard,
) {
    let sessions = bcode_session::SessionManager::persistent(root).unwrap();
    let state = crate::tests::test_server_state(sessions);
    let summary = state
        .sessions
        .create_session(None, root.to_path_buf())
        .await
        .unwrap();
    let id = summary.id;
    let ownership = state
        .sessions
        .acquire_session_ownership(id, bcode_session::SessionOwnershipKind::RuntimeWork)
        .await
        .unwrap();
    assert!(state.sessions.session_is_owned(id).await);
    install_idle_scheduler(&state, id).await;
    state
        .sessions
        .append_event(
            id,
            bcode_session_models::SessionEventKind::ModelTurnStarted {
                turn_id: "terminal-turn".into(),
            },
        )
        .await
        .unwrap();
    state
        .sessions
        .append_event(
            id,
            bcode_session_models::SessionEventKind::ModelTurnFinished {
                turn_id: "terminal-turn".into(),
                outcome: bcode_session_models::ModelTurnOutcome::Completed,
                message: None,
            },
        )
        .await
        .unwrap();
    state
        .sessions
        .append_runtime_work_finished(
            id,
            bcode_session_models::WorkId::new("terminal-work"),
            bcode_session_models::RuntimeWorkStatus::Completed,
            None,
            None,
        )
        .await
        .unwrap();
    state.session_runtimes.lock().await.remove(&id);
    (state, id, ownership)
}

async fn wait_for_settled_ownership(
    state: &crate::ServerState,
    id: bcode_session_models::SessionId,
) {
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let ownership = state.sessions.session_ownership_snapshot(id).await.unwrap();
            let work = state.runtime_work.active_for_session(id).await;
            if ownership.guards.is_empty() && work.is_empty() {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("actual runtime work and queued ownership releases must settle");
}

#[tokio::test]
async fn terminal_scheduler_removal_preserves_evidence_until_explicit_ownership_release() {
    let root = tempfile::tempdir().unwrap();
    let (state, id, ownership) = Box::pin(owned_terminal_fixture(root.path())).await;
    let query = || SessionActivityQuery {
        scope: SessionActivityScope::Own,
        after: None,
        limit: 1,
    };
    let owned = state.sessions.session_is_owned(id).await;
    let work = state.runtime_work.activity_count_for_session(id, 128).await;
    let page = activity(&state, id, query()).await.unwrap();
    assert_eq!(
        page.coverage,
        SessionActivityCoverage::Complete,
        "owned={owned} work={work:?} states={:?} evidence={:?} issue_count={}",
        page.own.states,
        page.own.evidence,
        page.issues.len()
    );
    assert!(!page.own.states.contains(&SessionActivityState::Unknown));
    let evidence = page.own.evidence.unwrap();
    assert!(evidence.counts_complete);
    assert_eq!(evidence.observed_event_sequence, Some(3));
    assert_eq!(
        (
            evidence.running,
            evidence.queued,
            evidence.permission_waits,
            evidence.input_waits
        ),
        (0, 0, 0, 0)
    );
    drop(ownership);
    wait_for_settled_ownership(&state, id).await;
    // Acknowledging guard release must not discard the server's observation evidence.
    {
        let observations = state.activity_observations.lock().await;
        assert!(observations.evidence(id).counts_complete);
        assert_eq!(observations.evidence(id).observed_event_sequence, Some(3));
        drop(observations);
    }
    let outcome = crate::explicit_session_ownership_release_outcome(&state, id)
        .await
        .unwrap();
    assert!(
        matches!(
            outcome,
            bcode_ipc::SessionOwnershipReleaseOutcome::Released
                | bcode_ipc::SessionOwnershipReleaseOutcome::AlreadyUnowned
        ),
        "explicit ownership release remained blocked: {outcome:?}"
    );
    let observations = state.activity_observations.lock().await;
    assert!(!observations.evidence(id).counts_complete);
    assert_eq!(observations.evidence(id).observed_event_sequence, None);
    assert!(!observations.states(id).1);
    drop(observations);
    drop(state);
}

#[tokio::test]
async fn terminal_evidence_does_not_release_registered_unsettled_work() {
    use crate::runtime_work::{CancellationHandle, RuntimeWorkSpec};
    use bcode_session_models::{RuntimeWorkKind, WorkId};
    let root = tempfile::tempdir().unwrap();
    let (state, id, ownership) = Box::pin(owned_terminal_fixture(root.path())).await;
    let page = activity(
        &state,
        id,
        SessionActivityQuery {
            scope: SessionActivityScope::Own,
            after: None,
            limit: 1,
        },
    )
    .await
    .unwrap();
    assert_eq!(page.coverage, SessionActivityCoverage::Complete);
    let work_id = WorkId::new("terminal-work");
    let mut spec = RuntimeWorkSpec::new(
        work_id.clone(),
        RuntimeWorkKind::Tool,
        "controlled fixture work".into(),
        CancellationHandle::Test(std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0))),
    );
    spec.ownership = Some(ownership);
    assert!(state.runtime_work.start(id, spec).await.1);
    let (complete, pending) = tokio::sync::oneshot::channel::<()>();
    let task = tokio::spawn(async move {
        pending.await.expect("fixture work completion signal");
    });
    let outcome = crate::explicit_session_ownership_release_outcome(&state, id)
        .await
        .unwrap();
    let bcode_ipc::SessionOwnershipReleaseOutcome::Blocked { blockers } = outcome else {
        panic!("terminal history must not release physically pending work: {outcome:?}");
    };
    assert!(blockers.contains(&bcode_ipc::SessionOwnershipBlocker::RuntimeWork));
    assert_eq!(state.runtime_work.active_for_session(id).await.len(), 1);
    assert!(!task.is_finished());
    assert!(
        state
            .activity_observations
            .lock()
            .await
            .evidence(id)
            .counts_complete
    );
    complete.send(()).unwrap();
    task.await.expect("actual fixture work settled");
    // Retirement is justified by the joined task, not by its earlier terminal history.
    assert!(state.runtime_work.finish(id, &work_id).await);
    wait_for_settled_ownership(&state, id).await;
    assert!(
        state
            .activity_observations
            .lock()
            .await
            .evidence(id)
            .counts_complete
    );
    let outcome = crate::explicit_session_ownership_release_outcome(&state, id)
        .await
        .unwrap();
    assert!(matches!(
        outcome,
        bcode_ipc::SessionOwnershipReleaseOutcome::Released
            | bcode_ipc::SessionOwnershipReleaseOutcome::AlreadyUnowned
    ));
    assert!(
        !state
            .activity_observations
            .lock()
            .await
            .evidence(id)
            .counts_complete
    );
}

#[tokio::test]
async fn invalid_budget_does_not_install_runtime() {
    let state = crate::tests::test_server_state(bcode_session::SessionManager::default());
    for limit in [0, 129] {
        assert!(
            activity(
                &state,
                bcode_session_models::SessionId::new(),
                SessionActivityQuery {
                    scope: SessionActivityScope::DirectChildren,
                    after: None,
                    limit,
                }
            )
            .await
            .is_err()
        );
    }
    assert!(state.session_runtimes.lock().await.is_empty());
}

#[tokio::test]
async fn completed_children_stay_settled_after_lease_release_and_server_restart() {
    use bcode_session_models::{ModelTurnOutcome, SessionChildCreateRequest, SessionId};

    let root = tempfile::tempdir().unwrap();
    let open_server = || {
        crate::tests::test_server_state(
            bcode_session::SessionManager::persistent(root.path()).unwrap(),
        )
    };
    let state = open_server();
    let parent = state
        .sessions
        .create_session(None, root.path().to_path_buf())
        .await
        .unwrap();
    let mut children = std::collections::BTreeSet::new();
    for index in 0..27 {
        let id = SessionId::new();
        Box::pin(
            state
                .sessions
                .create_child_session(SessionChildCreateRequest {
                    child_id: id,
                    parent_id: parent.id,
                    name: None,
                    working_directory: root.path().to_path_buf(),
                }),
        )
        .await
        .unwrap();
        let ownership = state
            .sessions
            .acquire_session_ownership(id, bcode_session::SessionOwnershipKind::RuntimeWork)
            .await
            .unwrap();
        let turn_id = format!("child-turn-{index}");
        state
            .sessions
            .append_model_turn_started(id, turn_id.clone())
            .await
            .unwrap();
        state
            .sessions
            .append_model_turn_finished(id, turn_id, ModelTurnOutcome::Completed, None)
            .await
            .unwrap();
        drop(ownership);
        assert!(children.insert(id));
    }
    for &id in children.iter().chain([&parent.id]) {
        wait_for_settled_ownership(&state, id).await;
        let outcome = Box::pin(crate::explicit_session_ownership_release_outcome(
            &state, id,
        ))
        .await
        .unwrap();
        assert!(matches!(
            outcome,
            bcode_ipc::SessionOwnershipReleaseOutcome::Released
                | bcode_ipc::SessionOwnershipReleaseOutcome::AlreadyUnowned
        ));
        assert!(!state.sessions.session_is_owned(id).await);
    }
    assert_settled_children(&state, parent.id, &children).await;
    drop(state);

    let restarted = open_server();
    assert_settled_children(&restarted, parent.id, &children).await;
}

async fn assert_settled_children(
    state: &crate::ServerState,
    parent_id: bcode_session_models::SessionId,
    children: &std::collections::BTreeSet<bcode_session_models::SessionId>,
) {
    let page = activity(
        state,
        parent_id,
        SessionActivityQuery {
            scope: SessionActivityScope::DirectChildren,
            after: None,
            limit: 128,
        },
    )
    .await
    .unwrap();
    assert_eq!(page.next_after, None);
    assert_eq!(
        page.coverage,
        SessionActivityCoverage::Complete,
        "{:?}",
        page.issues
    );
    assert_eq!(page.issues, [] as [String; 0]);
    assert_eq!(page.own.states, [SessionActivityState::Idle]);
    assert!(!page.own.evidence.unwrap().counts_complete);
    assert_eq!(page.descendants.len(), 27, "issues: {:?}", page.issues);
    let mut remaining = children.clone();
    for child in page.descendants {
        assert!(remaining.remove(&child.session_id));
        assert_eq!(child.parent_id, Some(parent_id));
        assert!(!child.evidence.as_ref().unwrap().counts_complete);
        assert_eq!(child.states, [SessionActivityState::Settled], "{child:?}");
    }
    assert!(remaining.is_empty());
    assert!(state.session_runtimes.lock().await.is_empty());
    for &id in children.iter().chain([&parent_id]) {
        assert!(!state.sessions.session_is_owned(id).await);
        assert_eq!(
            state.runtime_work.active_for_session(id).await,
            [] as [bcode_session_models::RuntimeWorkSnapshot; 0]
        );
    }
}

#[tokio::test]
async fn staged_child_prefix_supports_owned_running_then_idle_without_a_scheduler() {
    use bcode_session_models::{
        ModelTurnOutcome, SessionChildCreateRequest, SessionEventKind, SessionId,
    };
    let root = tempfile::tempdir().unwrap();
    let sessions = bcode_session::SessionManager::persistent(root.path()).unwrap();
    let state = crate::tests::test_server_state(sessions);
    let parent = state
        .sessions
        .create_session(None, root.path().to_path_buf())
        .await
        .unwrap();
    let id = SessionId::new();
    let child = Box::pin(
        state
            .sessions
            .create_child_session(SessionChildCreateRequest {
                child_id: id,
                parent_id: parent.id,
                name: None,
                working_directory: root.path().to_path_buf(),
            }),
    )
    .await
    .unwrap();
    let ownership = state
        .sessions
        .acquire_session_ownership(id, bcode_session::SessionOwnershipKind::RuntimeWork)
        .await
        .unwrap();
    state
        .sessions
        .append_event(
            id,
            SessionEventKind::ModelTurnStarted {
                turn_id: "active".into(),
            },
        )
        .await
        .unwrap();
    let mut issues = Vec::new();
    let running = resolved_activity(&state, &child, None, &mut issues).await;
    assert_eq!(running.states, vec![SessionActivityState::Running]);
    let evidence = running.evidence.unwrap();
    assert_eq!(evidence.running, 1);
    assert!(evidence.counts_complete);
    state
        .sessions
        .append_event(
            id,
            SessionEventKind::ModelTurnFinished {
                turn_id: "active".into(),
                outcome: ModelTurnOutcome::Completed,
                message: None,
            },
        )
        .await
        .unwrap();
    let idle = resolved_activity(&state, &child, None, &mut issues).await;
    assert_eq!(idle.states, vec![SessionActivityState::Idle]);
    assert_eq!(issues, Vec::<String>::new());
    assert!(state.session_runtimes.lock().await.is_empty());
    drop(ownership);
    drop(state);
}

/// The lifecycle stream of a session can have a gap: its harness was opened outside of the
/// stream, or this daemon took the session over later. What waits for the user is still known.
#[tokio::test]
async fn a_pending_request_shows_without_a_complete_lifecycle_stream() {
    use bcode_session_models::{ToolExchangeRequest, ToolExchangeResponsePolicy};
    let state = std::sync::Arc::new(crate::tests::test_server_state(
        bcode_session::SessionManager::default(),
    ));
    let session = state
        .sessions
        .create_session(None, std::env::current_dir().unwrap())
        .await
        .unwrap()
        .id;
    state.activity_observations.lock().await.drain(1024);
    state.activity_observations.lock().await.release(session);
    let states = async || {
        activities_by_id(&state, &[(session, None)], false, &mut Vec::new())
            .await
            .remove(0)
    };
    assert_eq!(states().await.states, [SessionActivityState::Unknown]);

    let call = bcode_model::ToolCall {
        id: "call".into(),
        name: "worktree_create".into(),
        arguments: serde_json::json!({}),
    };
    // A task of its own: it holds the registry's lock while it stores the request.
    let asking = tokio::spawn({
        let state = std::sync::Arc::clone(&state);
        async move {
            crate::request_tool_permission(
                &state,
                session,
                &call,
                "worktree_create",
                "bcode.worktree",
                &crate::TurnCancelState::default(),
                crate::PermissionPolicyContext::default(),
            )
            .await
        }
    });
    let permission = loop {
        assert!(!asking.is_finished(), "nobody answered yet");
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        if let Some(pending) = crate::interaction_operations::list_permissions(&state)
            .await
            .pop()
        {
            break pending;
        }
    };
    let waiting = states().await;
    assert_eq!(waiting.states, [SessionActivityState::PermissionWait]);
    assert_eq!(waiting.evidence.unwrap().permission_waits, 1);
    assert!(
        crate::interaction_operations::resolve_permission(
            &state,
            &permission.permission_id,
            true,
            false,
        )
        .await
    );
    assert!(asking.await.unwrap());
    assert_eq!(states().await.states, [SessionActivityState::Unknown]);

    crate::interaction_operations::register_pending_tool_exchange(
        &state,
        session,
        &ToolExchangeRequest {
            invocation_id: "call".into(),
            exchange_id: "question".into(),
            producer_id: "test".into(),
            schema: "test.request".into(),
            schema_version: 1,
            payload: serde_json::Value::Null,
            response_policy: ToolExchangeResponsePolicy::Required,
        },
    )
    .await
    .unwrap();
    assert_eq!(states().await.states, [SessionActivityState::InputWait]);
    drop(state);
}

//! Behavior of bounded non-owning hosted activity watches.
use super::*;
use bcode_session_models::{
    RuntimeWorkKind, RuntimeWorkStatus, SessionActivityQuery, SessionActivityScope,
    SessionActivityState as State, SessionActivityTarget, WorkId,
};
use std::sync::atomic::Ordering;
use tokio::time::{Duration, timeout};

async fn fixture() -> (Arc<ServerState>, SessionId, ClientId) {
    let state = Arc::new(crate::tests::test_server_state(
        bcode_session::SessionManager::default(),
    ));
    let summary = state
        .sessions
        .create_session(None, std::env::current_dir().unwrap())
        .await
        .unwrap();
    (state, summary.id, ClientId::new())
}
fn scope(id: SessionId) -> Scope {
    Scope {
        activity: vec![SessionActivityTarget {
            session_id: id,
            query: SessionActivityQuery {
                scope: SessionActivityScope::Own,
                after: None,
                limit: 1,
            },
        }],
        children: vec![],
        glance: Vec::new(),
    }
}
async fn pull(state: &ServerState, owner: ClientId, handle: Handle) -> Delivery {
    timeout(
        Duration::from_secs(2),
        state.activity_watches.pull(owner, handle),
    )
    .await
    .unwrap()
    .unwrap()
}
async fn settle(state: &ServerState, count: usize) {
    timeout(Duration::from_secs(2), async {
        while state.activity_watches.computations.load(Ordering::Relaxed) < count {
            tokio::task::yield_now().await;
        }
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
}
fn start_work(
    state: &ServerState,
    id: SessionId,
) -> impl std::future::Future<Output = (bool, bool)> + '_ {
    state.runtime_work.start(
        id,
        crate::runtime_work::RuntimeWorkSpec::new(
            WorkId::new("watch-work"),
            RuntimeWorkKind::Tool,
            "watch work".into(),
            crate::runtime_work::CancellationHandle::Test(Arc::new(
                std::sync::atomic::AtomicUsize::new(0),
            )),
        ),
    )
}

#[tokio::test]
async fn fifty_distinct_client_scopes_are_admitted_and_idle() {
    let (state, _, _) = fixture().await;
    let mut watches = Vec::new();
    for _ in 0..50 {
        let owner = ClientId::new();
        let handle = state
            .activity_watches
            .open(&state, owner, scope(SessionId::new()))
            .unwrap();
        watches.push((owner, handle));
    }
    for &(owner, handle) in &watches {
        assert_eq!(pull(&state, owner, handle).await.update, Update::Initial);
    }
    let initial = state.activity_watches.computations.load(Ordering::Relaxed);
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert_eq!(
        state.activity_watches.computations.load(Ordering::Relaxed),
        initial
    );
    for (owner, handle) in watches {
        assert!(state.activity_watches.close(owner, handle));
    }
}

#[tokio::test]
async fn subscribe_before_initial_read_captures_racing_durable_mutation() {
    let (state, id, owner) = fixture().await;
    let handle = state
        .activity_watches
        .open(&state, owner, scope(id))
        .unwrap();
    state
        .sessions
        .append_runtime_work_finished(
            id,
            WorkId::new("failed"),
            RuntimeWorkStatus::Failed,
            None,
            None,
        )
        .await
        .unwrap();
    let mut delivery = pull(&state, owner, handle).await;
    if !delivery.snapshot.activity[0]
        .as_ref()
        .unwrap()
        .own
        .states
        .contains(&State::Failed)
    {
        delivery = pull(&state, owner, handle).await;
    }
    assert!(
        delivery.snapshot.activity[0]
            .as_ref()
            .unwrap()
            .own
            .states
            .contains(&State::Failed)
    );
    assert!(
        delivery.snapshot.activity[0]
            .as_ref()
            .unwrap()
            .own
            .states
            .contains(&State::Unknown)
    );
    assert!(state.session_runtimes.lock().await.is_empty());
}

#[tokio::test]
async fn fifty_subscribers_share_initial_projection_and_do_zero_idle_recompute() {
    let (state, id, owner) = fixture().await;
    let handles: Vec<_> = (0..50)
        .map(|_| {
            state
                .activity_watches
                .open(&state, owner, scope(id))
                .unwrap()
        })
        .collect();
    for handle in &handles {
        let initial = pull(&state, owner, *handle).await;
        assert_eq!(initial.sequence, 0);
        assert_eq!(initial.update, Update::Initial);
    }
    settle(&state, 1).await;
    let count = state.activity_watches.computations.load(Ordering::Relaxed);
    for _ in 0..50 {
        tokio::task::yield_now().await;
    }
    assert_eq!(
        state.activity_watches.computations.load(Ordering::Relaxed),
        count
    );
    assert_eq!(state.activity_watches.inner.lock().unwrap().groups.len(), 1);
    // A wake without semantic change (including observed_at) cannot deliver an update.
    state.activity_changes.notify();
    settle(&state, count + 1).await;
    let registry = state.activity_watches.inner.lock().unwrap();
    for entry in registry.entries.values() {
        assert_eq!(
            entry
                .group
                .receiver
                .borrow()
                .as_ref()
                .unwrap()
                .as_ref()
                .unwrap()
                .revision,
            entry.last_revision.unwrap()
        );
    }
    drop(registry);
    state.activity_watches.remove_client(owner);
    assert!(
        state
            .activity_watches
            .inner
            .lock()
            .unwrap()
            .entries
            .is_empty()
    );
}

#[tokio::test]
async fn slow_consumer_gets_explicit_reset_and_full_bounded_replacement() {
    let (state, id, owner) = fixture().await;
    let fast = state
        .activity_watches
        .open(&state, owner, scope(id))
        .unwrap();
    let slow = state
        .activity_watches
        .open(&state, owner, scope(id))
        .unwrap();
    pull(&state, owner, fast).await;
    pull(&state, owner, slow).await;
    start_work(&state, id).await;
    let running = pull(&state, owner, fast).await;
    assert!(
        running.snapshot.activity[0]
            .as_ref()
            .unwrap()
            .own
            .states
            .contains(&State::Running)
    );
    state
        .runtime_work
        .finish(id, &WorkId::new("watch-work"))
        .await;
    pull(&state, owner, fast).await;
    let reset = pull(&state, owner, slow).await;
    assert_eq!(reset.update, Update::Reset);
    assert_eq!(reset.sequence, 1);
    assert!(
        !reset.snapshot.activity[0]
            .as_ref()
            .unwrap()
            .own
            .states
            .contains(&State::Running)
    );
    assert_eq!(reset.snapshot.activity.len(), 1);
}

#[tokio::test]
async fn bounded_scope_admission_and_close_drop_disconnect_release_only_observation() {
    let (state, id, owner) = fixture().await;
    let mut invalid = scope(id);
    invalid.activity[0].query.limit = usize::MAX;
    assert!(state.activity_watches.open(&state, owner, invalid).is_err());
    let mut invalid = scope(id);
    invalid.children = vec![
        bcode_session_models::SessionChildQuery {
            parent_id: id,
            after: None,
            limit: 128
        };
        5
    ];
    assert!(state.activity_watches.open(&state, owner, invalid).is_err());
    let handle = state
        .activity_watches
        .open(&state, owner, scope(id))
        .unwrap();
    pull(&state, owner, handle).await;
    assert!(!state.activity_watches.close(ClientId::new(), handle));
    let mut waiting = Box::pin(state.activity_watches.pull(owner, handle));
    tokio::select! { biased; result = &mut waiting => panic!("idle watch returned {result:?}"), () = tokio::task::yield_now() => {} }
    drop(waiting);
    assert!(
        state
            .activity_watches
            .inner
            .lock()
            .unwrap()
            .entries
            .is_empty()
    );
    let next = state
        .activity_watches
        .open(&state, owner, scope(id))
        .unwrap();
    assert_ne!(handle.epoch, next.epoch);
    start_work(&state, id).await;
    assert!(state.activity_watches.close(owner, next));
    assert_eq!(
        state.runtime_work.activity_count_for_session(id, 1).await.0,
        1
    );
    let next = state
        .activity_watches
        .open(&state, owner, scope(id))
        .unwrap();
    state.activity_watches.remove_client(owner);
    assert!(state.activity_watches.pull(owner, next).await.is_err());
    assert_eq!(
        state.runtime_work.activity_count_for_session(id, 1).await.0,
        1
    );
}

#[tokio::test]
async fn source_lag_invalidates_even_an_equal_snapshot_without_replay() {
    let (state, id, _) = fixture().await;
    let event = state
        .sessions
        .append_runtime_work_finished(
            id,
            WorkId::new("terminal"),
            RuntimeWorkStatus::Failed,
            None,
            None,
        )
        .await
        .unwrap();
    let summary = state.sessions.session_summary_non_owning(id).await.unwrap();
    let (source, mutations) = tokio::sync::broadcast::channel(1);
    let (sender, mut receiver) = watch::channel(None);
    let worker = tokio::spawn(project(
        Arc::downgrade(&state),
        scope(id),
        sender,
        ActivitySources {
            mutations,
            changes: state.activity_changes.subscribe(),
            resident_changes: state.sessions.subscribe_activity_changes(),
            shutdown: state.subscribe_shutdown(),
        },
        Arc::new(std::sync::atomic::AtomicUsize::new(0)),
    ));
    receiver.changed().await.unwrap();
    let first = receiver.borrow_and_update().clone().unwrap().unwrap();
    for _ in 0..8 {
        source
            .send(bcode_session::SessionMutationCommitted {
                session_id: id,
                event: event.clone(),
                summary: summary.clone(),
            })
            .unwrap();
    }
    receiver.changed().await.unwrap();
    let next = receiver.borrow_and_update().clone().unwrap().unwrap();
    assert!(next.reset > first.reset);
    assert_eq!(next.revision, first.revision + 1);
    assert!(semantic_equal(&first.snapshot, &next.snapshot));
    worker.abort();
}

#[tokio::test]
async fn scheduler_queue_phase_and_attention_contributors_are_change_driven() {
    let (state, id, owner) = fixture().await;
    let handle = state
        .activity_watches
        .open(&state, owner, scope(id))
        .unwrap();
    pull(&state, owner, handle).await;
    let queue = Arc::new(crate::activity_changes::ActivityCounter::observed(
        0,
        state.activity_changes.clone(),
    ));
    let phase = Arc::new(crate::activity_changes::ActivityMutex::observed(
        crate::SessionRuntimePhase::Idle,
        state.activity_changes.clone(),
    ));
    state.session_runtimes.lock().await.insert(
        id,
        crate::SessionRuntimeHandle {
            followup_commands: tokio::sync::mpsc::channel(1).0,
            steering_commands: tokio::sync::mpsc::channel(1).0,
            cancel_commands: tokio::sync::mpsc::channel(1).0,
            queued_followups: queue.clone(),
            queued_steering: Arc::new(crate::activity_changes::ActivityCounter::observed(
                0,
                state.activity_changes.clone(),
            )),
            phase: phase.clone(),
            current_turn: Arc::new(tokio::sync::Mutex::new(None)),
        },
    );
    pull(&state, owner, handle).await;
    queue.fetch_add(1, Ordering::AcqRel);
    assert!(
        pull(&state, owner, handle).await.snapshot.activity[0]
            .as_ref()
            .unwrap()
            .own
            .states
            .contains(&State::Queued)
    );
    *phase.lock().await = crate::SessionRuntimePhase::ProviderActive;
    assert!(
        pull(&state, owner, handle).await.snapshot.activity[0]
            .as_ref()
            .unwrap()
            .own
            .states
            .contains(&State::Running)
    );
    assert_attention_contributors_are_change_driven(state, id, owner, handle).await;
}

async fn request_permission(state: &ServerState, id: SessionId) {
    state
        .sessions
        .append_permission_requested(
            id,
            bcode_session_models::SessionEventKind::PermissionRequested {
                permission_id: "permission".into(),
                tool_call_id: "tool".into(),
                producer_plugin_id: None,
                tool_name: "test".into(),
                arguments_json: "{}".into(),
                batch: None,
                policy_source: None,
                policy_reason: None,
                owner: None,
            },
        )
        .await
        .unwrap();
}

async fn assert_attention_contributors_are_change_driven(
    state: Arc<ServerState>,
    id: SessionId,
    owner: ClientId,
    handle: Handle,
) {
    request_permission(&state, id).await;
    let attention = pull(&state, owner, handle).await;
    assert!(
        attention.snapshot.activity[0]
            .as_ref()
            .unwrap()
            .own
            .states
            .contains(&State::PermissionWait)
    );
    state
        .sessions
        .append_permission_resolved(id, "permission".into(), false)
        .await
        .unwrap();
    let resolved = pull(&state, owner, handle).await;
    assert!(
        !resolved.snapshot.activity[0]
            .as_ref()
            .unwrap()
            .own
            .states
            .contains(&State::PermissionWait)
    );
    // Input attention is independent of permission attention and may coexist with running.
    state
        .sessions
        .append_event(
            id,
            bcode_session_models::SessionEventKind::ToolExchangeRequested {
                request: bcode_session_models::ToolExchangeRequest {
                    invocation_id: "tool".into(),
                    exchange_id: "exchange".into(),
                    producer_id: "test".into(),
                    schema: "test".into(),
                    schema_version: 1,
                    payload: serde_json::json!({}),
                    response_policy: bcode_session_models::ToolExchangeResponsePolicy::Required,
                },
            },
        )
        .await
        .unwrap();
    assert!(
        pull(&state, owner, handle).await.snapshot.activity[0]
            .as_ref()
            .unwrap()
            .own
            .states
            .contains(&State::InputWait)
    );
}

fn direct_children(parent: SessionId) -> Scope {
    let mut window = scope(parent);
    window.activity[0].query.scope = SessionActivityScope::DirectChildren;
    window.activity[0].query.limit = 64;
    window
}

async fn create_child(state: &ServerState, parent_id: SessionId, child_id: SessionId) {
    Box::pin(state.sessions.create_child_session(
        bcode_session_models::SessionChildCreateRequest {
            child_id,
            parent_id,
            name: None,
            working_directory: std::env::current_dir().unwrap(),
        },
    ))
    .await
    .unwrap();
}

#[tokio::test]
async fn one_parent_watch_pushes_ordered_prompt_and_work_changes_beyond_target_cap() {
    let (state, parent, owner) = fixture().await;
    let mut ids = Vec::new();
    for _ in 0..20 {
        let id = SessionId::new();
        create_child(&state, parent, id).await;
        ids.push(id);
    }
    ids.sort_unstable();
    let child = ids[19];
    let handle = state
        .activity_watches
        .open(&state, owner, direct_children(parent))
        .unwrap();
    for sequence in 0..=4 {
        match sequence {
            0 => (),
            1 => {
                start_work(&state, child).await;
            }
            2 => {
                request_permission(&state, child).await;
            }
            3 => {
                state
                    .sessions
                    .append_permission_resolved(child, "permission".into(), false)
                    .await
                    .unwrap();
            }
            _ => {
                state
                    .runtime_work
                    .finish(child, &WorkId::new("watch-work"))
                    .await;
            }
        }
        let delivery = pull(&state, owner, handle).await;
        assert_eq!(delivery.sequence, sequence);
        assert_eq!(
            delivery.update,
            if sequence == 0 {
                Update::Initial
            } else {
                Update::Changed
            }
        );
        let children = &delivery.snapshot.activity[0].as_ref().unwrap().descendants;
        assert_eq!(
            children
                .iter()
                .map(|row| row.session_id)
                .collect::<Vec<_>>(),
            ids
        );
        assert_eq!(
            children[19].states.contains(&State::PermissionWait),
            sequence == 2
        );
        assert_eq!(
            children[19].states.contains(&State::Running),
            (1..=3).contains(&sequence)
        );
    }
    let registry = state.activity_watches.inner.lock().unwrap();
    assert_eq!((registry.entries.len(), registry.groups.len()), (1, 1));
}

#[tokio::test]
async fn publication_wakes_missing_child_and_restart_opens_fresh_parent_epoch() {
    let root = tempfile::tempdir().unwrap();
    let restart = || {
        Arc::new(crate::tests::test_server_state(
            bcode_session::SessionManager::persistent(root.path()).unwrap(),
        ))
    };
    let state = restart();
    let owner = ClientId::new();
    let parent = state
        .sessions
        .create_session(None, root.path().to_path_buf())
        .await
        .unwrap()
        .id;
    let child = SessionId::new();
    let pending = state
        .activity_watches
        .open(&state, owner, scope(child))
        .unwrap();
    assert!(pull(&state, owner, pending).await.snapshot.activity[0].is_err());
    create_child(&state, parent, child).await;
    let published = pull(&state, owner, pending).await;
    assert_eq!(
        published.snapshot.activity[0]
            .as_ref()
            .unwrap()
            .own
            .parent_id,
        Some(parent)
    );
    state.activity_watches.close(owner, pending);
    let window = direct_children(parent);
    let before = state
        .activity_watches
        .open(&state, owner, window.clone())
        .unwrap();
    pull(&state, owner, before).await;
    state.activity_watches.close(owner, before);
    state
        .sessions
        .release_session_ownership(parent)
        .await
        .unwrap();
    state.sessions.shutdown_catalog_updates().await;
    drop(state);

    let state = restart();
    let after = state.activity_watches.open(&state, owner, window).unwrap();
    assert_ne!(before.epoch, after.epoch);
    let initial = pull(&state, owner, after).await;
    assert_eq!((initial.sequence, initial.update), (0, Update::Initial));
    let row = &initial.snapshot.activity[0].as_ref().unwrap().descendants[0];
    assert_eq!(row.session_id, child);
    assert!(!row.states.contains(&State::Running));
    start_work(&state, child).await;
    let running = pull(&state, owner, after).await;
    assert!(
        running.snapshot.activity[0].as_ref().unwrap().descendants[0]
            .states
            .contains(&State::Running)
    );
    state
        .runtime_work
        .finish(child, &WorkId::new("watch-work"))
        .await;
    let released = pull(&state, owner, after).await;
    assert!(
        !released.snapshot.activity[0].as_ref().unwrap().descendants[0]
            .states
            .contains(&State::Running)
    );
    assert!(state.session_runtimes.lock().await.is_empty());
    state.activity_watches.close(owner, after);
}

#[tokio::test]
async fn loaded_child_window_tracks_relationship_and_metadata_without_recursive_expansion() {
    let root = tempfile::tempdir().unwrap();
    let sessions = bcode_session::SessionManager::persistent(root.path()).unwrap();
    let parent = sessions
        .create_session(None, root.path().to_path_buf())
        .await
        .unwrap();
    let state = Arc::new(crate::tests::test_server_state(sessions));
    let owner = ClientId::new();
    let scope = Scope {
        activity: vec![],
        children: vec![bcode_session_models::SessionChildQuery {
            parent_id: parent.id,
            after: None,
            limit: 1,
        }],
        glance: Vec::new(),
    };
    let handle = state.activity_watches.open(&state, owner, scope).unwrap();
    assert_eq!(
        pull(&state, owner, handle).await.snapshot.children[0]
            .as_ref()
            .unwrap()
            .children,
        [] as [bcode_session_models::SessionSummary; 0]
    );
    let child = Box::pin(state.sessions.create_child_session(
        bcode_session_models::SessionChildCreateRequest {
            child_id: SessionId::new(),
            parent_id: parent.id,
            name: Some("child".into()),
            working_directory: root.path().to_path_buf(),
        },
    ))
    .await
    .unwrap();
    // Publication can expose an explicit sparse/incomplete intermediate window.
    loop {
        let update = pull(&state, owner, handle).await;
        let page = update.snapshot.children[0].as_ref().unwrap();
        assert!(page.children.len() <= 1);
        if page.children.iter().any(|summary| summary.id == child.id) {
            break;
        }
    }
    state
        .sessions
        .rename_session(child.id, Some("renamed".into()))
        .await
        .unwrap();
    loop {
        let update = pull(&state, owner, handle).await;
        let page = update.snapshot.children[0].as_ref().unwrap();
        if page
            .children
            .iter()
            .any(|summary| summary.name.as_deref() == Some("renamed"))
        {
            break;
        }
    }
    assert!(state.session_runtimes.lock().await.is_empty());
    state.activity_watches.close(owner, handle);
}

#[tokio::test]
async fn unrelated_session_mutations_do_not_recompute_an_idle_scope() {
    let (state, id, owner) = fixture().await;
    let handle = state
        .activity_watches
        .open(&state, owner, scope(id))
        .unwrap();
    pull(&state, owner, handle).await;
    let count = state.activity_watches.computations.load(Ordering::Relaxed);
    let unrelated = state
        .sessions
        .create_session(None, std::env::current_dir().unwrap())
        .await
        .unwrap();
    state
        .sessions
        .append_runtime_work_finished(
            unrelated.id,
            WorkId::new("other"),
            RuntimeWorkStatus::Failed,
            None,
            None,
        )
        .await
        .unwrap();
    for _ in 0..30 {
        tokio::task::yield_now().await;
    }
    assert_eq!(
        state.activity_watches.computations.load(Ordering::Relaxed),
        count
    );
}

#[tokio::test]
async fn client_connections_never_recompute_activity() {
    let (state, id, owner) = fixture().await;
    let handle = state
        .activity_watches
        .open(&state, owner, scope(id))
        .unwrap();
    pull(&state, owner, handle).await;
    let count = state.activity_watches.computations.load(Ordering::Relaxed);
    // Clients connecting and leaving (short-lived request sockets) change no session's
    // activity, so no watch recomputes for them.
    for _ in 0..20 {
        let client = bcode_session_models::ClientId::new();
        state.register_client(client).await;
        state.unregister_client(client).await;
    }
    for _ in 0..30 {
        tokio::task::yield_now().await;
    }
    assert_eq!(
        state.activity_watches.computations.load(Ordering::Relaxed),
        count
    );
}

#[tokio::test]
async fn evidence_release_wakes_existing_watch_and_preserves_unknown() {
    let (state, id, owner) = fixture().await;
    state
        .sessions
        .append_runtime_work_finished(
            id,
            WorkId::new("failed"),
            RuntimeWorkStatus::Failed,
            None,
            None,
        )
        .await
        .unwrap();
    let handle = state
        .activity_watches
        .open(&state, owner, scope(id))
        .unwrap();
    assert!(
        pull(&state, owner, handle).await.snapshot.activity[0]
            .as_ref()
            .unwrap()
            .own
            .states
            .contains(&State::Failed)
    );
    // Evidence release must invalidate an existing view, independently of canonical mutations.
    // A synthetic cache exercises the domain hook without opening another database.
    let mut cache = crate::session_activity::ActivityObservations::default()
        .with_changes(state.activity_changes.clone());
    let event = state
        .sessions
        .append_event(
            id,
            bcode_session_models::SessionEventKind::AssistantDelta {
                text: String::new(),
            },
        )
        .await
        .unwrap();
    let mut seeded = event.clone();
    seeded.sequence = 0;
    seeded.kind = bcode_session_models::SessionEventKind::SessionCreated {
        origin: None,
        name: None,
        working_directory: std::env::current_dir().unwrap(),
    };
    cache.observe(&seeded);
    seeded.sequence = 1;
    seeded.kind = bcode_session_models::SessionEventKind::PermissionRequested {
        permission_id: "evicted".into(),
        tool_call_id: "tool".into(),
        producer_plugin_id: None,
        tool_name: "test".into(),
        arguments_json: "{}".into(),
        batch: None,
        policy_source: None,
        policy_reason: None,
        owner: None,
    };
    cache.observe(&seeded);
    *state.activity_observations.lock().await = cache;
    state.activity_changes.for_session(id).notify();
    pull(&state, owner, handle).await;
    state.activity_observations.lock().await.release(id);
    let degraded = pull(&state, owner, handle).await;
    assert!(
        !degraded.snapshot.activity[0]
            .as_ref()
            .unwrap()
            .own
            .evidence
            .as_ref()
            .unwrap()
            .counts_complete
    );
    assert!(
        degraded.snapshot.activity[0]
            .as_ref()
            .unwrap()
            .own
            .states
            .contains(&State::Unknown)
    );
}

#[tokio::test]
async fn reply_admission_stays_bounded_until_send_owners_drop() {
    let registry = ActivityWatchRegistry::default();
    let permits: Vec<_> = (0..MAX_HANDLES)
        .map(|_| registry.reserve_reply().unwrap())
        .collect();
    assert!(registry.reserve_reply().is_err());
    drop(permits);
    assert!(registry.reserve_reply().is_ok());
}

#[tokio::test]
async fn handle_capacity_releases_immediately_on_disconnect() {
    let (state, id, owner) = fixture().await;
    for _ in 0..MAX_HANDLES {
        state
            .activity_watches
            .open(&state, owner, scope(id))
            .unwrap();
    }
    assert!(
        state
            .activity_watches
            .open(&state, owner, scope(id))
            .is_err()
    );
    state.activity_watches.remove_client(owner);
    assert!(
        state
            .activity_watches
            .open(&state, owner, scope(id))
            .is_ok()
    );
}

#[tokio::test]
async fn timestamp_and_checkpoint_only_changes_are_not_semantic_updates() {
    let (state, id, _) = fixture().await;
    let first = snapshot(&state, &scope(id)).await;
    let mut changed = first.clone();
    let page = changed.activity[0].as_mut().unwrap();
    page.observed_at_ms = page.observed_at_ms.wrapping_add(1);
    page.own.evidence.as_mut().unwrap().observed_event_sequence = Some(100);
    assert!(semantic_equal(&first, &changed));
    changed.activity[0]
        .as_mut()
        .unwrap()
        .own
        .states
        .push(State::PermissionWait);
    assert!(!semantic_equal(&first, &changed));
}

#[tokio::test]
async fn streamed_text_and_usage_do_not_reproject_selected_or_unrelated_activity() {
    let (state, id, owner) = fixture().await;
    let other = state
        .sessions
        .create_session(None, std::env::current_dir().unwrap())
        .await
        .unwrap();
    let handle = state
        .activity_watches
        .open(&state, owner, scope(id))
        .unwrap();
    pull(&state, owner, handle).await;
    let count = state.activity_watches.computations.load(Ordering::Relaxed);
    for session in [id, other.id] {
        for _ in 0..4 {
            state
                .sessions
                .append_assistant_delta(session, "streaming".into())
                .await
                .unwrap();
            state
                .sessions
                .append_event(
                    session,
                    bcode_session_models::SessionEventKind::ModelUsage {
                        turn_id: "turn".into(),
                        usage: bcode_session_models::SessionTokenUsage::default(),
                    },
                )
                .await
                .unwrap();
        }
    }
    for _ in 0..30 {
        tokio::task::yield_now().await;
    }
    assert_eq!(
        state.activity_watches.computations.load(Ordering::Relaxed),
        count
    );
}

#[tokio::test]
async fn mutable_bindings_read_queries_do_not_publish_activity_invalidations() {
    let changes = crate::activity_changes::ActivityChanges::default();
    let id = SessionId::new();
    let values = crate::activity_changes::ActivityMutex::observed(
        BTreeMap::from([(id, 1)]),
        changes.clone(),
    );
    let mut notifications = changes.subscribe();
    // Merely binding the guard mutably must not call DerefMut or publish a wake.
    let mut guard = values.lock_for(id).await;
    assert_eq!(guard.get(&id), Some(&1));
    assert_eq!(guard.values().copied().sum::<usize>(), 1);
    assert!(notifications.try_recv().is_err());
    guard.insert(id, 2);
    drop(guard);
    assert_eq!(notifications.try_recv().unwrap(), Some(id));
    let guard = values.lock().await;
    assert_eq!(guard.get(&id), Some(&2));
    drop(guard);
    assert!(notifications.try_recv().is_err());
}

#[tokio::test]
async fn glance_batch_reads_derived_state_and_isolates_missing_sessions() {
    let root = tempfile::tempdir().unwrap();
    let sessions = bcode_session::SessionManager::persistent(root.path()).unwrap();
    let parent = sessions
        .create_session(Some("parent".into()), root.path().to_path_buf())
        .await
        .unwrap();
    let state = Arc::new(crate::tests::test_server_state(sessions));
    state
        .sessions
        .append_model_changed(
            parent.id,
            "bcode.fake-provider".into(),
            "fake-model".into(),
            bcode_session_models::ModelSelectionSource::default(),
        )
        .await
        .unwrap();
    let long = "é".repeat(bcode_session_models::MAX_SESSION_GLANCE_PREVIEW_BYTES);
    state
        .sessions
        .append_assistant_message(parent.id, long)
        .await
        .unwrap();
    Box::pin(state.sessions.create_child_session(
        bcode_session_models::SessionChildCreateRequest {
            child_id: SessionId::new(),
            parent_id: parent.id,
            name: Some("child".into()),
            working_directory: root.path().to_path_buf(),
        },
    ))
    .await
    .unwrap();
    let missing = SessionId::new();
    let batch = crate::session_glance::glance_batch(&state, &[missing, parent.id]).await;
    assert_eq!(batch.entries[0].session_id, missing);
    assert_eq!(
        batch.entries[0].glance.as_ref().unwrap_err().code,
        "session_not_found"
    );
    let glance = batch.entries[1].glance.as_ref().unwrap();
    assert_eq!(glance.title.as_deref(), Some("parent"));
    let model = glance.model.as_ref().unwrap();
    assert_eq!(model.model_id, "fake-model");
    assert_eq!(
        model.provider_plugin_id.as_deref(),
        Some("bcode.fake-provider")
    );
    let preview = glance.preview.as_ref().unwrap();
    assert_eq!(
        preview.role,
        bcode_session_models::SessionGlancePreviewRole::Assistant
    );
    assert!(preview.truncated);
    assert!(preview.text.len() <= bcode_session_models::MAX_SESSION_GLANCE_PREVIEW_BYTES);
    assert!(glance.usage.is_some());
    assert_eq!(glance.children.observed, 1);
    assert!(!glance.children.more);
    assert_eq!(glance.pending_interactions, 0);
    // A glance is a non-owning read: it does not load a runtime for the session.
    let idle = state.session_runtimes.lock().await.is_empty();
    drop(state);
    assert!(idle);
}

#[tokio::test]
async fn a_glance_tells_whether_an_external_agent_goes_on_after_its_limit() {
    use bcode_harness_models as harness;
    use bcode_session_models::SessionGlanceOutcome;
    let (state, id, _owner) = fixture().await;
    let outcome = || async {
        let batch = crate::session_glance::glance_batch(&state, &[id]).await;
        let glance = batch.entries[0].glance.as_ref().unwrap();
        glance.work.outcome.clone()
    };
    let now = crate::current_unix_millis();
    let reset = now + 3_600_000;
    let limit = harness::HarnessObservation {
        observation_id: "limit".into(),
        session_id: id.to_string(),
        generation: 1,
        native_correlations: Vec::new(),
        completeness: harness::HarnessCompleteness::Complete,
        kind: harness::HarnessUsageLimit {
            resets_at_ms: Some(reset),
            window: None,
        }
        .observation(),
    };
    let sign_in = harness::HarnessAuthBinding {
        provider_id: "fake".into(),
        profile: "a".into(),
        credential_namespace: "/fake".into(),
        custody: harness::HarnessAuthCustody::NativeManaged,
    };
    assert_eq!(outcome().await, None);
    for goes_on in [true, false] {
        state.usage_limits.configure(None, goes_on, true);
        let page = std::slice::from_ref(&limit);
        (state.usage_limits).observed(id, &sign_in, page, None, now);
        let waits = SessionGlanceOutcome::UsageLimit {
            reason: None,
            until_ms: Some(reset),
            goes_on,
        };
        assert_eq!(outcome().await, Some(waits));
        // Its history told why the turn ended, which stays.
        let wait = state.usage_limits.waiting(id).unwrap();
        let reason = Some("weekly limit".to_owned());
        let before = SessionGlanceOutcome::UsageLimit {
            reason: reason.clone(),
            until_ms: None,
            goes_on: false,
        };
        assert_eq!(
            crate::session_glance::limited(Some(before), &wait, now),
            SessionGlanceOutcome::UsageLimit {
                reason,
                until_ms: Some(reset),
                goes_on,
            }
        );
        // Once the reset is over, the next try is what is still to come.
        let SessionGlanceOutcome::UsageLimit { until_ms, .. } =
            crate::session_glance::limited(None, &wait, reset)
        else {
            panic!("it waits")
        };
        assert_eq!(until_ms, wait.continues_at_ms);
        assert!(state.usage_limits.cancel(id));
        assert_eq!(outcome().await, None);
        state.usage_limits.forget(id);
    }
}

#[tokio::test]
async fn glance_watch_scope_pushes_committed_previews() {
    let (state, id, owner) = fixture().await;
    let handle = state
        .activity_watches
        .open(
            &state,
            owner,
            Scope {
                glance: vec![id],
                ..Scope::default()
            },
        )
        .unwrap();
    let initial = pull(&state, owner, handle).await;
    assert_eq!(initial.update, Update::Initial);
    assert!(
        initial.snapshot.glance[0]
            .glance
            .as_ref()
            .unwrap()
            .preview
            .is_none()
    );
    state
        .sessions
        .append_assistant_delta(id, "partial".into())
        .await
        .unwrap();
    state
        .sessions
        .append_assistant_message(id, "final answer".into())
        .await
        .unwrap();
    loop {
        let changed = pull(&state, owner, handle).await;
        assert_ne!(changed.update, Update::Initial);
        let preview = changed.snapshot.glance[0]
            .glance
            .as_ref()
            .unwrap()
            .preview
            .clone();
        // Previews read committed transcript items only, never streaming deltas.
        assert_ne!(
            preview.as_ref().map(|preview| preview.text.as_str()),
            Some("partial")
        );
        if preview.is_some_and(|preview| preview.text == "final answer") {
            break;
        }
    }
    assert!(state.activity_watches.close(owner, handle));
}

#[test]
fn glance_scopes_are_validated() {
    let id = SessionId::new();
    assert!(
        validate(&Scope {
            glance: vec![id, id],
            ..Scope::default()
        })
        .is_err()
    );
    assert!(validate(&Scope::default()).is_err());
    assert!(
        validate(&Scope {
            glance: (0..=bcode_session_models::MAX_SESSION_GLANCE_BATCH)
                .map(|_| SessionId::new())
                .collect(),
            ..Scope::default()
        })
        .is_err()
    );
    assert!(
        validate(&Scope {
            glance: vec![id],
            ..Scope::default()
        })
        .is_ok()
    );
}

#[tokio::test]
async fn subtree_probes_roll_up_direct_children_only() {
    let root = tempfile::tempdir().unwrap();
    let sessions = bcode_session::SessionManager::persistent(root.path()).unwrap();
    let parent = sessions
        .create_session(None, root.path().to_path_buf())
        .await
        .unwrap();
    let state = Arc::new(crate::tests::test_server_state(sessions));
    let child = |parent_id| {
        Box::pin(state.sessions.create_child_session(
            bcode_session_models::SessionChildCreateRequest {
                child_id: SessionId::new(),
                parent_id,
                name: None,
                working_directory: root.path().to_path_buf(),
            },
        ))
    };
    let middle = child(parent.id).await.unwrap();
    let leaf = child(middle.id).await.unwrap();
    let probe = |id| crate::session_subtree_probe::probe(&state, id, 8);
    let top = probe(parent.id).await.probe.unwrap();
    assert_eq!(top.has_descendants, Some(true));
    assert_eq!(top.rollup.observed, 1);
    assert!(!top.rollup.more);
    // The roll-up never reaches the grandchild: only the probed session's children count.
    assert_eq!(top.rollup.unknown + top.rollup.idle, 1);
    let between = probe(middle.id).await.probe.unwrap();
    assert_eq!(between.parent_id, Some(parent.id));
    assert_eq!(between.has_descendants, Some(true));
    assert_eq!(between.rollup.observed, 1);
    let bottom = probe(leaf.id).await.probe.unwrap();
    assert_eq!(bottom.rollup.observed, 0);
    assert_ne!(bottom.has_descendants, Some(true));
    let missing = probe(SessionId::new()).await;
    assert_eq!(missing.probe.unwrap_err().code, "session_not_found");
    let idle = state.session_runtimes.lock().await.is_empty();
    drop(state);
    assert!(idle);
}

#[test]
fn subtree_probe_requests_are_bounded() {
    use bcode_session_models::{
        MAX_SESSION_SUBTREE_PROBE_BATCH, MAX_SESSION_SUBTREE_PROBE_ROLLUP,
        SessionSubtreeProbeRequest as Request,
    };
    let id = SessionId::new();
    let request = |session_ids: Vec<SessionId>, rollup_limit| Request {
        session_ids,
        rollup_limit,
    };
    assert!(request(vec![id], 1).validate().is_ok());
    assert!(request(vec![], 1).validate().is_err());
    assert!(request(vec![id, id], 1).validate().is_err());
    assert!(request(vec![id], 0).validate().is_err());
    assert!(
        request(vec![id], MAX_SESSION_SUBTREE_PROBE_ROLLUP + 1)
            .validate()
            .is_err()
    );
    let many = (0..=MAX_SESSION_SUBTREE_PROBE_BATCH)
        .map(|_| SessionId::new())
        .collect();
    assert!(request(many, 1).validate().is_err());
}

#[test]
fn rollups_count_concurrent_states_per_child() {
    let mut rollup = bcode_session_models::SessionChildRollup::default();
    rollup.add(&[State::Running, State::PermissionWait]);
    rollup.add(&[State::Unknown]);
    rollup.add(&[State::Failed]);
    assert_eq!(rollup.observed, 3);
    assert_eq!(rollup.running, 1);
    assert_eq!(rollup.waiting, 1);
    assert_eq!(rollup.unknown, 1);
    assert_eq!(rollup.failed, 1);
    assert_eq!(rollup.idle, 0);
}

//! Catalog deltas delivered through the typed catalog watcher over real IPC.

use super::*;
use bcode_session_models::SessionDiscoveryScope;

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn catalog_watch_names_changed_sessions_after_the_initial_snapshot() {
    // Persistent storage maintains the native catalog source incrementally.
    let root = tempfile::tempdir().unwrap();
    let sessions = SessionManager::persistent(root.path()).unwrap();
    let watched = sessions
        .create_session(Some("watched".into()), root.path().to_path_buf())
        .await
        .unwrap();
    let state = Arc::new(crate::tests::test_server_state(sessions));
    // Materialize the native source, as daemon startup does, so mutations update it.
    state.session_catalog.refresh_native_now(&state).await;
    state.start_catalog_event_forwarder().await;
    let socket_dir = crate::tests::test_socket_dir().unwrap();
    let endpoint = bcode_ipc::IpcEndpoint::unix_socket(socket_dir.path().join("catalog.sock"));
    let listener = LocalIpcListener::bind(&endpoint).unwrap();
    let serving = Arc::clone(&state);
    let server = tokio::spawn(async move {
        while let Ok(stream) = listener.accept().await {
            let state = Arc::clone(&serving);
            tokio::spawn(async move {
                let _ = handle_client(stream, state).await;
            });
        }
    });
    let client = bcode_client::BcodeClient::new(endpoint);
    let mut catalog = client
        .watch_session_catalog_with_scope(SessionDiscoveryScope::AllWorkingDirectories)
        .await
        .unwrap();
    let mut snapshot = catalog.initial_snapshot().await.unwrap();
    assert!(
        snapshot
            .sessions
            .iter()
            .any(|session| session.id == watched.id)
    );
    // A list read while startup work still searches the disk says so. The end of the search is
    // then announced as a change that names no sessions, so wait for the complete list.
    while snapshot.catalog_status == bcode_session_models::SessionCatalogStatus::Loading {
        snapshot = catalog.next_snapshot().await.unwrap();
    }
    // Rename the way the daemon does: the session manager's rename alone does not reach the
    // catalog. Startup work (the catalog backfill) may change the catalog too, before or after
    // the snapshot, so read changes up to the rename's revision; every one names its sessions,
    // and together they name the renamed one. Revisions only grow, so this ends without a
    // deadline, however slowly a loaded machine commits the rename and delivers its events.
    crate::session_operations::rename(&state, watched.id, Some("renamed".into()))
        .await
        .unwrap();
    let renamed_at = state.session_catalog.revision();
    let mut named = std::collections::BTreeSet::new();
    let change = loop {
        let change = catalog.next_change().await.unwrap();
        let changed = change
            .changed
            .clone()
            .unwrap_or_else(|| panic!("an unattributed change: {change:?}"));
        named.extend(changed);
        if change.revision >= renamed_at {
            break change;
        }
    };
    assert!(
        named.contains(&watched.id),
        "a delta names the renamed session"
    );
    let changed = change.changed.unwrap();
    assert!(changed.len() <= bcode_session_models::MAX_SESSION_CATALOG_DELTA_IDS);
    assert!(change.revision > snapshot.catalog_revision);
    server.abort();
    state.request_shutdown();
}

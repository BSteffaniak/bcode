//! A daemon that is replaced while an application follows its sessions: the catalog watcher and
//! an observation carry on by themselves, and a session deleted meanwhile ends its observation.

mod support;

use bcode_session_bridge::BridgeClient;
use bcode_session_bridge::models::{BridgeEvent, VersionRange};
use bcode_session_bridge_server::serve;
use bcode_session_models::SessionDiscoveryScope;
use support::{WAIT, next_event, options, private_directory, serve_daemon, state_location};

#[tokio::test(flavor = "multi_thread")]
async fn a_replaced_daemon_is_followed_and_a_deleted_session_is_let_go() {
    let root = tempfile::tempdir().expect("directory");
    let workspace = root.path().display().to_string();
    let ipc = root.path().join("ipc");
    private_directory(&ipc);
    let endpoint = bcode_ipc::IpcEndpoint::unix_socket(ipc.join("bridge.sock"));
    let first = serve_daemon(root.path(), endpoint.clone(), Vec::new(), true).await;

    let (app_side, bridge_side) = tokio::io::duplex(1024 * 1024);
    let (bridge_read, bridge_write) = tokio::io::split(bridge_side);
    tokio::spawn(serve(
        bridge_read,
        bridge_write,
        first.client.clone(),
        options(VersionRange::supported()),
    ));
    let (app_read, app_write) = tokio::io::split(app_side);
    let (app, mut events) =
        BridgeClient::connect(app_read, app_write, "app", VersionRange::supported())
            .await
            .expect("bridge");

    let mut created = Vec::new();
    for name in ["kept", "deleted"] {
        let session = app
            .create_session(Some(name.into()), workspace.clone(), None, None, None)
            .await
            .expect("session");
        let observation = app.observe(&session.id, 10).await.expect("observe");
        let shown = observation.clone();
        next_event(&mut events, move |event| match event {
            BridgeEvent::Observation { observation_id, .. } if observation_id == shown => Some(()),
            _ => None,
        })
        .await;
        created.push((session.id, observation));
    }
    let [(kept, kept_observation), (deleted, deleted_observation)] = &created[..] else {
        panic!("two sessions");
    };

    let mut watcher = first
        .client
        .watch_session_catalog_with_scope(SessionDiscoveryScope::WorkingDirectory(
            root.path().to_path_buf(),
        ))
        .await
        .expect("watch");
    // Many changes, so that the replacement's revisions start far below.
    for number in 0..20 {
        app.rename(kept, &format!("kept {number}"))
            .await
            .expect("rename");
    }
    watcher.initial_snapshot().await.expect("snapshot");

    first.stop().await;
    std::fs::remove_dir_all(
        state_location(root.path())
            .sessions_root()
            .join(deleted.as_str()),
    )
    .expect("delete the session");
    let second = serve_daemon(root.path(), endpoint, Vec::new(), true).await;
    let added = second
        .client
        .create_session_in_working_directory(Some("added".into()), root.path().to_path_buf())
        .await
        .expect("session")
        .id;

    tokio::time::timeout(WAIT, async {
        loop {
            let snapshot = watcher
                .next_snapshot()
                .await
                .expect("the watcher carries on");
            if snapshot.sessions.iter().any(|session| session.id == added) {
                break;
            }
        }
    })
    .await
    .expect("the watcher shows the new session");

    let ended = next_event(&mut events, |event| match event {
        BridgeEvent::ObservationEnded { observation_id, .. } => Some(observation_id),
        _ => None,
    })
    .await;
    assert_eq!(&ended, deleted_observation);
    // The other observation goes on by itself: it shows a change made through the replacement.
    second
        .client
        .rename_session(kept.parse().expect("session id"), Some("renamed".into()))
        .await
        .expect("rename");
    next_event(&mut events, |event| match event {
        BridgeEvent::Observation {
            observation_id,
            view,
            ..
        } if &observation_id == kept_observation && view.title.as_deref() == Some("renamed") => {
            Some(())
        }
        _ => None,
    })
    .await;
    // A request on a connection to the stopped daemon ends with `bcode_unavailable`; it is not
    // repeated by itself, so the application asks again.
    let summary = async |id| loop {
        match app.summary(id).await {
            Err(error) if error.code() == Some("bcode_unavailable") => {}
            answer => break answer,
        }
    };
    let answers = async { (summary(deleted).await, summary(kept).await) };
    let (gone, served) = tokio::time::timeout(WAIT, answers).await.expect("answers");
    let gone = gone.expect_err("deleted");
    assert_eq!(gone.code(), Some("session_not_found"), "{gone:?}");
    served.expect("the other session is served");
    second.stop().await;
}

//! Multiplexed subscriptions over real IPC with the typed client.

use super::*;
use bcode_session_models::{
    SESSION_OBSERVATION_SCHEMA_VERSION, SessionActivityWatchScope, SessionObservationEvent,
    SessionObservationRequest, SessionSubscriptionBudgets as Budgets,
    SessionSubscriptionEnd as End, SessionSubscriptionPayload as Payload,
    SessionSubscriptionTarget as Target, SessionSubscriptionTier as Tier,
};
use std::time::Duration;

/// A daemon on its own runtime, so killing it ends every task and socket it owns, as a
/// process exit would.
struct Daemon {
    stop: Option<std::sync::mpsc::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Daemon {
    fn start(endpoint: &bcode_ipc::IpcEndpoint, serving: Arc<ServerState>) -> Self {
        let endpoint = endpoint.clone();
        let (stop, stopped) = std::sync::mpsc::channel::<()>();
        let (ready, listening) = std::sync::mpsc::channel();
        let thread = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .expect("daemon runtime");
            runtime.spawn(async move {
                let listener = LocalIpcListener::bind(&endpoint).expect("IPC listener");
                ready.send(()).expect("test waits for the listener");
                while let Ok(stream) = listener.accept().await {
                    let state = Arc::clone(&serving);
                    tokio::spawn(async move {
                        let _ = handle_client(stream, state).await;
                    });
                }
            });
            let _ = stopped.recv();
            runtime.shutdown_background();
        });
        listening.recv().expect("daemon listening");
        Self {
            stop: Some(stop),
            thread: Some(thread),
        }
    }

    /// Lose the daemon without an announcement, as a crash would.
    fn kill(mut self) {
        self.stop.take();
        if let Some(thread) = self.thread.take() {
            thread.join().expect("daemon thread");
        }
    }
}

fn window(session_id: SessionId, max_snapshot_bytes: usize) -> SessionObservationRequest {
    SessionObservationRequest {
        schema_version: SESSION_OBSERVATION_SCHEMA_VERSION,
        session_id,
        window: bcode_session_models::ProjectionWindowRequest {
            projection: bcode_session_models::SessionProjectionKind::Transcript,
            anchor: bcode_session_models::ProjectionWindowAnchor::Latest,
            direction: bcode_session_models::ProjectionWindowDirection::Backward,
            target: bcode_session_models::ProjectionWindowTarget::default(),
            limits: bcode_session_models::ProjectionWindowLimits {
                max_items: 32,
                max_events_scanned: 64,
                max_bytes: 32 * 1024,
            },
        },
        max_updates: 128,
        max_snapshot_bytes,
    }
}

fn glance(ids: Vec<SessionId>) -> Target {
    Target::Activity {
        scope: SessionActivityWatchScope {
            glance: ids,
            ..SessionActivityWatchScope::default()
        },
    }
}

async fn next(
    subscription: &mut bcode_client::SessionSubscription,
) -> bcode_client::SessionSubscriptionDelivery {
    tokio::time::timeout(Duration::from_secs(10), subscription.recv())
        .await
        .expect("delivery in time")
        .expect("open subscription")
}

fn server_code(error: &bcode_client::ClientError) -> &str {
    match error {
        bcode_client::ClientError::Server { code, .. } => code,
        other => panic!("expected a daemon rejection, got {other:?}"),
    }
}

async fn session(state: &ServerState, name: &str) -> SessionId {
    state
        .sessions
        .create_session(Some(name.to_owned()), std::env::current_dir().unwrap())
        .await
        .expect("session")
        .id
}

#[cfg(unix)]
#[allow(clippy::too_many_lines)] // One scenario: budgets, deliveries and release on one connection.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_connection_carries_budgeted_activity_glance_and_window_subscriptions() {
    let socket_dir = crate::tests::test_socket_dir().expect("IPC socket directory");
    let endpoint = bcode_ipc::IpcEndpoint::unix_socket(socket_dir.path().join("mux.sock"));
    let state = Arc::new(crate::tests::test_server_state(SessionManager::default()));
    let first = session(&state, "first").await;
    let second = session(&state, "second").await;
    let daemon = Daemon::start(&endpoint, Arc::clone(&state));
    let client = bcode_client::BcodeClient::new(endpoint);
    let subscriptions = client
        .open_session_subscriptions(Budgets {
            live: 0,
            windows: 1,
            activity: 2,
        })
        .await
        .expect("subscriptions");
    let capabilities = *subscriptions.capabilities();
    assert_eq!(capabilities.activity.max_subscriptions, 2);
    assert_eq!(capabilities.windows.max_subscriptions, 1);
    assert_eq!(capabilities.live.max_subscriptions, 0);

    let mut first_glance = subscriptions.subscribe(glance(vec![first])).await.unwrap();
    let delivery = next(&mut first_glance).await;
    assert_eq!(delivery.sequence, 0);
    let Payload::Activity { delivery: watch } = delivery.payload else {
        panic!("expected an activity delivery");
    };
    assert_eq!(
        watch.snapshot.glance[0]
            .glance
            .as_ref()
            .unwrap()
            .title
            .as_deref(),
        Some("first")
    );
    let second_glance = subscriptions.subscribe(glance(vec![second])).await.unwrap();
    let rejected = subscriptions
        .subscribe(glance(vec![first, second]))
        .await
        .unwrap_err();
    assert_eq!(server_code(&rejected), "session_subscription_budget");
    let rejected = subscriptions
        .subscribe(Target::Window {
            tier: Tier::Live,
            request: window(first, 64 * 1024),
        })
        .await
        .unwrap_err();
    assert_eq!(server_code(&rejected), "session_subscription_budget");
    let rejected = subscriptions
        .subscribe(Target::Window {
            tier: Tier::Window,
            request: window(first, capabilities.windows.max_snapshot_bytes + 1),
        })
        .await
        .unwrap_err();
    assert_eq!(
        server_code(&rejected),
        "session_subscription_invalid_window"
    );

    let mut transcript = subscriptions
        .subscribe(Target::Window {
            tier: Tier::Window,
            request: window(first, 64 * 1024),
        })
        .await
        .unwrap();
    let delivery = next(&mut transcript).await;
    let Payload::Window { envelope } = delivery.payload else {
        panic!("expected a window delivery");
    };
    assert!(matches!(
        envelope.event,
        SessionObservationEvent::Snapshot { initial: true, .. }
    ));

    // A committed message updates the glance and the window on the same connection.
    state
        .sessions
        .append_assistant_message(first, "done".into())
        .await
        .unwrap();
    loop {
        let delivery = next(&mut first_glance).await;
        assert!(delivery.sequence > 0);
        let Payload::Activity { delivery: watch } = delivery.payload else {
            panic!("expected an activity delivery");
        };
        let preview = watch.snapshot.glance[0]
            .glance
            .as_ref()
            .unwrap()
            .preview
            .clone();
        if preview.is_some_and(|preview| preview.text == "done") {
            break;
        }
    }
    let delivery = next(&mut transcript).await;
    assert!(matches!(delivery.payload, Payload::Window { .. }));

    // Unsubscribing frees budget for a new subscription.
    assert!(second_glance.unsubscribe().await.unwrap());
    let replacement = subscriptions.subscribe(glance(vec![second])).await.unwrap();
    drop(replacement);

    drop(first_glance);
    drop(transcript);
    drop(subscriptions);
    tokio::time::timeout(Duration::from_secs(10), async {
        while state.session_subscriptions.connection_count() > 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("closing the connection releases its subscriptions");
    daemon.kill();
    drop(state);
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lost_daemon_ends_every_subscription_and_a_replacement_serves_new_ones() {
    let socket_dir = crate::tests::test_socket_dir().expect("IPC socket directory");
    let path = socket_dir.path().join("restart.sock");
    let endpoint = bcode_ipc::IpcEndpoint::unix_socket(path.clone());
    // Each daemon owns its state, as separate processes would; sessions persist on disk.
    let root = tempfile::tempdir().unwrap();
    let (daemon, id) = {
        let state = Arc::new(crate::tests::test_server_state(
            SessionManager::persistent(root.path()).unwrap(),
        ));
        let id = state
            .sessions
            .create_session(Some("survivor".into()), root.path().to_path_buf())
            .await
            .unwrap()
            .id;
        (Daemon::start(&endpoint, state), id)
    };
    let client = bcode_client::BcodeClient::new(endpoint.clone());
    let subscriptions = client
        .open_session_subscriptions(Budgets::maximum())
        .await
        .unwrap();
    let mut watched = subscriptions.subscribe(glance(vec![id])).await.unwrap();
    next(&mut watched).await;

    daemon.kill();
    let ended = next(&mut watched).await;
    assert!(matches!(
        ended.payload,
        Payload::Ended {
            reason: End::ConnectionLost
        }
    ));
    assert!(
        tokio::time::timeout(Duration::from_secs(1), watched.recv())
            .await
            .unwrap()
            .is_none()
    );
    tokio::time::timeout(Duration::from_secs(10), subscriptions.closed())
        .await
        .unwrap();
    assert!(subscriptions.subscribe(glance(vec![id])).await.is_err());

    let _ = std::fs::remove_file(&path);
    let replacement = Daemon::start(
        &endpoint,
        Arc::new(crate::tests::test_server_state(
            SessionManager::persistent(root.path()).unwrap(),
        )),
    );
    let subscriptions = client
        .open_session_subscriptions(Budgets::maximum())
        .await
        .unwrap();
    let mut watched = subscriptions.subscribe(glance(vec![id])).await.unwrap();
    let delivery = next(&mut watched).await;
    assert_eq!(delivery.sequence, 0);
    assert!(matches!(delivery.payload, Payload::Activity { .. }));
    replacement.kill();
}

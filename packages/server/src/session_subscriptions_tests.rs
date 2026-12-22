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
            plugins: 0,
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

mod plugin_notifications {
    use super::*;
    use bcode_plugin_models::notification::{
        PluginNotificationChange, PluginNotificationSnapshot, PluginNotificationStatus,
    };
    use bcode_plugin_sdk::notifications::NotificationFeed;
    use bcode_plugin_sdk::notifications::contract::client::WatchEndpoint;
    use bcode_plugin_sdk::{NativeServiceContext, ServiceResponse};
    use bmux_plugin_sdk::typed_dispatch::TypedServiceEventSink;
    use std::sync::LazyLock;
    use std::sync::atomic::{AtomicUsize, Ordering};

    const INTERFACE: &str = "test.notifying/v1";
    const NOTIFIER: &str = "test.notifier";
    const SILENT: &str = "test.silent";

    static FEED: LazyLock<NotificationFeed> = LazyLock::new(NotificationFeed::new);
    static OPEN_WATCHES: AtomicUsize = AtomicUsize::new(0);

    /// Serves the notification watch from a shared feed.
    #[derive(Default)]
    struct Notifier;

    impl bcode_plugin_sdk::RustPlugin for Notifier {}

    impl bcode_plugin_sdk::ConcurrentRustPlugin for Notifier {
        fn invoke_service_concurrent(&self, context: NativeServiceContext) -> ServiceResponse {
            OPEN_WATCHES.fetch_add(1, Ordering::SeqCst);
            let response = serve_watch(&FEED, &context);
            OPEN_WATCHES.fetch_sub(1, Ordering::SeqCst);
            response
        }
    }

    static PASSIVE_FEED: LazyLock<NotificationFeed> = LazyLock::new(NotificationFeed::new);

    /// Serves the notification watch from its own feed, for the idle-stop scenario.
    #[derive(Default)]
    struct PassiveNotifier;

    impl bcode_plugin_sdk::RustPlugin for PassiveNotifier {}

    impl bcode_plugin_sdk::ConcurrentRustPlugin for PassiveNotifier {
        fn invoke_service_concurrent(&self, context: NativeServiceContext) -> ServiceResponse {
            serve_watch(&PASSIVE_FEED, &context)
        }
    }

    /// Declares the interface but pushes nothing.
    #[derive(Default)]
    struct Silent;

    impl bcode_plugin_sdk::RustPlugin for Silent {}

    /// Serve `context` from `feed` when it watches [`INTERFACE`].
    fn serve_watch(feed: &NotificationFeed, context: &NativeServiceContext) -> ServiceResponse {
        match bcode_plugin_sdk::decode_endpoint_request::<WatchEndpoint>(&context.request) {
            Ok(call) if call.request.interface_id == INTERFACE => {
                let (deliver, ready) = (context.events.clone(), context.events.clone());
                let failed = |details| bmux_plugin_sdk::PluginError::ServiceProtocol { details };
                feed.serve(
                    &TypedServiceEventSink::with_credit(
                        move |notification| {
                            let payload = bcode_plugin_models::notification::encode(&notification)
                                .map_err(failed)?;
                            deliver.emit_now(&payload).map_err(failed)
                        },
                        move |cx| ready.poll_ready(cx).map_err(failed),
                    ),
                    &context.cancellation,
                );
                bcode_plugin_sdk::endpoint_response::<WatchEndpoint>(&())
            }
            Ok(_) => ServiceResponse::error("unsupported_interface", "unsupported"),
            Err(response) => response,
        }
    }

    /// A manifest declaring [`INTERFACE`], and the notification contract when `notifying`.
    fn manifest(id: &str, concurrency: &str) -> &'static str {
        let notifying = if concurrency == "concurrent" {
            "[[services]]\ninterface_id = \"plugin-notification/v1\"\nname = \"Notifications\"\n\n"
        } else {
            ""
        };
        Box::leak(
            format!(
                "id = \"{id}\"\nname = \"Notification test\"\nversion = \"0.0.1\"\n\n\
                 [[services]]\ninterface_id = \"{INTERFACE}\"\nname = \"Notifying\"\n\n\
                 {notifying}\
                 [concurrency]\ntype = \"{concurrency}\"\n\n\
                 [runtime]\ntype = \"native\"\nlibrary = \"libnotification_test.dylib\"\n\
                 abi_version = 5\n"
            )
            .into_boxed_str(),
        )
    }

    fn notifier_definition() -> bcode_plugin_sdk::definition::PluginDefinition {
        bcode_plugin_sdk::definition::concurrent_plugin_definition_from_manifest::<Notifier>(
            manifest(NOTIFIER, "concurrent"),
            bcode_plugin_sdk::definition::ProductRegistrations::default(),
        )
        .expect("notifier definition")
    }

    fn silent_definition() -> bcode_plugin_sdk::definition::PluginDefinition {
        bcode_plugin_sdk::definition::rust_plugin_definition_from_manifest::<Silent>(
            manifest(SILENT, "exclusive"),
            bcode_plugin_sdk::definition::ProductRegistrations::default(),
        )
        .expect("silent definition")
    }

    fn state() -> Arc<ServerState> {
        let plugins = crate::tests::load_test_plugins(
            &bcode_plugin::PluginSelection::all_enabled(),
            &[
                bcode_plugin::StaticBundledPlugin::from_definition(
                    manifest(NOTIFIER, "concurrent"),
                    notifier_definition,
                ),
                bcode_plugin::StaticBundledPlugin::from_definition(
                    manifest(SILENT, "exclusive"),
                    silent_definition,
                ),
            ],
        )
        .expect("test plugins");
        Arc::new(crate::tests::test_server_state_with_plugins(
            SessionManager::default(),
            plugins,
        ))
    }

    /// The next snapshot satisfying `done`.
    async fn snapshot_until(
        subscription: &mut bcode_client::SessionSubscription,
        done: impl Fn(&PluginNotificationSnapshot) -> bool,
    ) -> (u64, PluginNotificationSnapshot) {
        loop {
            let delivery = next(subscription).await;
            let Payload::PluginNotifications { snapshot } = delivery.payload else {
                panic!(
                    "expected a notification snapshot, got {:?}",
                    delivery.payload
                );
            };
            if done(&snapshot) {
                return (delivery.sequence, snapshot);
            }
        }
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn providers_push_coalesced_changes_and_the_last_subscriber_stops_their_streams() {
        let socket_dir = crate::tests::test_socket_dir().expect("IPC socket directory");
        let endpoint = bcode_ipc::IpcEndpoint::unix_socket(socket_dir.path().join("notify.sock"));
        let state = state();
        let daemon = Daemon::start(&endpoint, Arc::clone(&state));
        let client = bcode_client::BcodeClient::new(endpoint);
        let subscriptions = client
            .open_session_subscriptions(Budgets {
                plugins: 1,
                ..Budgets::default()
            })
            .await
            .expect("subscriptions");
        assert_eq!(subscriptions.capabilities().plugins.max_subscriptions, 1);
        let target = Target::PluginNotifications {
            interface_id: INTERFACE.into(),
        };
        let mut watched = subscriptions.subscribe(target.clone()).await.unwrap();
        let rejected = subscriptions.subscribe(target).await.unwrap_err();
        assert_eq!(server_code(&rejected), "session_subscription_budget");

        // Both providers are listed; one streams, the exclusive one cannot.
        let (_, live) = snapshot_until(&mut watched, |snapshot| {
            snapshot.provider(NOTIFIER).map(|provider| &provider.status)
                == Some(&PluginNotificationStatus::Live)
                && snapshot.provider(SILENT).map(|provider| &provider.status)
                    == Some(&PluginNotificationStatus::Unsupported)
        })
        .await;
        assert_eq!(live.interface_id, INTERFACE);
        assert_eq!(live.providers.len(), 2);
        let applied = live.provider(NOTIFIER).unwrap();
        let applied = (applied.stream, applied.sequence);
        assert_eq!(OPEN_WATCHES.load(Ordering::SeqCst), 1);

        // A change arrives as a scoped delta relative to what this subscriber applied.
        FEED.notify(["nodes"]);
        let (_, changed) = snapshot_until(&mut watched, |snapshot| {
            snapshot
                .provider(NOTIFIER)
                .is_some_and(|provider| provider.sequence > applied.1)
        })
        .await;
        let provider = changed.provider(NOTIFIER).unwrap();
        assert_eq!(
            provider.change_since(Some(applied)),
            PluginNotificationChange::Scopes(vec!["nodes".into()])
        );

        // The last subscriber leaving cancels the provider's watch.
        assert!(watched.unsubscribe().await.unwrap());
        tokio::time::timeout(Duration::from_secs(10), async {
            while OPEN_WATCHES.load(Ordering::SeqCst) != 0
                || state.plugin_notifications.feed_count() != 0
            {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("watch cancelled");

        // A lost daemon ends the subscription; a new one starts from a fresh snapshot.
        let mut watched = subscriptions
            .subscribe(Target::PluginNotifications {
                interface_id: INTERFACE.into(),
            })
            .await
            .unwrap();
        // Deliveries are coalesced replacements, so the first one received may already be past
        // delivery zero (the reopened provider going live in between). Freshness is the
        // provider's: its stream was reopened under a new identity.
        let (_, fresh) = snapshot_until(&mut watched, |_| true).await;
        assert_eq!(fresh.providers.len(), 2);
        assert_ne!(fresh.provider(NOTIFIER).unwrap().stream, applied.0);
        // The daemon's state owns the connection's writer; a crash releases both.
        drop(state);
        daemon.kill();
        loop {
            let delivery = next(&mut watched).await;
            if let Payload::Ended { reason } = delivery.payload {
                assert_eq!(reason, End::ConnectionLost);
                break;
            }
        }
    }

    fn passive_state(root: &std::path::Path) -> Arc<ServerState> {
        const PASSIVE: &str = "test.passive";
        fn definition() -> bcode_plugin_sdk::definition::PluginDefinition {
            bcode_plugin_sdk::definition::concurrent_plugin_definition_from_manifest::<
                PassiveNotifier,
            >(
                manifest(PASSIVE, "concurrent"),
                bcode_plugin_sdk::definition::ProductRegistrations::default(),
            )
            .expect("passive definition")
        }
        let plugins = crate::tests::load_test_plugins(
            &bcode_plugin::PluginSelection::all_enabled(),
            &[bcode_plugin::StaticBundledPlugin::from_definition(
                manifest(PASSIVE, "concurrent"),
                definition,
            )],
        )
        .expect("test plugins");
        Arc::new(crate::tests::test_server_state_with_plugins(
            SessionManager::persistent(root).expect("sessions"),
            plugins,
        ))
    }

    /// Atlas's subscriptions on one connection: a condensed window, an activity glance and the
    /// plugin notification feed. Each yields its first delivery.
    async fn atlas_subscriptions(
        client: &bcode_client::BcodeClient,
        id: SessionId,
    ) -> (
        bcode_client::SessionSubscriptions,
        Vec<bcode_client::SessionSubscription>,
    ) {
        let subscriptions = client
            .open_session_subscriptions(Budgets {
                live: 0,
                windows: 1,
                activity: 1,
                plugins: 1,
            })
            .await
            .expect("subscriptions");
        let mut window = subscriptions
            .subscribe(Target::Window {
                tier: Tier::Window,
                request: window(id, 32 * 1024),
            })
            .await
            .expect("window");
        assert!(matches!(
            next(&mut window).await.payload,
            Payload::Window { .. }
        ));
        let mut activity = subscriptions
            .subscribe(glance(vec![id]))
            .await
            .expect("glance");
        assert!(matches!(
            next(&mut activity).await.payload,
            Payload::Activity { .. }
        ));
        let mut plugins = subscriptions
            .subscribe(Target::PluginNotifications {
                interface_id: INTERFACE.into(),
            })
            .await
            .expect("plugin notifications");
        snapshot_until(&mut plugins, |snapshot| {
            snapshot
                .providers
                .iter()
                .any(|provider| provider.status == PluginNotificationStatus::Live)
        })
        .await;
        (subscriptions, vec![window, activity, plugins])
    }

    /// Passive subscriptions are not work: a daemon serving Atlas's window, activity and plugin
    /// notification subscriptions still stops when idle, tells the client (which goes dormant
    /// instead of reconnecting), and the subscriptions are restored once a daemon is back.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn passive_subscriptions_do_not_keep_an_idle_daemon_and_recover_after_wake() {
        let socket_dir = crate::tests::test_socket_dir().expect("IPC socket directory");
        let path = socket_dir.path().join("idle-atlas.sock");
        let endpoint = bcode_ipc::IpcEndpoint::unix_socket(path.clone());
        let root = tempfile::tempdir().unwrap();
        let state = passive_state(root.path());
        let id = session(&state, "watched").await;
        let daemon = Daemon::start(&endpoint, Arc::clone(&state));
        let client = bcode_client::BcodeClient::new(endpoint.clone());
        let (subscriptions, mut routes) = atlas_subscriptions(&client, id).await;

        // The provider's watch is open and counted as watching, never as running work.
        let statuses = state.plugins.executor_statuses();
        assert_eq!(
            statuses.iter().map(|status| status.watching).sum::<usize>(),
            1
        );
        assert_eq!(
            statuses.iter().map(|status| status.running).sum::<usize>(),
            0
        );
        assert_eq!(state.idle_shutdown_blocker().await, None);

        state
            .start_idle_shutdown_watcher(Duration::from_millis(10))
            .await;
        tokio::time::timeout(Duration::from_secs(10), subscriptions.closed())
            .await
            .expect("the idle daemon stops with passive subscriptions open");
        assert_eq!(
            client.daemon_presence(),
            bcode_client::DaemonPresence::Dormant {
                reason: bcode_ipc::DaemonShutdownReason::Idle
            },
            "the announcement on the subscription connection makes the client dormant"
        );
        for route in &mut routes {
            loop {
                if let Payload::Ended { reason } = next(route).await.payload {
                    assert_eq!(reason, End::ConnectionLost);
                    break;
                }
            }
        }
        state
            .stop_idle_shutdown_watcher()
            .await
            .expect("watcher joined");
        drop(routes);
        drop(subscriptions);
        drop(state);
        daemon.kill();

        // Dormant subscribers wait without reconnecting until real work starts a daemon.
        let waiting = tokio::spawn({
            let client = client.clone();
            async move { client.daemon_live().await }
        });
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(!waiting.is_finished(), "nothing wakes a dormant client");
        let _ = std::fs::remove_file(&path);
        let state = passive_state(root.path());
        let replacement = Daemon::start(&endpoint, Arc::clone(&state));
        tokio::time::timeout(Duration::from_secs(10), waiting)
            .await
            .expect("the new daemon's endpoint wakes the client")
            .expect("wait");
        assert_eq!(client.daemon_presence(), bcode_client::DaemonPresence::Live);
        let (_subscriptions, _routes) = atlas_subscriptions(&client, id).await;
        drop(state);
        replacement.kill();
    }
}

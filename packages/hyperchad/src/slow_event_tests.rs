//! Every follower of a session keeps its stream while a large event arrives in small, slow pieces.
//!
//! The shared follower (session bridge, review and the plugin surfaces of the TUI) and the atlas
//! stop waiting for an event now and then to do something else. They run here, with the web page,
//! against a real daemon, behind a relay that adds events to the daemon's own.

use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::time::Duration;

use bcode_ipc::{EnvelopeKind, EnvelopeReceiver, Event, IpcEndpoint, LocalIpcStream, Request};
use bcode_session_models::{
    SessionEvent, SessionEventKind, SessionHistoryDirection, SessionHistoryQuery, SessionLiveEvent,
    SessionLiveEventKind, TextStreamOperation, TextStreamUpdate,
};
use bcode_session_view::follow::{SessionViewFollow, SessionViewFollowUpdate, follow_session_view};
use bcode_session_view_models::{SessionConnectionViewStatus, TranscriptViewItemKind};
use tokio::io::AsyncWriteExt as _;
use tokio::sync::{broadcast, mpsc};

use super::*;

/// Size of the text of the large event.
const LARGE_TEXT: usize = 3 * 1024 * 1024;
/// How many pieces the large event arrives in, and the pause after each: over a second in all,
/// several times as long as a follower waits at once.
const PIECES: usize = 64;
const PIECE_PAUSE: Duration = Duration::from_millis(20);

/// Text that compression cannot shrink below a few megabytes.
fn incompressible_text() -> String {
    let mut state = 0x9E37_79B9_7F4A_7C15_u64;
    (0..LARGE_TEXT)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            char::from(b'0' + u8::try_from(state % 64).expect("below 64"))
        })
        .collect()
}

/// Relay one connection. Once it has attached to a session, the events of `added` follow the
/// daemon's own, each whole, in slow pieces.
async fn relay(
    client: LocalIpcStream,
    daemon: IpcEndpoint,
    mut added: broadcast::Receiver<Event>,
    attached: mpsc::UnboundedSender<()>,
) {
    let daemon = LocalIpcStream::connect(&daemon).await.expect("daemon");
    let (mut from_client, mut to_client) = tokio::io::split(client);
    let (mut from_daemon, mut to_daemon) = tokio::io::split(daemon);
    let (is_attached, mut attachment) = tokio::sync::watch::channel(false);
    let requests = async {
        while let Ok(envelope) = bcode_ipc::recv_envelope(&mut from_client).await {
            let is_attach = matches!(
                bcode_ipc::decode_request(&envelope.payload),
                Ok(Request::AttachSessionProjectionWindow { .. })
            );
            if bcode_ipc::send_envelope(&mut to_daemon, &envelope)
                .await
                .is_err()
            {
                return;
            }
            if is_attach {
                is_attached.send_replace(true);
                let _ = attached.send(());
            }
        }
    };
    let answers = async {
        let mut incoming = EnvelopeReceiver::default();
        loop {
            tokio::select! {
                envelope = incoming.recv(&mut from_daemon) => {
                    let Ok(envelope) = envelope else { return };
                    if bcode_ipc::send_envelope(&mut to_client, &envelope).await.is_err() {
                        return;
                    }
                }
                event = async {
                    let _ = attachment.wait_for(|attached| *attached).await;
                    added.recv().await
                } => {
                    let Ok(event) = event else { return };
                    let envelope = bcode_ipc::event_envelope(&event).expect("encode event");
                    assert_eq!(envelope.kind, EnvelopeKind::Event);
                    let bytes = bcode_ipc::encode_envelope_frames(&envelope)
                        .expect("encode frames")
                        .concat();
                    for piece in bytes.chunks(bytes.len().div_ceil(PIECES)) {
                        if to_client.write_all(piece).await.is_err() {
                            return;
                        }
                        let _ = to_client.flush().await;
                        tokio::time::sleep(PIECE_PAUSE).await;
                    }
                }
            }
        }
    };
    tokio::select! {
        () = requests => {}
        () = answers => {}
    }
}

/// The system messages a follower shows, and whether it ever lost its stream.
#[derive(Default)]
struct Seen {
    messages: Vec<String>,
    lost: bool,
}

type Shown = Arc<Mutex<Seen>>;

fn record(shown: &Shown, snapshot: &SessionViewSnapshot) {
    let messages = snapshot
        .transcript
        .items
        .iter()
        .filter_map(|item| match &item.kind {
            TranscriptViewItemKind::SystemMessage { message } => Some(message.text.clone()),
            _ => None,
        })
        .collect();
    let mut seen = shown.lock().expect("seen");
    seen.messages = messages;
    seen.lost |= matches!(
        snapshot.connection_status,
        SessionConnectionViewStatus::Reconnecting | SessionConnectionViewStatus::Resyncing
    );
}

async fn follow_shared(client: BcodeClient, session_id: SessionId, shown: Shown) {
    let (mut sender, mut updates) = mpsc::channel(8);
    let follow = SessionViewFollow {
        session_id,
        projection: hyperchad_projection_window_request(),
        reasoning_policy: ReasoningPresentationPolicy::All,
        client_name: "slow-event-test".to_owned(),
        interaction_kind: None,
    };
    let record_all = async {
        while let Some(update) = updates.recv().await {
            match update {
                SessionViewFollowUpdate::Snapshot(snapshot) => record(&shown, &snapshot),
                SessionViewFollowUpdate::Disconnected { message, .. } => {
                    panic!("following stopped: {message}")
                }
            }
        }
    };
    tokio::join!(follow_session_view(client, follow, &mut sender), record_all);
}

async fn follow_web(client: BcodeClient, session_id: SessionId, shown: Shown) {
    use live_sessions::{LiveSessions, WatchContext, keep_live};
    let sessions = Arc::new(LiveSessions::default());
    let context = WatchContext {
        client,
        sessions: Arc::clone(&sessions),
        renderer_tx: Arc::default(),
        interaction_controllers: Arc::default(),
        reasoning_presentation_policy: ReasoningPresentationPolicy::All,
        // So slow that the text of the reply is still being shown when the large event arrives.
        streaming_presentation_policy: StreamingPresentationPolicy {
            enabled: true,
            graphemes_per_second: 20,
            max_lag_ms: 60_000,
            ..StreamingPresentationPolicy::immediate()
        },
    };
    let mut revision = 0;
    loop {
        // Asking again is what keeps the session watched, as an open page does.
        let live = keep_live(
            || context.clone(),
            &sessions,
            session_id,
            || RenderSubscriptionScope("slow-event-test".to_owned()),
        );
        let state = live.state_after(revision, Duration::from_secs(1)).await;
        revision = state.revision;
        if state.loaded {
            record(&shown, &state.snapshot);
        }
    }
}

async fn follow_atlas(client: BcodeClient, session_id: SessionId, shown: Shown) {
    use bcode_atlas_tui::feed::{FeedSink, FeedUpdate, run_feed};
    let sink: FeedSink = Arc::new(move |update| {
        match update {
            FeedUpdate::Snapshot(snapshot) => record(&shown, &snapshot),
            FeedUpdate::Dormant(_) | FeedUpdate::Failed { .. } => {
                shown.lock().expect("seen").lost = true;
            }
            _ => {}
        }
        true
    });
    // The sender stays alive: a feed ends when nobody can command it any more.
    let (_commands, received) = mpsc::unbounded_channel();
    Box::pin(run_feed(client, session_id, received, sink)).await;
}

async fn latest_sequence(client: &BcodeClient, session_id: SessionId) -> u64 {
    let page = client
        .session_history_page(
            session_id,
            SessionHistoryQuery {
                cursor: None,
                limit: 1,
                direction: SessionHistoryDirection::Backward,
            },
        )
        .await
        .expect("history");
    page.events[0].sequence
}

async fn exercise(
    client: BcodeClient,
    followed: BcodeClient,
    directory: &Path,
    endpoint: IpcEndpoint,
    relayed: IpcEndpoint,
) {
    while let Err(error) = client.verified_server_status().await {
        eprintln!("daemon readiness: {error}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let session_id = client
        .create_session_in_working_directory(None, directory.to_path_buf())
        .await
        .expect("session")
        .id;

    let listener = bcode_ipc::LocalIpcListener::bind(&relayed).expect("relay");
    let (added, _) = broadcast::channel(8);
    let (attached, mut attachments) = mpsc::unbounded_channel();
    let sender = added.clone();
    let mut tasks = tokio::task::JoinSet::new();
    tasks.spawn(async move {
        let mut connections = tokio::task::JoinSet::new();
        loop {
            let stream = listener.accept().await.expect("accept");
            connections.spawn(relay(
                stream,
                endpoint.clone(),
                sender.subscribe(),
                attached.clone(),
            ));
        }
    });
    let shown: [Shown; 3] = Default::default();
    tasks.spawn(follow_shared(
        followed.clone(),
        session_id,
        Arc::clone(&shown[0]),
    ));
    tasks.spawn(follow_web(
        followed.clone(),
        session_id,
        Arc::clone(&shown[1]),
    ));
    tasks.spawn(follow_atlas(followed, session_id, Arc::clone(&shown[2])));
    for _ in &shown {
        attachments.recv().await.expect("a follower attaches");
    }
    // The followers settle: attaching is itself an event that the others receive.
    tokio::time::sleep(Duration::from_millis(500)).await;

    let sequence = latest_sequence(&client, session_id).await;
    let system_message = |sequence, text: &str| {
        Event::Session(SessionEvent {
            schema_version: bcode_session_models::CURRENT_SESSION_EVENT_SCHEMA_VERSION,
            sequence,
            timestamp_ms: 1,
            session_id,
            provenance: None,
            kind: SessionEventKind::SystemMessage {
                text: text.to_owned(),
            },
        })
    };
    let reply = Event::SessionLive(SessionLiveEvent {
        session_id,
        kind: SessionLiveEventKind::AssistantTextStreamUpdated {
            output_position: None,
            turn_id: "turn".to_owned(),
            segment_id: "segment".to_owned(),
            segment_order: 0,
            update: TextStreamUpdate {
                generation: 0,
                first_revision: 1,
                revision: 1,
                operation: TextStreamOperation::Append {
                    expected_offset: 0,
                    text: "a reply that is still being written ".repeat(20),
                },
            },
        },
    });
    let large = incompressible_text();
    for event in [
        reply,
        system_message(sequence + 1, &large),
        system_message(sequence + 2, "afterwards"),
    ] {
        added.send(event).expect("relayed connections");
    }

    let expected = [large, "afterwards".to_owned()];
    for (follower, shown) in ["shared", "web", "atlas"].into_iter().zip(&shown) {
        assert_shows(follower, shown, &expected).await;
    }
}

/// Wait until `follower` has shown as many messages as `expected`, and compare them.
async fn assert_shows(follower: &str, shown: &Shown, expected: &[String]) {
    let done = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            {
                let seen = shown.lock().expect("seen");
                assert!(!seen.lost, "{follower} lost its stream");
                if seen.messages.len() >= expected.len() {
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    assert!(done.is_ok(), "{follower} waits for an event that was sent");
    assert!(
        shown.lock().expect("seen").messages == expected,
        "{follower} shows something else than was sent"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn followers_keep_their_stream_while_a_large_event_arrives_slowly() {
    let directory = tempfile::tempdir().expect("directory");
    std::fs::set_permissions(directory.path(), std::fs::Permissions::from_mode(0o700))
        .expect("permissions");
    let endpoint = IpcEndpoint::unix_socket(directory.path().join("daemon.sock"));
    let relayed = IpcEndpoint::unix_socket(directory.path().join("relay.sock"));
    let shutdown = bcode_agent_runtime::CancellationToken::new();
    let (locations, server) = browser_api::browser_consumers::embedded_test_daemon(
        directory.path(),
        endpoint.clone(),
        shutdown.clone(),
    );
    let client = BcodeClient::for_state_location(endpoint.clone(), locations.primary());
    let followed = BcodeClient::for_state_location(relayed.clone(), locations.primary());
    let exercised = async {
        exercise(client, followed, directory.path(), endpoint, relayed).await;
        shutdown.cancel();
    };
    tokio::join!(server, exercised);
}

/// How the relay of [`relay_until`] treats its connections.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Link {
    Fast,
    /// Connections that were open are cut. New ones take a while for each request.
    Slow,
    /// The daemon says that it stops, and nothing listens any more.
    Stopped,
}

/// Longer than the follower waits for an event at once.
const SLOW_REQUEST: Duration = Duration::from_millis(400);

/// Relay one connection until `link` changes.
async fn relay_until(
    client: LocalIpcStream,
    daemon: IpcEndpoint,
    mut link: tokio::sync::watch::Receiver<Link>,
) {
    let pause = if *link.borrow_and_update() == Link::Slow {
        SLOW_REQUEST
    } else {
        Duration::ZERO
    };
    let daemon = LocalIpcStream::connect(&daemon).await.expect("daemon");
    let (mut from_client, mut to_client) = tokio::io::split(client);
    let (mut from_daemon, mut to_daemon) = tokio::io::split(daemon);
    let requests = async {
        while let Ok(envelope) = bcode_ipc::recv_envelope(&mut from_client).await {
            tokio::time::sleep(pause).await;
            if bcode_ipc::send_envelope(&mut to_daemon, &envelope)
                .await
                .is_err()
            {
                return;
            }
        }
    };
    let answers = async {
        let mut incoming = EnvelopeReceiver::default();
        loop {
            let envelope = tokio::select! {
                envelope = incoming.recv(&mut from_daemon) => envelope,
                _ = link.changed() => {
                    if *link.borrow() == Link::Stopped {
                        let event = Event::DaemonShutdown {
                            reason: bcode_ipc::DaemonShutdownReason::Idle,
                        };
                        let envelope = bcode_ipc::event_envelope(&event).expect("encode event");
                        let _ = bcode_ipc::send_envelope(&mut to_client, &envelope).await;
                    }
                    return;
                }
            };
            let Ok(envelope) = envelope else { return };
            if bcode_ipc::send_envelope(&mut to_client, &envelope)
                .await
                .is_err()
            {
                return;
            }
        }
    };
    tokio::select! {
        () = requests => {}
        () = answers => {}
    }
}

/// Listen at `relayed` until the daemon is said to stop.
async fn relay_all(
    relayed: IpcEndpoint,
    daemon: IpcEndpoint,
    mut link: tokio::sync::watch::Receiver<Link>,
) {
    let mut connections = tokio::task::JoinSet::new();
    loop {
        let _ = link.wait_for(|link| *link != Link::Stopped).await;
        let listener = bcode_ipc::LocalIpcListener::bind(&relayed).expect("relay");
        let mut stopping = link.clone();
        loop {
            tokio::select! {
                stream = listener.accept() => {
                    let stream = stream.expect("accept");
                    connections.spawn(relay_until(stream, daemon.clone(), link.clone()));
                }
                _ = stopping.wait_for(|link| *link == Link::Stopped) => break,
            }
        }
        drop(listener);
        if let Some(path) = relayed.as_unix_socket() {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Wait until the follower shows `status`.
async fn status_shown(
    updates: &mut mpsc::Receiver<SessionViewFollowUpdate>,
    status: SessionConnectionViewStatus,
) {
    let shown = tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            match updates.recv().await.expect("following goes on") {
                SessionViewFollowUpdate::Snapshot(snapshot)
                    if snapshot.connection_status == status =>
                {
                    return;
                }
                SessionViewFollowUpdate::Snapshot(_) => {}
                SessionViewFollowUpdate::Disconnected { message, .. } => {
                    panic!("following stopped: {message}")
                }
            }
        }
    })
    .await;
    assert!(shown.is_ok(), "the follower never shows {status:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_shared_follower_shows_a_lost_daemon_and_returns_however_slow_that_is() {
    let directory = tempfile::tempdir().expect("directory");
    std::fs::set_permissions(directory.path(), std::fs::Permissions::from_mode(0o700))
        .expect("permissions");
    let endpoint = IpcEndpoint::unix_socket(directory.path().join("daemon.sock"));
    let relayed = IpcEndpoint::unix_socket(directory.path().join("relay.sock"));
    let shutdown = bcode_agent_runtime::CancellationToken::new();
    let (locations, server) = browser_api::browser_consumers::embedded_test_daemon(
        directory.path(),
        endpoint.clone(),
        shutdown.clone(),
    );
    let client = BcodeClient::for_state_location(endpoint.clone(), locations.primary());
    let followed = BcodeClient::for_state_location(relayed.clone(), locations.primary());
    let exercised = async {
        while client.verified_server_status().await.is_err() {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let session_id = client
            .create_session_in_working_directory(None, directory.path().to_path_buf())
            .await
            .expect("session")
            .id;
        let (link, links) = tokio::sync::watch::channel(Link::Fast);
        let mut tasks = tokio::task::JoinSet::new();
        tasks.spawn(relay_all(relayed.clone(), endpoint, links));
        while !relayed.as_unix_socket().is_some_and(Path::exists) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let (mut sender, mut updates) = mpsc::channel(8);
        let follow = SessionViewFollow {
            session_id,
            projection: hyperchad_projection_window_request(),
            reasoning_policy: ReasoningPresentationPolicy::All,
            client_name: "slow-reconnect-test".to_owned(),
            interaction_kind: None,
        };
        tasks.spawn(async move { follow_session_view(followed, follow, &mut sender).await });
        status_shown(&mut updates, SessionConnectionViewStatus::Attached).await;

        link.send_replace(Link::Slow);
        status_shown(&mut updates, SessionConnectionViewStatus::Reconnecting).await;
        status_shown(&mut updates, SessionConnectionViewStatus::Attached).await;

        link.send_replace(Link::Stopped);
        status_shown(&mut updates, SessionConnectionViewStatus::Disconnected).await;
        // Several polls of the follower. It waits, and does not take a stop for a lost connection.
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(updates.try_recv().is_err(), "nothing changes meanwhile");
        link.send_replace(Link::Fast);
        status_shown(&mut updates, SessionConnectionViewStatus::Attached).await;

        // The daemon says that it stops only while the follower already reconnects.
        link.send_replace(Link::Slow);
        status_shown(&mut updates, SessionConnectionViewStatus::Reconnecting).await;
        tokio::time::sleep(SLOW_REQUEST / 2).await;
        link.send_replace(Link::Stopped);
        status_shown(&mut updates, SessionConnectionViewStatus::Disconnected).await;
        link.send_replace(Link::Fast);
        status_shown(&mut updates, SessionConnectionViewStatus::Attached).await;
        shutdown.cancel();
    };
    tokio::join!(server, exercised);
}

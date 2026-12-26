//! Sessions that open pages show, each watched once and only while a page shows it.
//!
//! A page asks for its session every few seconds. That request is what keeps the session watched,
//! and its answer carries whatever the page has not seen yet, so that a page catches up however an
//! update was lost. A page that shows older history asks for that window itself: nothing about a
//! single viewer is kept here.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use bcode_client::{AttachedSessionHistory, BcodeClient, ClientError, SessionWatchEvent};
use bcode_ipc::Event;
use bcode_session_models::{SessionId, SessionSummary};
use bcode_session_view::SessionView;
use bcode_session_view_models::{
    ReasoningPresentationPolicy, SessionConnectionViewStatus, SessionViewNotice,
    SessionViewNoticeLevel, SessionViewSnapshot, StreamingPresentationPolicy,
};
use tokio::sync::{Notify, mpsc};
use tokio::time::Instant;

use crate::{
    LatestSnapshotUpdates, LocalInteractionControllers, RenderSubscriptionScope,
    ScopedSnapshotUpdate, apply_watched_event_hydrated, browser_update_sender, catalog_view_status,
    client_error_message, hydrate_pending_interactions, hydrate_pending_permissions,
    hydrate_session_model_status, hyperchad_projection_window_request, snapshot_from_view,
    view_from_attached_history,
};

/// How long a session stays watched after a page last asked for it.
const LEASE: Duration = Duration::from_secs(20);

/// How long pages have to answer when a lease ends. A page whose requests failed for a while but
/// that still receives updates asks again when told to.
const LAST_CALL: Duration = Duration::from_secs(4);

/// Pause before the first new attempt to watch a session.
const FIRST_RETRY_PAUSE: Duration = Duration::from_millis(250);

/// Longest pause between attempts to watch a session.
const LONGEST_RETRY_PAUSE: Duration = Duration::from_secs(10);

/// How long a watch must have lasted for the next pause to be short again.
const STABLE_WATCH: Duration = Duration::from_secs(30);

/// Transcript items that a watch collects before it starts over with the newest ones, so that a
/// long watch stays as small as a page that was just opened.
const MAX_COLLECTED_ITEMS: usize = crate::INITIAL_HISTORY_EVENT_LIMIT;

/// Events that wait while a page update is prepared. The daemon keeps the rest, and asks for a
/// resync when they become too many.
const EVENT_BACKLOG: usize = 256;

/// The state of a session as its pages should show it.
#[derive(Debug, Clone)]
pub struct LiveState {
    /// Names this state among all states of all sessions. Zero is the state before the first.
    pub revision: u64,
    /// The first revision with the present interactions and permissions.
    pub requests_revision: u64,
    pub snapshot: Arc<SessionViewSnapshot>,
    pub sessions: Arc<[SessionSummary]>,
    /// Whether the session was loaded. Otherwise only the connection status means something.
    pub loaded: bool,
}

impl LiveState {
    fn unknown(session_id: SessionId) -> Self {
        let mut snapshot = SessionViewSnapshot::empty();
        snapshot.session_id = Some(session_id);
        Self {
            revision: 0,
            requests_revision: 0,
            snapshot: Arc::new(snapshot),
            sessions: Arc::from([]),
            loaded: false,
        }
    }
}

/// One watched session.
#[derive(Debug)]
pub struct LiveSession {
    session_id: SessionId,
    seen_at: Mutex<Instant>,
    state: Mutex<LiveState>,
    refresh: Notify,
}

impl LiveSession {
    fn new(session_id: SessionId) -> Self {
        Self {
            session_id,
            seen_at: Mutex::new(Instant::now()),
            state: Mutex::new(LiveState::unknown(session_id)),
            refresh: Notify::new(),
        }
    }

    /// The newest state.
    pub fn state(&self) -> LiveState {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Load state again that changes without a daemon event, and try a lost daemon at once.
    pub fn refresh(&self) {
        self.refresh.notify_one();
    }

    fn lease_end(&self) -> Instant {
        *self.seen_at.lock().unwrap_or_else(PoisonError::into_inner) + LEASE
    }
}

/// Every watched session.
#[derive(Debug, Default)]
pub struct LiveSessions {
    entries: Mutex<BTreeMap<SessionId, Arc<LiveSession>>>,
    /// Shared by all sessions and never reused, so that a page cannot mistake the state of a new
    /// watch for the one it has seen.
    last_revision: AtomicU64,
}

impl LiveSessions {
    /// Note that a page shows `session_id`. Returns whether nothing watched it yet.
    fn touch(&self, session_id: SessionId) -> (Arc<LiveSession>, bool) {
        let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        let mut started = false;
        let live = Arc::clone(entries.entry(session_id).or_insert_with(|| {
            started = true;
            Arc::new(LiveSession::new(session_id))
        }));
        // Before the entries are free, so that the lease cannot end in between.
        *live.seen_at.lock().unwrap_or_else(PoisonError::into_inner) = Instant::now();
        drop(entries);
        (live, started)
    }

    /// The number of sessions that are watched.
    pub fn len(&self) -> usize {
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len()
    }

    /// Forget `live` unless a page asked for it in the meantime.
    fn remove_expired(&self, live: &Arc<LiveSession>) -> bool {
        let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        let expired = live.lease_end() + LAST_CALL <= Instant::now();
        if expired {
            entries.remove(&live.session_id);
        }
        expired
    }

    fn publish(&self, live: &LiveSession, change: impl FnOnce(&mut LiveState)) {
        let mut state = live.state.lock().unwrap_or_else(PoisonError::into_inner);
        let (before, was_loaded) = (Arc::clone(&state.snapshot), state.loaded);
        change(&mut state);
        state.revision = self.last_revision.fetch_add(1, Ordering::Relaxed) + 1;
        if !was_loaded
            || before.interactions != state.snapshot.interactions
            || before.permissions != state.snapshot.permissions
        {
            state.requests_revision = state.revision;
        }
    }
}

/// Forgets a session when its watch ends for any reason, so that the next request watches it anew.
struct Registration {
    sessions: Arc<LiveSessions>,
    live: Arc<LiveSession>,
}

impl Drop for Registration {
    fn drop(&mut self) {
        let mut entries = self
            .sessions
            .entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if entries
            .get(&self.live.session_id)
            .is_some_and(|live| Arc::ptr_eq(live, &self.live))
        {
            entries.remove(&self.live.session_id);
        }
    }
}

/// What a watch needs from the application.
#[derive(Clone)]
pub struct WatchContext {
    pub client: BcodeClient,
    pub sessions: Arc<LiveSessions>,
    pub renderer_tx: Arc<Mutex<Option<Arc<LatestSnapshotUpdates>>>>,
    pub interaction_controllers: Arc<Mutex<LocalInteractionControllers>>,
    pub reasoning_presentation_policy: ReasoningPresentationPolicy,
    pub streaming_presentation_policy: StreamingPresentationPolicy,
}

/// Keep `session_id` watched for another lease, starting its watch when there is none.
pub fn keep_live(
    context: impl FnOnce() -> WatchContext,
    sessions: &LiveSessions,
    session_id: SessionId,
    render_scope: impl FnOnce() -> RenderSubscriptionScope,
) -> Arc<LiveSession> {
    let (live, started) = sessions.touch(session_id);
    if started {
        let context = context();
        let registration = Registration {
            sessions: Arc::clone(&context.sessions),
            live: Arc::clone(&live),
        };
        let watch = SessionWatch {
            context,
            live: Arc::clone(&live),
            render_scope: render_scope(),
        };
        tokio::spawn(async move {
            let _registration = registration;
            tokio::select! {
                never = Box::pin(watch.run()) => match never {},
                () = watch.lease_ended() => {}
            }
        });
    }
    live
}

/// Pauses between attempts, which grow until a watch lasts.
#[derive(Debug)]
struct RetryPause {
    next: Duration,
}

impl RetryPause {
    const fn new() -> Self {
        Self {
            next: FIRST_RETRY_PAUSE,
        }
    }

    fn take(&mut self) -> Duration {
        let pause = self.next;
        self.next = pause.saturating_mul(2).min(LONGEST_RETRY_PAUSE);
        pause
    }

    fn watched_for(&mut self, duration: Duration) {
        if duration >= STABLE_WATCH {
            *self = Self::new();
        }
    }
}

/// Why following a session stopped.
enum Interruption {
    Lost(ClientError),
    MissedEvents,
    /// The view kept too much of what happened since it was attached.
    Grown,
}

impl From<ClientError> for Interruption {
    fn from(error: ClientError) -> Self {
        Self::Lost(error)
    }
}

/// Events of one attached connection.
///
/// A task of its own reads them, because a read that is given up loses the event it was reading.
struct SessionEvents {
    received: mpsc::Receiver<Result<Event, ClientError>>,
    _reader: tokio::task::JoinSet<()>,
}

impl SessionEvents {
    fn read(mut connection: bcode_client::ClientConnection) -> Self {
        let (sender, received) = mpsc::channel(EVENT_BACKLOG);
        // Dropping the set ends the task and with it the connection.
        let mut reader = tokio::task::JoinSet::new();
        reader.spawn(async move {
            loop {
                let event = connection.recv_event_without_reconnect().await;
                let ended = event.is_err();
                if sender.send(event).await.is_err() || ended {
                    return;
                }
            }
        });
        Self {
            received,
            _reader: reader,
        }
    }

    async fn next(&mut self) -> Result<Event, ClientError> {
        self.received
            .recv()
            .await
            .unwrap_or(Err(ClientError::UnexpectedResponse))
    }
}

/// A session as one attached connection shows it.
struct Attached {
    events: SessionEvents,
    history: AttachedSessionHistory,
    view: Box<SessionView>,
}

struct SessionWatch {
    context: WatchContext,
    live: Arc<LiveSession>,
    render_scope: RenderSubscriptionScope,
}

impl SessionWatch {
    /// Return once no page has shown the session for a lease.
    async fn lease_ended(&self) {
        loop {
            tokio::time::sleep_until(self.live.lease_end()).await;
            if self.live.lease_end() > Instant::now() {
                continue;
            }
            self.send_to_pages(true);
            tokio::time::sleep(LAST_CALL).await;
            if self.context.sessions.remove_expired(&self.live) {
                return;
            }
        }
    }

    async fn run(&self) -> std::convert::Infallible {
        let mut pause = RetryPause::new();
        loop {
            if self.context.client.daemon_presence() != bcode_client::DaemonPresence::Live {
                // Watching alone does not start a daemon that stopped because it was idle.
                self.publish_status(SessionConnectionViewStatus::Disconnected, None);
                self.context.client.daemon_live().await;
            }
            let started = Instant::now();
            let interruption = match self.attach().await {
                Ok(attached) => match self.follow(attached).await {
                    Ok(never) => match never {},
                    Err(interruption) => interruption,
                },
                Err(error) => Interruption::Lost(error),
            };
            pause.watched_for(started.elapsed());
            match interruption {
                // The next round reports the stopped daemon and waits for another one.
                Interruption::Lost(error) if error.is_daemon_stopped() => {}
                Interruption::Lost(error) => {
                    tracing::warn!("HyperChad lost session {}: {error}", self.live.session_id);
                    self.publish_lost(&error);
                }
                // Attaching again keeps only the newest part. What pages show stays until then.
                Interruption::Grown => continue,
                Interruption::MissedEvents => {
                    self.publish_status(SessionConnectionViewStatus::Resyncing, None);
                }
            }
            tokio::select! {
                () = tokio::time::sleep(pause.take()) => {}
                () = self.live.refresh.notified() => {}
            }
        }
    }

    async fn attach(&self) -> Result<Attached, ClientError> {
        let session_id = self.live.session_id;
        let mut connection = self.context.client.connect("bcode-session-view").await?;
        let history = connection
            .attach_session_projection_window_with_input_history(
                session_id,
                hyperchad_projection_window_request(),
            )
            .await?;
        let events = SessionEvents::read(connection);
        let mut view = Box::new(view_from_attached_history(&history));
        view.set_reasoning_presentation_policy(self.context.reasoning_presentation_policy);
        let _ = view.set_streaming_presentation_policy(self.context.streaming_presentation_policy);
        bcode_session_view::hydrate_submission_queue(&self.context.client, session_id, &mut view)
            .await?;
        self.hydrate(&mut view).await?;
        Ok(Attached {
            events,
            history,
            view,
        })
    }

    /// Load what the events of a session do not carry.
    async fn hydrate(&self, view: &mut SessionView) -> Result<(), ClientError> {
        let client = &self.context.client;
        let session_id = self.live.session_id;
        hydrate_session_model_status(client, session_id, view).await?;
        hydrate_pending_permissions(client, session_id, view).await?;
        hydrate_pending_interactions(
            client,
            session_id,
            view,
            &self.context.interaction_controllers,
        )
        .await
    }

    async fn follow(
        &self,
        mut attached: Attached,
    ) -> Result<std::convert::Infallible, Interruption> {
        self.publish_attached(&mut attached).await?;
        let transcript_len = |attached: &Attached| attached.view.snapshot().transcript.items.len();
        let first_len = transcript_len(&attached);
        loop {
            if transcript_len(&attached) > first_len + MAX_COLLECTED_ITEMS {
                return Err(Interruption::Grown);
            }
            let deadline = attached
                .view
                .next_streaming_presentation_deadline(std::time::Instant::now());
            let event = tokio::select! {
                event = attached.events.next() => Some(event?),
                () = async {
                    match deadline {
                        Some(deadline) => tokio::time::sleep_until(deadline.into()).await,
                        None => std::future::pending().await,
                    }
                } => {
                    if !attached
                        .view
                        .advance_streaming_presentation(std::time::Instant::now())
                    {
                        continue;
                    }
                    self.publish_attached(&mut attached).await?;
                    continue;
                }
                () = self.live.refresh.notified() => None,
            };
            if let Some(event) = event {
                let mut changed = self.apply(&mut attached.view, event).await?;
                // One update shows all that happened while the last one was prepared.
                for _ in 0..EVENT_BACKLOG {
                    let Ok(event) = attached.events.received.try_recv() else {
                        break;
                    };
                    changed |= self.apply(&mut attached.view, event?).await?;
                }
                if !changed {
                    continue;
                }
            }
            self.hydrate(&mut attached.view).await?;
            self.publish_attached(&mut attached).await?;
        }
    }

    /// Apply one event. Returns whether it concerns the page.
    async fn apply(&self, view: &mut SessionView, event: Event) -> Result<bool, Interruption> {
        let session_id = self.live.session_id;
        let event = match event {
            Event::Session(event) | Event::RuntimeWork(event) => {
                SessionWatchEvent::Durable(Box::new(event))
            }
            Event::SessionLive(event) => SessionWatchEvent::Live(Box::new(event)),
            Event::SessionViewResyncRequired {
                session_id: required,
            } if required == session_id => SessionWatchEvent::ResyncRequired,
            _ => return Ok(false),
        };
        if apply_watched_event_hydrated(&self.context.client, view, session_id, event).await? {
            return Err(Interruption::MissedEvents);
        }
        Ok(true)
    }

    async fn publish_attached(&self, attached: &mut Attached) -> Result<(), ClientError> {
        let list = self.context.client.list_sessions_with_status().await?;
        if let Some(summary) = list
            .sessions
            .iter()
            .find(|summary| summary.id == self.live.session_id)
        {
            attached.history.session.clone_from(summary);
        }
        let mut snapshot = snapshot_from_view(&attached.view, &attached.history);
        snapshot.catalog_status = catalog_view_status(list.catalog_status);
        self.context.sessions.publish(&self.live, |state| {
            state.snapshot = Arc::new(snapshot);
            state.sessions = list.sessions.into();
            state.loaded = true;
        });
        self.send_to_pages(false);
        Ok(())
    }

    fn publish_lost(&self, error: &ClientError) {
        // A daemon that answers with a refusal is there: say what it refused.
        let (status, notice) = if matches!(error, ClientError::Server { .. }) {
            let message = client_error_message(error);
            (
                SessionConnectionViewStatus::Error(message.clone()),
                Some(message),
            )
        } else {
            (SessionConnectionViewStatus::Reconnecting, None)
        };
        self.publish_status(status, notice);
    }

    /// Show another connection status over the last known session.
    fn publish_status(&self, status: SessionConnectionViewStatus, notice: Option<String>) {
        let notice = notice.map(|message| SessionViewNotice {
            level: SessionViewNoticeLevel::Error,
            message,
        });
        let shown = self.live.state();
        if shown.revision != 0
            && shown.snapshot.connection_status == status
            && shown.snapshot.notice == notice
        {
            return;
        }
        self.context.sessions.publish(&self.live, |state| {
            let snapshot = Arc::make_mut(&mut state.snapshot);
            snapshot.connection_status = status;
            snapshot.notice = notice;
        });
        self.send_to_pages(false);
    }

    fn send_to_pages(&self, ask_for_viewers: bool) {
        let Some(sender) = browser_update_sender(&self.context.renderer_tx) else {
            return;
        };
        let state = self.live.state();
        sender.publish(ScopedSnapshotUpdate {
            scope: self.render_scope.clone(),
            session_id: self.live.session_id,
            requests_changed: !ask_for_viewers && state.requests_revision == state.revision,
            state,
            ask_for_viewers,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_pauses_grow_to_a_limit_and_reset_only_after_a_stable_watch() {
        let mut pause = RetryPause::new();
        let pauses = (0..8).map(|_| pause.take()).collect::<Vec<_>>();
        assert_eq!(pauses[0], FIRST_RETRY_PAUSE);
        assert!(pauses.windows(2).all(|pair| pair[0] <= pair[1]));
        assert_eq!(pauses[7], LONGEST_RETRY_PAUSE);
        pause.watched_for(Duration::from_secs(1));
        assert_eq!(pause.take(), LONGEST_RETRY_PAUSE);
        pause.watched_for(STABLE_WATCH);
        assert_eq!(pause.take(), FIRST_RETRY_PAUSE);
    }

    fn context(sessions: &Arc<LiveSessions>) -> WatchContext {
        WatchContext {
            client: BcodeClient::new(bcode_ipc::IpcEndpoint::unix_socket(
                std::path::PathBuf::from("/nonexistent/bcode-live-sessions.sock"),
            )),
            sessions: Arc::clone(sessions),
            renderer_tx: Arc::default(),
            interaction_controllers: Arc::default(),
            reasoning_presentation_policy: ReasoningPresentationPolicy::All,
            streaming_presentation_policy: StreamingPresentationPolicy::default(),
        }
    }

    #[test]
    fn requests_have_a_new_revision_only_when_they_changed() {
        let sessions = LiveSessions::default();
        let live = LiveSession::new(SessionId::new());
        sessions.publish(&live, |state| state.loaded = true);
        let loaded = live.state();
        assert_eq!(loaded.requests_revision, loaded.revision);
        sessions.publish(&live, |state| {
            Arc::make_mut(&mut state.snapshot).title = Some("changed".to_owned());
        });
        let renamed = live.state();
        assert!(renamed.revision > loaded.revision);
        assert_eq!(renamed.requests_revision, loaded.requests_revision);
        let permission = serde_json::from_value(serde_json::json!({
            "permission_id": "permission",
            "tool_call_id": "call",
            "resolved": false,
            "can_remember": false,
        }))
        .expect("permission");
        sessions.publish(&live, |state| {
            Arc::make_mut(&mut state.snapshot)
                .permissions
                .push(permission);
        });
        let requested = live.state();
        assert_eq!(requested.requests_revision, requested.revision);
    }

    #[cfg(unix)]
    #[tokio::test(start_paused = true)]
    async fn a_session_is_watched_until_its_lease_ends_and_can_be_watched_again() {
        let sessions = Arc::new(LiveSessions::default());
        let session_id = SessionId::new();
        let keep = || {
            keep_live(
                || context(&sessions),
                &sessions,
                session_id,
                || RenderSubscriptionScope("scope".to_owned()),
            )
        };
        let first = keep();
        for _ in 0..4 {
            tokio::time::sleep(LEASE / 2).await;
            assert!(Arc::ptr_eq(&first, &keep()), "a page keeps one watch");
        }
        assert_eq!(sessions.len(), 1);
        let lost = first.state();
        assert!(lost.revision > 0, "a lost daemon is reported");
        assert_eq!(
            lost.snapshot.connection_status,
            SessionConnectionViewStatus::Reconnecting
        );
        assert!(!lost.loaded);

        // A page that answers the last call keeps the watch.
        tokio::time::sleep(LEASE + LAST_CALL / 2).await;
        assert!(Arc::ptr_eq(&first, &keep()));

        tokio::time::sleep(LEASE + LAST_CALL * 2).await;
        assert_eq!(sessions.len(), 0);
        let second = keep();
        assert!(!Arc::ptr_eq(&first, &second));
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(
            second.state().revision > lost.revision,
            "a page that saw the old watch must not take the new one for seen"
        );
    }
}

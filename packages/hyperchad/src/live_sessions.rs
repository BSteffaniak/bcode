//! Sessions that open pages show, each watched once and only while a page shows it.
//!
//! A page asks for its session every few seconds. That request is what keeps the session watched,
//! and its answer carries whatever the page has not seen yet, so that a page catches up however an
//! update was lost. A page that shows older history asks for that window itself: nothing about a
//! single viewer is kept here.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use bcode_client::{AttachedSessionHistory, BcodeClient, ClientError, SessionWatchEvent};
use bcode_hyperchad_ui::context::{SeenState, ShownRequests};
use bcode_hyperchad_ui::pages::home::RequestKind;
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
///
/// That is several requests of a page, so that a slow one does not end the watch. A page that comes
/// back later starts another watch and catches up.
const LEASE: Duration = Duration::from_secs(25);

/// Changes of the pending requests that a watch remembers. A page asks every few seconds, so it
/// rarely needs more than the last one.
const MAX_REQUEST_CHANGES: usize = 64;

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

/// How often a watch looks whether a listed running job ended, which can happen without a session
/// event.
const JOB_CHECK_INTERVAL: Duration = Duration::from_secs(3);

/// The state of a session as its pages should show it.
#[derive(Debug, Clone)]
pub struct LiveState {
    /// Names this state among all states of all sessions. Zero is the state before the first.
    pub revision: u64,
    /// The latest pending requests, each with the first revision that had them. The last entry
    /// names the present ones.
    request_changes: VecDeque<(u64, ShownRequests)>,
    /// Every change of the pending requests since this revision is known. A page that has seen
    /// less can show others, which an earlier watch sent.
    known_since: u64,
    pub snapshot: Arc<SessionViewSnapshot>,
    pub sessions: Arc<[SessionSummary]>,
    /// Daemon-offered session controls for the current state, when loaded.
    pub controls: Option<Arc<bcode_session_view_models::controls::SessionControlsCatalog>>,
    /// Whether the session was loaded. Otherwise only the connection status means something.
    pub loaded: bool,
    /// The revision of the last background-job list read by the watch itself.
    jobs_revision: u64,
    /// Background-job list displayed by a page load until a watch read started after it completes.
    seeded_jobs: Option<(u64, bcode_session_models::BackgroundJobList)>,
    /// Monotonic counter of page-seeded background-job lists on this watch.
    seeded_jobs_generation: u64,
}

impl LiveState {
    fn unknown(session_id: SessionId, known_since: u64) -> Self {
        let mut snapshot = SessionViewSnapshot::empty();
        snapshot.session_id = Some(session_id);
        Self {
            revision: 0,
            request_changes: VecDeque::new(),
            known_since,
            snapshot: Arc::new(snapshot),
            sessions: Arc::from([]),
            controls: None,
            loaded: false,
            jobs_revision: 0,
            seeded_jobs: None,
            seeded_jobs_generation: 0,
        }
    }

    /// A state of a loaded session.
    #[cfg(test)]
    pub(crate) fn loaded(revision: u64, snapshot: SessionViewSnapshot) -> Self {
        let mut state = Self {
            snapshot: Arc::new(snapshot),
            loaded: true,
            ..Self::unknown(SessionId::new(), 0)
        };
        state.begin(revision);
        state
    }

    /// The names of the present requests.
    fn requests(&self) -> ShownRequests {
        self.request_changes
            .back()
            .map_or_else(ShownRequests::default, |(_, requests)| *requests)
    }

    /// What a page has seen that gets this state after it told us that it has `seen`.
    ///
    /// Until the session was loaded, the page still shows the requests that it named. It then goes
    /// on to say how old they are, so that they are replaced later if they are outdated.
    pub fn seen_after(&self, seen: SeenState) -> SeenState {
        if self.loaded {
            SeenState {
                revision: self.revision,
                requests: self.requests(),
            }
        } else {
            seen
        }
    }

    /// The outdated requests that a page can show which told us that it has `seen`.
    ///
    /// Later updates may have reached the page without another request of it, so it shows what it
    /// named or anything since. That can come from an earlier watch, which nothing is left of.
    pub fn outdated_requests(&self, kind: RequestKind, seen: SeenState) -> OutdatedRequests {
        let present = kind.shown_in(self.requests());
        if seen.revision < self.known_since && kind.shown_in(seen.requests) != present {
            return OutdatedRequests::Unknown;
        }
        let mut names = BTreeSet::from([present]);
        let contents = std::iter::once(seen.requests)
            .chain(
                self.request_changes
                    .iter()
                    .filter(|(revision, _)| *revision > seen.revision)
                    .map(|(_, requests)| *requests),
            )
            .filter(|requests| names.insert(kind.shown_in(*requests)))
            .collect();
        OutdatedRequests::Contents(contents)
    }

    /// Give this state its revision. Returns the kinds of requests that differ from the last
    /// state, of which there is none until the session was loaded.
    fn begin(&mut self, revision: u64) -> BTreeSet<RequestKind> {
        self.revision = revision;
        if !self.loaded {
            return BTreeSet::new();
        }
        let requests = ShownRequests::of(&self.snapshot);
        let first = self.request_changes.is_empty();
        let before = self.requests();
        if !first && before == requests {
            return BTreeSet::new();
        }
        if self.request_changes.len() == MAX_REQUEST_CHANGES
            && let Some((forgotten, _)) = self.request_changes.pop_front()
        {
            self.known_since = forgotten;
        }
        self.request_changes.push_back((revision, requests));
        // A page that is open already names what it shows, and gets the difference if there is one.
        RequestKind::ALL
            .into_iter()
            .filter(|kind| !first && kind.shown_in(before) != kind.shown_in(requests))
            .collect()
    }
}

/// The outdated requests of one kind that a page can show.
#[derive(Debug, PartialEq, Eq)]
pub enum OutdatedRequests {
    /// These contents, if any.
    Contents(Vec<ShownRequests>),
    /// Something that this watch knows nothing of.
    Unknown,
}

/// One watched session.
#[derive(Debug)]
pub struct LiveSession {
    session_id: SessionId,
    /// A revision between those of any earlier watch and those of this one.
    began_at: u64,
    lease: Duration,
    seen_at: Mutex<Instant>,
    state: Mutex<LiveState>,
    refresh: Notify,
    jobs_refresh: Notify,
    published: Notify,
}

impl LiveSession {
    fn new(session_id: SessionId, began_at: u64, lease: Duration) -> Self {
        Self {
            session_id,
            began_at,
            lease,
            seen_at: Mutex::new(Instant::now()),
            state: Mutex::new(LiveState::unknown(session_id, began_at)),
            refresh: Notify::new(),
            jobs_refresh: Notify::new(),
            published: Notify::new(),
        }
    }

    /// The revision that a page shows at least which was loaded after this watch began.
    pub const fn began_at(&self) -> u64 {
        self.began_at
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

    /// The first state after `revision`, or the present one when none follows within `patience`.
    pub async fn state_after(&self, revision: u64, patience: Duration) -> LiveState {
        let _ = tokio::time::timeout(patience, async {
            loop {
                let mut published = std::pin::pin!(self.published.notified());
                published.as_mut().enable();
                if self.state().revision > revision {
                    return;
                }
                published.await;
            }
        })
        .await;
        self.state()
    }

    /// Seed the background-job list displayed by a page load when the watch has not completed a
    /// newer job read since `loaded_revision`. Returns whether an existing watch should schedule a
    /// coalesced fresh background-job read, including when an overlapping watch read advanced
    /// `jobs_revision` past `loaded_revision` with a differing list so the watch reconciles the
    /// disagreement without overwriting its current state.
    fn seed_background_jobs(
        &self,
        jobs: bcode_session_models::BackgroundJobList,
        loaded_revision: u64,
    ) -> bool {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if state
            .snapshot
            .runtime
            .background_jobs
            .as_ref()
            .is_some_and(|shown| shown.same_states(&jobs))
        {
            return false;
        }
        if state.jobs_revision > loaded_revision {
            return true;
        }
        state.seeded_jobs_generation += 1;
        let generation = state.seeded_jobs_generation;
        state.seeded_jobs = Some((generation, jobs.clone()));
        Arc::make_mut(&mut state.snapshot).runtime.background_jobs = Some(jobs);
        true
    }

    fn seeded_jobs_generation(&self) -> u64 {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .seeded_jobs_generation
    }

    /// Record that a watch read started at `read_generation` confirmed the displayed job list.
    fn acknowledge_background_jobs(&self, read_generation: u64) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let superseded = state
            .seeded_jobs
            .as_ref()
            .is_some_and(|(generation, _)| *generation > read_generation);
        if !superseded {
            state.seeded_jobs = None;
            state.jobs_revision = state.revision;
        }
    }

    fn lease_end(&self) -> Instant {
        *self.seen_at.lock().unwrap_or_else(PoisonError::into_inner) + self.lease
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
    fn touch(
        &self,
        session_id: SessionId,
        lease: Duration,
        initial_jobs: Option<(bcode_session_models::BackgroundJobList, u64)>,
    ) -> (Arc<LiveSession>, bool) {
        let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        let mut started = false;
        let live = Arc::clone(entries.entry(session_id).or_insert_with(|| {
            started = true;
            Arc::new(LiveSession::new(session_id, self.next_revision(), lease))
        }));
        let notify_jobs = initial_jobs.is_some_and(|(jobs, loaded_revision)| {
            live.seed_background_jobs(jobs, loaded_revision) && !started
        });
        // Before the entries are free, so that the lease cannot end in between.
        *live.seen_at.lock().unwrap_or_else(PoisonError::into_inner) = Instant::now();
        drop(entries);
        if notify_jobs {
            live.jobs_refresh.notify_one();
        }
        (live, started)
    }

    fn next_revision(&self) -> u64 {
        self.last_revision.fetch_add(1, Ordering::Relaxed) + 1
    }

    /// The number of sessions that are watched.
    pub fn len(&self) -> usize {
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len()
    }

    /// The revision that a page shows at least which is loaded from now on, or zero.
    pub fn loaded_revision(&self, session_id: SessionId) -> u64 {
        let live = self
            .entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&session_id)
            .cloned();
        live.map(|live| live.state())
            .filter(|state| state.loaded)
            .map_or(0, |state| state.revision)
    }

    /// Forget `live` unless a page asked for it in the meantime.
    fn remove_expired(&self, live: &Arc<LiveSession>) -> bool {
        let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        let expired = live.lease_end() <= Instant::now();
        if expired {
            entries.remove(&live.session_id);
        }
        expired
    }

    /// Change the state of `live`. Returns the kinds of pending requests that changed with it.
    fn publish(
        &self,
        live: &LiveSession,
        change: impl FnOnce(&mut LiveState),
    ) -> BTreeSet<RequestKind> {
        self.publish_with_revision(live, |state, _| change(state))
    }

    /// Change the state of `live` with the revision being assigned to it.
    fn publish_with_revision(
        &self,
        live: &LiveSession,
        change: impl FnOnce(&mut LiveState, u64),
    ) -> BTreeSet<RequestKind> {
        let mut state = live.state.lock().unwrap_or_else(PoisonError::into_inner);
        let revision = self.next_revision();
        change(&mut state, revision);
        let changed = state.begin(revision);
        drop(state);
        live.published.notify_waiters();
        changed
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
#[cfg(test)]
pub fn keep_live(
    context: impl FnOnce() -> WatchContext,
    sessions: &LiveSessions,
    session_id: SessionId,
    render_scope: impl FnOnce() -> RenderSubscriptionScope,
) -> Arc<LiveSession> {
    keep_live_with_jobs(context, sessions, session_id, render_scope, None, 0)
}

/// Keep `session_id` watched for another lease, seeding `initial_jobs` when the watch has not
/// completed a newer job read since `loaded_revision` so live updates preserve what the page
/// already shows until a fresh watch read completes.
pub fn keep_live_with_jobs(
    context: impl FnOnce() -> WatchContext,
    sessions: &LiveSessions,
    session_id: SessionId,
    render_scope: impl FnOnce() -> RenderSubscriptionScope,
    initial_jobs: Option<bcode_session_models::BackgroundJobList>,
    loaded_revision: u64,
) -> Arc<LiveSession> {
    keep_live_with_lease_inner(
        context,
        sessions,
        session_id,
        render_scope,
        LEASE,
        initial_jobs.map(|jobs| (jobs, loaded_revision)),
    )
}

#[cfg(test)]
pub fn keep_live_with_lease(
    context: impl FnOnce() -> WatchContext,
    sessions: &LiveSessions,
    session_id: SessionId,
    render_scope: impl FnOnce() -> RenderSubscriptionScope,
    lease: Duration,
) -> Arc<LiveSession> {
    keep_live_with_lease_inner(context, sessions, session_id, render_scope, lease, None)
}

fn keep_live_with_lease_inner(
    context: impl FnOnce() -> WatchContext,
    sessions: &LiveSessions,
    session_id: SessionId,
    render_scope: impl FnOnce() -> RenderSubscriptionScope,
    lease: Duration,
    initial_jobs: Option<(bcode_session_models::BackgroundJobList, u64)>,
) -> Arc<LiveSession> {
    let (live, started) = sessions.touch(session_id, lease, initial_jobs);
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
/// A task of its own reads them, so that they are read while a page update is prepared.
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

/// Reads a session's background jobs beside the watch loop, at most one request at a time.
///
/// Dropping the reader aborts any in-flight request, so a late answer for an ended or replaced
/// watch is never applied.
struct BackgroundJobReader {
    client: BcodeClient,
    live: Arc<LiveSession>,
    in_flight: tokio::task::JoinSet<(
        u64,
        Result<bcode_session_models::BackgroundJobList, ClientError>,
    )>,
    again: bool,
}

impl BackgroundJobReader {
    fn new(client: BcodeClient, live: Arc<LiveSession>) -> Self {
        Self {
            client,
            live,
            in_flight: tokio::task::JoinSet::new(),
            again: false,
        }
    }

    fn is_in_flight(&self) -> bool {
        !self.in_flight.is_empty()
    }

    /// Ask for a fresh list. Starts immediately if idle; otherwise coalesces one follow-up read
    /// after the in-flight request finishes so changes during that read are not missed.
    fn request(&mut self) {
        if self.is_in_flight() {
            self.again = true;
        } else {
            self.start();
        }
    }

    /// Ask for a periodic check when no request is already running.
    fn poll(&mut self) {
        if !self.is_in_flight() {
            self.start();
        }
    }

    fn start(&mut self) {
        let client = self.client.clone();
        let session_id = self.live.session_id;
        let generation = self.live.seeded_jobs_generation();
        self.in_flight
            .spawn(async move { (generation, client.list_background_jobs(session_id).await) });
    }

    /// Wait for the in-flight request to finish. Cancel-safe; call only while
    /// [`Self::is_in_flight`] is true.
    async fn finish(&mut self) -> (u64, Option<bcode_session_models::BackgroundJobList>) {
        let Some(outcome) = self.in_flight.join_next().await else {
            return (0, None);
        };
        if std::mem::take(&mut self.again) {
            self.start();
        }
        match outcome {
            Ok((generation, Ok(list))) => (generation, Some(list)),
            Ok((generation, Err(error))) => {
                tracing::debug!(
                    session_id = %self.live.session_id,
                    %error,
                    "background jobs could not be listed"
                );
                (generation, None)
            }
            Err(error) => {
                tracing::debug!(
                    session_id = %self.live.session_id,
                    %error,
                    "background job list task ended"
                );
                (0, None)
            }
        }
    }
}

/// What applying one or more session events asks the watch loop to do.
#[derive(Default)]
struct Applied {
    changed: bool,
    refresh_jobs: bool,
}

/// A session as one attached connection shows it.
struct Attached {
    events: SessionEvents,
    history: AttachedSessionHistory,
    view: Box<SessionView>,
    /// Latest page-seeded job generation already reflected in `view`.
    jobs_generation: u64,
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
        let previous = self.live.state();
        let mut jobs_generation = 0;
        if let Some((generation, jobs)) = &previous.seeded_jobs {
            view.set_background_jobs(jobs.clone());
            jobs_generation = *generation;
        } else if let Some(jobs) = &previous.snapshot.runtime.background_jobs {
            view.set_background_jobs(jobs.clone());
        }
        self.hydrate(&mut view).await?;
        Ok(Attached {
            events,
            history,
            view,
            jobs_generation,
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

    /// Whether either the attached view or a pending page seed currently shows a running job.
    fn jobs_running(&self, attached: &Attached) -> bool {
        attached
            .view
            .snapshot()
            .runtime
            .background_jobs
            .as_ref()
            .is_some_and(bcode_session_models::BackgroundJobList::any_running)
            || self
                .live
                .state()
                .seeded_jobs
                .as_ref()
                .is_some_and(|(_, list)| list.any_running())
    }

    /// Reconcile a finished background-job read with both the attached view and the published
    /// state, publishing whenever either differs from the fresh result.
    async fn finish_background_job_read(
        &self,
        attached: &mut Attached,
        jobs: &mut BackgroundJobReader,
        read_generation: u64,
        list: Option<bcode_session_models::BackgroundJobList>,
    ) -> Result<(), ClientError> {
        if read_generation < self.live.seeded_jobs_generation() {
            jobs.request();
            return Ok(());
        }
        let Some(list) = list else {
            return Ok(());
        };
        attached.jobs_generation = attached.jobs_generation.max(read_generation);
        let published_differs = self
            .live
            .state()
            .snapshot
            .runtime
            .background_jobs
            .as_ref()
            .is_none_or(|shown| !shown.same_states(&list));
        if Self::apply_background_jobs(&mut attached.view, list) || published_differs {
            self.publish_attached(attached, Some(read_generation))
                .await?;
        } else {
            self.live.acknowledge_background_jobs(read_generation);
        }
        Ok(())
    }

    async fn follow(
        &self,
        mut attached: Attached,
    ) -> Result<std::convert::Infallible, Interruption> {
        let mut jobs =
            BackgroundJobReader::new(self.context.client.clone(), Arc::clone(&self.live));
        jobs.request();
        self.publish_attached(&mut attached, None).await?;
        let transcript_len = |attached: &Attached| attached.view.snapshot().transcript.items.len();
        let first_len = transcript_len(&attached);
        let mut next_job_check = Instant::now() + JOB_CHECK_INTERVAL;
        let mut next_metadata_check = Instant::now() + Duration::from_secs(2);
        loop {
            if transcript_len(&attached) > first_len + MAX_COLLECTED_ITEMS {
                return Err(Interruption::Grown);
            }
            let deadline = attached
                .view
                .next_streaming_presentation_deadline(std::time::Instant::now());
            let jobs_run = self.jobs_running(&attached);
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
                    self.publish_attached(&mut attached, None).await?;
                    continue;
                }
                (read_generation, list) = jobs.finish(), if jobs.is_in_flight() => {
                    next_job_check = Instant::now() + JOB_CHECK_INTERVAL;
                    self.finish_background_job_read(
                        &mut attached,
                        &mut jobs,
                        read_generation,
                        list,
                    )
                    .await?;
                    continue;
                }
                () = tokio::time::sleep_until(next_job_check), if jobs_run && !jobs.is_in_flight() => {
                    next_job_check = Instant::now() + JOB_CHECK_INTERVAL;
                    jobs.poll();
                    continue;
                }
                () = self.live.jobs_refresh.notified() => {
                    jobs.request();
                    continue;
                }
                () = tokio::time::sleep_until(next_metadata_check) => {
                    next_metadata_check = Instant::now() + Duration::from_secs(2);
                    if self.refresh_runtime_selection(&mut attached).await {
                        self.publish_attached(&mut attached, None).await?;
                    }
                    continue;
                }
                () = self.live.refresh.notified() => {
                    jobs.request();
                    let _ = self.refresh_runtime_selection(&mut attached).await;
                    None
                }
            };
            if let Some(event) = event {
                let mut applied = self.apply(&mut attached.view, event).await?;
                // One update shows all that happened while the last one was prepared.
                for _ in 0..EVENT_BACKLOG {
                    let Ok(event) = attached.events.received.try_recv() else {
                        break;
                    };
                    let next = self.apply(&mut attached.view, event?).await?;
                    applied.changed |= next.changed;
                    applied.refresh_jobs |= next.refresh_jobs;
                }
                if applied.refresh_jobs {
                    jobs.request();
                }
                if !applied.changed {
                    continue;
                }
            }
            self.hydrate(&mut attached.view).await?;
            self.publish_attached(&mut attached, None).await?;
        }
    }

    /// Refresh authoritative runtime selection and session summary fields (such as `agent_id` and
    /// renamed `title`) that do not emit canonical session events on change.
    ///
    /// Returns `true` when title or selected agent changed since the last observation.
    async fn refresh_runtime_selection(&self, attached: &mut Attached) -> bool {
        let Ok(mut conn) = self
            .context
            .client
            .connect("bcode-hyperchad-live-runtime")
            .await
        else {
            return false;
        };
        let Ok(recent) = conn
            .attach_session_recent_with_input_history(self.live.session_id, 1)
            .await
        else {
            return false;
        };
        let title_changed = recent.session.title() != attached.history.session.title();
        attached.history.session = recent.session;
        let agent_changed =
            recent.runtime_selection.agent_id != attached.view.snapshot().runtime.agent_id;
        if let Some(agent_id) = recent.runtime_selection.agent_id {
            attached.view.set_agent_id(Some(agent_id));
        }
        title_changed || agent_changed
    }

    /// Apply a freshly read background-job list. Returns whether the page shows jobs differently
    /// now.
    fn apply_background_jobs(
        view: &mut SessionView,
        list: bcode_session_models::BackgroundJobList,
    ) -> bool {
        let shown = view.snapshot().revision;
        view.set_background_jobs(list);
        view.snapshot().revision != shown
    }

    /// Apply one event. Returns whether it concerns the page and whether it calls for reading
    /// the background jobs again.
    async fn apply(&self, view: &mut SessionView, event: Event) -> Result<Applied, Interruption> {
        let session_id = self.live.session_id;
        let event = match event {
            Event::Session(event) | Event::RuntimeWork(event) => {
                SessionWatchEvent::Durable(Box::new(event))
            }
            Event::SessionLive(event) => SessionWatchEvent::Live(Box::new(event)),
            Event::SessionViewResyncRequired {
                session_id: required,
            } if required == session_id => SessionWatchEvent::ResyncRequired,
            _ => return Ok(Applied::default()),
        };
        let refresh_jobs = matches!(
            &event,
            SessionWatchEvent::Durable(event)
                if bcode_session_view::background_jobs_need_refresh(&event.kind)
        );
        if apply_watched_event_hydrated(&self.context.client, view, session_id, event).await? {
            return Err(Interruption::MissedEvents);
        }
        Ok(Applied {
            changed: true,
            refresh_jobs,
        })
    }

    async fn publish_attached(
        &self,
        attached: &mut Attached,
        fresh_jobs_generation: Option<u64>,
    ) -> Result<(), ClientError> {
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
        let previous_state = self.live.state();
        let title_changed = previous_state.snapshot.title != snapshot.title;
        let controls_trigger_changed = !previous_state.loaded
            || previous_state.controls.is_none()
            || title_changed
            || previous_state.snapshot.runtime.provider_plugin_id
                != snapshot.runtime.provider_plugin_id
            || previous_state.snapshot.runtime.requested_model_id
                != snapshot.runtime.requested_model_id
            || previous_state.snapshot.runtime.effective_model_id
                != snapshot.runtime.effective_model_id
            || previous_state.snapshot.runtime.account_reference
                != snapshot.runtime.account_reference
            || previous_state.snapshot.runtime.external_auth_binding
                != snapshot.runtime.external_auth_binding
            || previous_state.snapshot.runtime.agent_id != snapshot.runtime.agent_id
            || previous_state.snapshot.runtime.reasoning_effort
                != snapshot.runtime.reasoning_effort
            || previous_state.snapshot.runtime.reasoning_summary
                != snapshot.runtime.reasoning_summary
            || previous_state.snapshot.runtime.active_turn_id.is_some()
                != snapshot.runtime.active_turn_id.is_some()
            || previous_state.snapshot.active_skills != snapshot.active_skills;
        let next_controls = if controls_trigger_changed {
            Some(Arc::new(
                crate::session_controls::load_session_controls(
                    &self.context.client,
                    self.live.session_id,
                    &snapshot,
                )
                .await,
            ))
        } else {
            previous_state.controls.clone()
        };
        let controls_changed = previous_state.loaded
            && (title_changed || previous_state.controls.as_deref() != next_controls.as_deref());
        let mut preserved_jobs = None;
        let changed = self
            .context
            .sessions
            .publish_with_revision(&self.live, |state, revision| {
                if let Some(read_generation) = fresh_jobs_generation {
                    let superseded = state
                        .seeded_jobs
                        .as_ref()
                        .is_some_and(|(generation, _)| *generation > read_generation);
                    if !superseded {
                        state.seeded_jobs = None;
                        state.jobs_revision = revision;
                    }
                }
                if let Some((generation, jobs)) = &state.seeded_jobs
                    && (snapshot.runtime.background_jobs.is_none()
                        || *generation > attached.jobs_generation)
                {
                    snapshot.runtime.background_jobs = Some(jobs.clone());
                    preserved_jobs = Some((*generation, jobs.clone()));
                }
                state.snapshot = Arc::new(snapshot);
                state.sessions = list.sessions.into();
                state.controls = next_controls;
                state.loaded = true;
            });
        if let Some((generation, jobs)) = preserved_jobs {
            attached.view.set_background_jobs(jobs);
            attached.jobs_generation = generation;
        }
        self.send_to_pages(changed, controls_changed);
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
        let changed = self.context.sessions.publish(&self.live, |state| {
            let snapshot = Arc::make_mut(&mut state.snapshot);
            snapshot.connection_status = status;
            snapshot.notice = notice;
        });
        self.send_to_pages(changed, false);
    }

    fn send_to_pages(&self, changed_requests: BTreeSet<RequestKind>, controls_changed: bool) {
        let Some(sender) = browser_update_sender(&self.context.renderer_tx) else {
            return;
        };
        sender.publish(ScopedSnapshotUpdate {
            scope: self.render_scope.clone(),
            changed_requests,
            controls_changed,
            state: self.live.state(),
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

    fn permission(id: &str) -> bcode_session_view_models::PermissionView {
        serde_json::from_value(serde_json::json!({
            "permission_id": id,
            "tool_call_id": "call",
            "resolved": false,
            "can_remember": false,
        }))
        .expect("permission")
    }

    #[test]
    fn a_page_gets_requests_only_in_place_of_outdated_ones_that_it_can_show() {
        let permissions = RequestKind::Permissions;
        let nothing = OutdatedRequests::Contents(Vec::new());
        let sessions = LiveSessions::default();
        let live = LiveSession::new(SessionId::new(), sessions.next_revision(), LEASE);
        let opened = SeenState {
            revision: live.began_at(),
            requests: ShownRequests::of(&live.state().snapshot),
        };
        let ask = |ids: &[&str]| {
            sessions.publish(&live, |state| {
                state.loaded = true;
                Arc::make_mut(&mut state.snapshot).permissions =
                    ids.iter().map(|id| permission(id)).collect();
            })
        };
        let seen = |state: &LiveState| SeenState {
            revision: state.revision,
            requests: state.requests(),
        };

        assert_eq!(ask(&[]), BTreeSet::new(), "open pages name what they show");
        let none = live.state();
        assert_eq!(none.outdated_requests(permissions, seen(&none)), nothing);

        sessions.publish(&live, |state| {
            Arc::make_mut(&mut state.snapshot).title = Some("changed".to_owned());
        });
        let renamed = live.state();
        assert!(renamed.revision > none.revision);
        assert_eq!(renamed.outdated_requests(permissions, seen(&none)), nothing);

        assert_eq!(ask(&["first"]), BTreeSet::from([permissions]));
        let first = live.state();
        assert_eq!(ask(&["first", "second"]), BTreeSet::from([permissions]));
        let second = live.state();
        // The page may have received the first change, and the second one too.
        assert_eq!(
            second.outdated_requests(permissions, seen(&renamed)),
            OutdatedRequests::Contents(vec![none.requests(), first.requests()])
        );
        assert_eq!(
            second.outdated_requests(permissions, seen(&first)),
            OutdatedRequests::Contents(vec![first.requests()])
        );
        assert_eq!(
            second.outdated_requests(permissions, seen(&second)),
            nothing
        );
        assert_eq!(
            second.outdated_requests(RequestKind::Interactions, seen(&none)),
            nothing
        );

        // So may a page that opened as the watch began and has not asked since.
        assert_eq!(
            second.outdated_requests(permissions, opened),
            OutdatedRequests::Contents(vec![opened.requests, first.requests()])
        );

        // Another watch of the same requests has other revisions, and the same names.
        let again = LiveSession::new(live.session_id, sessions.next_revision(), LEASE);
        // While its daemon is away, a page that asks still shows what it named.
        sessions.publish(&again, |_| {});
        let waiting = again.state().seen_after(seen(&first));
        assert_eq!(waiting, seen(&first));
        sessions.publish(&again, |state| {
            state.loaded = true;
            state.snapshot = Arc::clone(&second.snapshot);
        });
        let again = again.state();
        assert_eq!(again.outdated_requests(permissions, seen(&second)), nothing);
        // The page named the first request, and may have received the second one before its
        // connection dropped, or any other.
        assert_eq!(
            again.outdated_requests(permissions, waiting),
            OutdatedRequests::Unknown
        );
        assert_eq!(
            again.outdated_requests(RequestKind::Interactions, seen(&first)),
            nothing
        );
        assert_eq!(again.seen_after(waiting), seen(&again));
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

        tokio::time::sleep(LEASE + Duration::from_secs(1)).await;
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

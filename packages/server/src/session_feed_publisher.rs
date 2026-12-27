//! Publishes each owned session's feed (see `docs/daemon-dormancy.md`): its committed events
//! and an activity marker, so a client of any build can follow a session this daemon runs
//! without reading its database. The feed is a view; failing to write it never affects the
//! session.

use crate::ServerState;
use crate::turn_rounds::KeptRounds;
use bcode_session::SessionManager;
use bcode_session_feed::{ActivityMarker, FeedOwner, FeedUnreadable, FeedWriter};
use bcode_session_models::{SessionEvent, SessionId, WorkId};
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::broadcast::error::RecvError;
use tokio::time::MissedTickBehavior;

/// Sessions published at once; the least recently published is let go beyond this (its feed
/// stays, and the next event reopens it).
const MAX_OPEN_FEEDS: usize = 64;

/// How long after a failed write a feed is tried again, when no event of its session does so.
const RETRY_AFTER: Duration = Duration::from_secs(5);

/// Feeds marked incomplete at once, and the pause before the next ones, so that events are still
/// received meanwhile.
const MARKED_AT_ONCE: usize = 16;
const MARK_AFTER: Duration = Duration::from_millis(50);

pub fn start(state: &Arc<ServerState>, sessions_root: PathBuf) {
    let mut mutations = state.sessions.subscribe_mutations();
    let mut shutdown = state.subscribe_shutdown();
    let mut feeds = Feeds::new(
        state.sessions.clone(),
        Arc::clone(&state.kept_rounds),
        sessions_root,
        feed_owner(state),
    );
    tokio::spawn(async move {
        let mut retry = tokio::time::interval(RETRY_AFTER);
        retry.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let mut mark = tokio::time::interval(MARK_AFTER);
        mark.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                biased;
                _ = shutdown.recv() => break,
                _ = retry.tick(), if !feeds.unwritten.is_empty() => feeds.retry(),
                _ = mark.tick(), if !feeds.incomplete.is_empty() => feeds.mark_incomplete().await,
                received = mutations.recv() => match received {
                    Ok(committed) => feeds.publish(&committed.event).await,
                    // Events were committed but not seen here, of any session.
                    Err(RecvError::Lagged(_)) => feeds.lagged(),
                    Err(RecvError::Closed) => break,
                },
            }
        }
        feeds.release();
    });
}

fn feed_owner(state: &ServerState) -> FeedOwner {
    let status = &state.daemon_status;
    FeedOwner {
        build_fingerprint: status.build_fingerprint.clone(),
        artifact_id: status.artifact_id.as_ref().map(ToString::to_string),
        protocol_version: status.protocol_version,
        storage_writer_epoch: status.storage_writer_epoch,
        daemon_instance_id: Some(status.instance_id.clone()),
        pid: status.pid.unwrap_or_else(std::process::id),
    }
}

struct Feeds {
    sessions: SessionManager,
    /// Turns that wait since a restart. Their work is unfinished, but does not hold the session.
    kept_rounds: KeptRounds,
    sessions_root: PathBuf,
    owner: FeedOwner,
    /// Open feeds, with when each was last published to.
    open: BTreeMap<SessionId, (u64, FeedWriter)>,
    /// Published here before, and closed to stay within [`MAX_OPEN_FEEDS`].
    closed: BTreeSet<SessionId>,
    /// Feeds whose last write failed: they miss events, and their marker may be wrong.
    unwritten: BTreeSet<SessionId>,
    /// Feeds that may miss events and are still to be marked so.
    incomplete: BTreeSet<SessionId>,
    /// Whether any event was missed, so that a new feed may begin too late.
    missed_events: bool,
    clock: u64,
}

impl Feeds {
    const fn new(
        sessions: SessionManager,
        kept_rounds: KeptRounds,
        sessions_root: PathBuf,
        owner: FeedOwner,
    ) -> Self {
        Self {
            sessions,
            kept_rounds,
            sessions_root,
            owner,
            open: BTreeMap::new(),
            closed: BTreeSet::new(),
            unwritten: BTreeSet::new(),
            incomplete: BTreeSet::new(),
            missed_events: false,
            clock: 0,
        }
    }

    async fn publish(&mut self, event: &SessionEvent) {
        let session_id = event.session_id;
        // Another daemon may have owned the session, and published it, since the last event. A
        // feed that may miss events is opened again too, for a marker that is right; whether
        // events are missing before this one then shows by its sequence.
        if self.incomplete.remove(&session_id)
            || self
                .open
                .get(&session_id)
                .is_some_and(|(_, writer)| !writer.is_current())
        {
            self.open.remove(&session_id);
        }
        if !self.open.contains_key(&session_id) && self.is_superseded(event).await {
            self.forget(session_id);
            return;
        }
        let missed_events = self.missed_events;
        let published = self.writer(session_id).await.and_then(|writer| {
            // A new feed does not show by itself that earlier events are missing.
            if missed_events && writer.is_new() && event.sequence > 0 {
                writer.gap()?;
            }
            writer.publish(event)
        });
        self.written(session_id, published);
    }

    /// Whether another daemon took the session over and published it beyond `event`, which is
    /// only handled now. The feed is that daemon's, and has a gap where the event belongs.
    async fn is_superseded(&self, event: &SessionEvent) -> bool {
        let session_id = event.session_id;
        let owned_by_another =
            match bcode_session_feed::read_marker(&self.sessions_root, session_id) {
                Ok(marker) => marker.is_some_and(|marker| marker.owner != self.owner),
                Err(FeedUnreadable::NewerBuild) => true,
                Err(FeedUnreadable::Damaged) => false,
            };
        owned_by_another
            && !self.sessions.session_is_owned(session_id).await
            && bcode_session_feed::feed_reaches(&self.sessions_root, session_id, event.sequence)
    }

    /// Another daemon publishes the session now.
    fn forget(&mut self, session_id: SessionId) {
        self.open.remove(&session_id);
        self.closed.remove(&session_id);
        self.unwritten.remove(&session_id);
        self.incomplete.remove(&session_id);
    }

    /// Events of any session may be missing: every feed published here may miss some.
    fn lagged(&mut self) {
        self.missed_events = true;
        self.incomplete.extend(self.open.keys().chain(&self.closed));
    }

    fn retry(&mut self) {
        self.incomplete.extend(&self.unwritten);
    }

    /// Open some of the `incomplete` feeds again, for a marker that is right, and record a gap in
    /// each. Closed feeds of sessions that are idle are left as they are: whether they miss events
    /// shows by the sequence of the next one.
    async fn mark_incomplete(&mut self) {
        for _ in 0..MARKED_AT_ONCE {
            let Some(session_id) = self.incomplete.pop_first() else {
                break;
            };
            let published =
                self.open.remove(&session_id).is_some() || self.unwritten.contains(&session_id);
            if !self.sessions.session_is_owned(session_id).await {
                match self.own_marker(session_id) {
                    // Another daemon may own the session by now, and publish it.
                    None => {
                        self.forget(session_id);
                        continue;
                    }
                    Some(marker) if !published && !marker.busy => continue,
                    Some(_) => {}
                }
            }
            let marked = self.writer(session_id).await.and_then(FeedWriter::gap);
            self.written(session_id, marked);
        }
    }

    fn written(&mut self, session_id: SessionId, result: std::io::Result<()>) {
        if let Err(error) = result {
            tracing::debug!(target: "bcode_server::session_feed", %session_id, %error, "session feed write failed");
            self.open.remove(&session_id);
            self.unwritten.insert(session_id);
            self.missed_events = true;
        } else {
            self.unwritten.remove(&session_id);
        }
    }

    /// The open feed of `session_id`, opened now if it is not.
    async fn writer(&mut self, session_id: SessionId) -> std::io::Result<&mut FeedWriter> {
        self.clock += 1;
        if !self.open.contains_key(&session_id) {
            let running = self.running_work(session_id).await?;
            let writer =
                FeedWriter::open(&self.sessions_root, session_id, self.owner.clone(), running)?;
            if self.open.len() >= MAX_OPEN_FEEDS
                && let Some(oldest) = self
                    .open
                    .iter()
                    .min_by_key(|(_, (used, _))| *used)
                    .map(|(id, _)| *id)
            {
                // Dropped, not released: the session may still be running here.
                self.open.remove(&oldest);
                self.closed.insert(oldest);
            }
            self.closed.remove(&session_id);
            self.open.insert(session_id, (self.clock, writer));
        }
        let (used, writer) = self
            .open
            .get_mut(&session_id)
            .ok_or(std::io::ErrorKind::NotFound)?;
        *used = self.clock;
        Ok(writer)
    }

    /// The work running in the session now, which the events to come do not tell. It can be ahead
    /// of the events still to be published; publishing them ends at the same state.
    ///
    /// # Errors
    /// Returns an error when it cannot be read: a marker written then could be wrong.
    async fn running_work(&self, session_id: SessionId) -> std::io::Result<Vec<WorkId>> {
        // Running work holds the session, so one that is not held is not loaded to look, unless
        // its turn waits since a restart.
        let waits = self
            .kept_rounds
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains_key(&session_id);
        if !waits && !self.sessions.session_is_owned(session_id).await {
            return Ok(Vec::new());
        }
        let work = self
            .sessions
            .active_runtime_work(session_id)
            .await
            .map_err(std::io::Error::other)?;
        Ok(work.into_iter().map(|work| work.work_id).collect())
    }

    /// The session's marker, while it names this daemon.
    fn own_marker(&self, session_id: SessionId) -> Option<ActivityMarker> {
        bcode_session_feed::read_marker(&self.sessions_root, session_id)
            .ok()
            .flatten()
            .filter(|marker| marker.owner == self.owner)
    }

    /// The daemon is stopping: every feed it published says it no longer owns the session.
    fn release(mut self) {
        for (_, writer) in std::mem::take(&mut self.open).into_values() {
            let _ = writer.release();
        }
        for session_id in self.closed.union(&self.unwritten) {
            if self.own_marker(*session_id).is_some() {
                let _ = FeedWriter::open(&self.sessions_root, *session_id, self.owner.clone(), [])
                    .and_then(FeedWriter::release);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bcode_session_feed::{FeedFollower, FeedUpdate};
    use bcode_session_models::SessionEventKind;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn committed_events_reach_the_session_feed_with_its_owner() {
        let root = tempfile::tempdir().expect("session root");
        let sessions = bcode_session::SessionManager::persistent(root.path()).expect("sessions");
        let state = Arc::new(crate::tests::test_server_state(sessions));
        let sessions_root = state.sessions.store_root().expect("persistent root");
        start(&state, sessions_root.clone());
        let session = state
            .sessions
            .create_session(Some("published".to_owned()), root.path().to_path_buf())
            .await
            .expect("session");
        let mut follower = FeedFollower::open(&sessions_root, session.id, None).expect("follow");
        let mut seen_marker = false;
        let mut seen_event = false;
        while !(seen_marker && seen_event) {
            match tokio::time::timeout(Duration::from_secs(5), follower.next())
                .await
                .expect("published")
                .expect("watched")
            {
                FeedUpdate::Marker(marker) => {
                    assert_eq!(
                        marker.owner.build_fingerprint,
                        state.daemon_status.build_fingerprint
                    );
                    assert!(marker.owning);
                    seen_marker = true;
                }
                FeedUpdate::Event(event) => {
                    assert_eq!(event.session_id, session.id);
                    seen_event = true;
                }
                other => panic!("unexpected {other:?}"),
            }
        }
        state.request_shutdown();
        drop(state);
    }

    /// A session manager of one of several daemons on `root`, and its feeds.
    fn daemon(root: &std::path::Path, name: &str) -> (SessionManager, Feeds) {
        let sessions = SessionManager::persistent_lazy_with_metrics_and_lease_owner(
            root,
            bcode_metrics::MetricsRegistry::disabled(),
            bcode_session::lease::SessionLeaseOwnerContext {
                build_fingerprint: Some(name.to_owned()),
                daemon_instance_id: Some(name.to_owned()),
                ..Default::default()
            },
        );
        let owner = FeedOwner {
            build_fingerprint: name.to_owned(),
            artifact_id: None,
            protocol_version: 1,
            storage_writer_epoch: None,
            daemon_instance_id: Some(name.to_owned()),
            pid: std::process::id(),
        };
        let feeds = Feeds::new(
            sessions.clone(),
            KeptRounds::default(),
            root.to_path_buf(),
            owner,
        );
        (sessions, feeds)
    }

    fn work(id: &str) -> SessionEventKind {
        SessionEventKind::RuntimeWorkStarted {
            work_id: WorkId::new(id),
            kind: bcode_session_models::RuntimeWorkKind::ModelTurn,
            label: format!("model turn {id}"),
            tool_call_id: None,
            plugin_id: None,
            service_interface: None,
            operation: None,
            parent_work_id: None,
            started_at_ms: Some(1),
            cancellable: true,
        }
    }

    fn finished(id: &str) -> SessionEventKind {
        SessionEventKind::RuntimeWorkFinished {
            work_id: WorkId::new(id),
            status: bcode_session_models::RuntimeWorkStatus::Completed,
            finished_at_ms: Some(2),
            message: None,
        }
    }

    fn renamed() -> SessionEventKind {
        SessionEventKind::SessionRenamed {
            name: Some("renamed".to_owned()),
        }
    }

    /// Commit an event, and publish it as `start` would unless it is `missed`.
    async fn commit(
        (sessions, feeds): &mut (SessionManager, Feeds),
        session: SessionId,
        kind: SessionEventKind,
        missed: bool,
    ) {
        let event = sessions.append_event(session, kind).await.expect("commit");
        if !missed {
            feeds.publish(&event).await;
        }
    }

    /// A session of `daemon` with work running, which holds the session as work does.
    async fn busy_session(
        daemon: &mut (SessionManager, Feeds),
    ) -> (SessionId, bcode_session::SessionOwnershipGuard) {
        let session = daemon
            .0
            .create_session(None, std::env::temp_dir())
            .await
            .expect("session")
            .id;
        let held = daemon
            .0
            .acquire_session_ownership(session, bcode_session::SessionOwnershipKind::RuntimeWork)
            .await
            .expect("held");
        commit(daemon, session, work("running"), false).await;
        (session, held)
    }

    /// Wait until `sessions` let go of a session that nothing holds any more.
    async fn released(sessions: &SessionManager, session: SessionId) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while sessions.session_is_owned(session).await {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("released");
    }

    fn marker(root: &std::path::Path, session: SessionId) -> bcode_session_feed::ActivityMarker {
        bcode_session_feed::read_marker(root, session)
            .expect("readable")
            .expect("published")
    }

    /// How many gaps a follower of the whole feed meets.
    async fn gaps(root: &std::path::Path, session: SessionId) -> usize {
        let mut follower = FeedFollower::open(root, session, None).expect("follow");
        let mut gaps = 0;
        while let Ok(update) =
            tokio::time::timeout(Duration::from_millis(100), follower.next()).await
        {
            gaps += usize::from(update.expect("watched") == FeedUpdate::Gap);
        }
        gaps
    }

    #[tokio::test]
    async fn a_running_session_stays_busy_when_its_feed_is_closed_and_opened_again() {
        let root = tempfile::tempdir().expect("root");
        let mut daemon = daemon(root.path(), "a");
        let (session, _held) = busy_session(&mut daemon).await;
        for _ in 0..MAX_OPEN_FEEDS {
            let other = SessionEvent {
                session_id: SessionId::new(),
                sequence: 0,
                kind: renamed(),
                schema_version: bcode_session_models::CURRENT_SESSION_EVENT_SCHEMA_VERSION,
                timestamp_ms: 0,
                provenance: None,
            };
            daemon.1.publish(&other).await;
        }
        assert!(
            !daemon.1.open.contains_key(&session),
            "closed for the others"
        );
        assert!(marker(root.path(), session).busy);
        commit(&mut daemon, session, renamed(), false).await;
        assert!(marker(root.path(), session).busy);
        assert_eq!(gaps(root.path(), session).await, 0, "nothing was missed");
        commit(&mut daemon, session, finished("running"), false).await;
        assert!(!marker(root.path(), session).busy);
        // A daemon that stops gives up the feeds it closed before, too.
        daemon.1.open.clear();
        daemon.1.closed.insert(session);
        daemon.1.release();
        assert!(!marker(root.path(), session).owning);
    }

    #[tokio::test]
    async fn a_turn_that_waits_since_a_restart_stays_busy_when_its_feed_is_opened_again() {
        let root = tempfile::tempdir().expect("root");
        let mut daemon = daemon(root.path(), "a");
        let (session, held) = busy_session(&mut daemon).await;
        let kept = Arc::clone(&daemon.1.kept_rounds);
        kept.lock()
            .expect("kept rounds")
            .insert(session, "running".to_owned());
        let event = daemon
            .0
            .append_event(session, renamed())
            .await
            .expect("commit");
        drop(held);
        released(&daemon.0, session).await;
        daemon.1.open.clear();
        daemon.1.publish(&event).await;
        assert!(marker(root.path(), session).busy);
        kept.lock().expect("kept rounds").clear();
        commit(&mut daemon, session, finished("running"), false).await;
        assert!(!marker(root.path(), session).busy);
    }

    #[tokio::test]
    async fn a_feed_that_could_not_be_written_shows_a_gap_and_the_present_state() {
        let root = tempfile::tempdir().expect("root");
        let mut daemon = daemon(root.path(), "a");
        let (session, _held) = busy_session(&mut daemon).await;
        // The feed cannot be opened while a directory is in the place of its events.
        let events = bcode_session_feed::feed_dir(root.path(), session).join("events.jsonl");
        let aside = events.with_extension("aside");
        std::fs::rename(&events, &aside).expect("move aside");
        std::fs::create_dir(&events).expect("obstacle");
        commit(&mut daemon, session, finished("running"), false).await;
        assert!(daemon.1.unwritten.contains(&session));
        std::fs::remove_dir(&events).expect("remove obstacle");
        std::fs::rename(&aside, &events).expect("move back");
        daemon.1.retry();
        daemon.1.mark_incomplete().await;
        assert_eq!(daemon.1.unwritten, BTreeSet::new());
        assert!(!marker(root.path(), session).busy);
        assert_eq!(gaps(root.path(), session).await, 1);
    }

    #[tokio::test]
    async fn a_marker_is_not_written_while_the_running_work_cannot_be_read() {
        use switchy::database::query::FilterableQuery as _;
        let root = tempfile::tempdir().expect("root");
        let mut daemon = daemon(root.path(), "a");
        let (session, _held) = busy_session(&mut daemon).await;
        let late = daemon
            .0
            .append_event(session, renamed())
            .await
            .expect("commit");
        let checkpoint = async |sequence: i64| {
            let db =
                bcode_session::db::SessionDb::open_existing_turso_in_root(session, root.path())
                    .await
                    .expect("database");
            db.database()
                .update("projection_checkpoints")
                .value("last_event_seq", sequence)
                .where_eq("projection_name", "runtime_work")
                .execute(db.database())
                .await
                .expect("checkpoint");
            db.close().await.expect("close");
        };
        checkpoint(0).await;
        daemon.1.open.clear();
        daemon.1.publish(&late).await;
        assert!(daemon.1.unwritten.contains(&session));
        assert!(marker(root.path(), session).busy);
        checkpoint(i64::try_from(late.sequence).expect("sequence")).await;
        daemon.1.retry();
        daemon.1.mark_incomplete().await;
        assert_eq!(daemon.1.unwritten, BTreeSet::new());
        assert!(marker(root.path(), session).busy);
        assert_eq!(gaps(root.path(), session).await, 1);
    }

    #[tokio::test]
    async fn events_missed_by_a_lagging_publisher_leave_a_gap_in_every_feed() {
        let root = tempfile::tempdir().expect("root");
        let mut daemon = daemon(root.path(), "a");
        let (open, _open) = busy_session(&mut daemon).await;
        let (closed, _closed) = busy_session(&mut daemon).await;
        daemon.1.open.remove(&closed);
        daemon.1.closed.insert(closed);
        let new = daemon
            .0
            .create_session(None, std::env::temp_dir())
            .await
            .expect("session")
            .id;
        for session in [open, closed] {
            commit(&mut daemon, session, finished("running"), true).await;
        }
        // One that is idle, and one whose next event comes before it was marked.
        let (idle, held) = busy_session(&mut daemon).await;
        commit(&mut daemon, idle, finished("running"), false).await;
        drop(held);
        released(&daemon.0, idle).await;
        let (next, _next) = busy_session(&mut daemon).await;
        daemon.1.open.remove(&idle);
        daemon.1.closed.insert(idle);
        commit(&mut daemon, next, finished("running"), true).await;
        daemon.1.lagged();
        commit(&mut daemon, next, renamed(), false).await;
        daemon.1.mark_incomplete().await;
        assert_eq!(daemon.1.incomplete, BTreeSet::new());
        assert_eq!(gaps(root.path(), idle).await, 0, "nothing was missed");
        assert!(!marker(root.path(), next).busy);
        assert_eq!(gaps(root.path(), next).await, 1);
        for session in [open, closed] {
            assert!(!marker(root.path(), session).busy);
            assert_eq!(gaps(root.path(), session).await, 1);
        }
        // Its first event was missed, before it had a feed.
        commit(&mut daemon, new, renamed(), false).await;
        assert_eq!(gaps(root.path(), new).await, 1);
    }

    #[tokio::test]
    async fn the_next_daemon_shows_what_still_runs_and_that_it_missed_events() {
        let root = tempfile::tempdir().expect("root");
        let mut first = daemon(root.path(), "a");
        let mut second = daemon(root.path(), "b");
        let (session, held) = busy_session(&mut first).await;
        let late = first
            .0
            .append_event(session, renamed())
            .await
            .expect("commit");
        drop(held);
        released(&first.0, session).await;
        let held = second
            .0
            .acquire_session_ownership(session, bcode_session::SessionOwnershipKind::RuntimeWork)
            .await
            .expect("held by the second daemon");
        commit(&mut second, session, renamed(), false).await;
        let shown = marker(root.path(), session);
        assert!(shown.busy);
        assert_eq!(shown.owner.build_fingerprint, "b");
        assert_eq!(gaps(root.path(), session).await, 1);
        // The first daemon publishes late, lags and stops without touching what is not its own.
        first.1.publish(&late).await;
        assert_eq!(marker(root.path(), session), shown);
        first.1.lagged();
        first.1.mark_incomplete().await;
        first.1.release();
        assert_eq!(marker(root.path(), session), shown);
        assert_eq!(gaps(root.path(), session).await, 1);
        drop(held);
    }
}

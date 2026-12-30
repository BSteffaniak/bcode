//! Daemon-owned native observation ingestion for attached interactive clients.
//!
//! An attached client asks once; the daemon then drives the existing attachment poll in a
//! loop, asking adapters to hold each page until native output arrives. Committed pages reach
//! clients through their ordinary session event subscription, so clients never poll.
//!
//! There is one watch per session. The request may arrive on a short-lived connection, so
//! every page is re-admitted as an interactive client attached to the session, falling back
//! to the requesting client while it remains connected. The watch ends when no such client
//! remains or the owner generation changes, except that a session whose native work is still
//! running when its last client leaves, or when none of its clients may observe it (one that works
//! in another directory may not), is observed by the daemon itself, with no client and no
//! credentials, until that work ends (see `docs/daemon-dormancy.md`). Otherwise nothing would
//! record that it ended, and the session would look busy forever. When the watch ends with no
//! client and no live native work, the daemon releases the session's native transport, so an
//! idle native process never outlives its last client; reopening the session resumes it.
//!
//! What the host decided about a native approval, by the agent's policy or a permission bypass, is
//! recorded with the page that raised it. The watch delivers it after that page whether or not a
//! client is attached, or the agent would wait for an answer that nobody is asked for.
//!
//! A managed child that a parent session's tool call opened or continued (`harness.delegate`,
//! `harness.continue`) usually has no attached client, yet it must keep running in the
//! background: its native output, its approvals and its bridged Bcode tool calls are processed
//! only while it is observed. The daemon therefore watches such a child itself until its native
//! work settles. The idle transport is kept, so the parent can continue the child; a client
//! attaching to the child replaces the delegated watch with its own.
#[cfg(test)]
#[path = "observation_watch_tests.rs"]
mod tests;

use super::ManagedHarnessError;
use crate::ServerState;
use bcode_agent_runtime::CancellationToken;
use bcode_plugin_sdk::managed_session::ManagedSessionPollRequest;
use bcode_session_models::{ClientId, SessionId};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

/// Adapter hold for one page; bounded below the harness transport call deadline.
const WATCH_WAIT_MILLIS: u32 = 20_000;
/// Sessions that may hold a long adapter wait at once. Each wait occupies a shared plugin
/// invocation slot, so excess watches fall back to short, backed-off pages.
const MAX_LONG_WAITS: usize = 16;
/// How long a client whose page was refused is passed over before it is asked again.
const REFUSED_RETRY: Duration = Duration::from_secs(30);
/// Live watches across all sessions and clients.
const MAX_WATCHES: usize = 256;
const MIN_IDLE_BACKOFF: Duration = Duration::from_millis(50);
const MAX_IDLE_BACKOFF: Duration = Duration::from_millis(500);
const MIN_FAILURE_BACKOFF: Duration = Duration::from_millis(250);
const MAX_FAILURE_BACKOFF: Duration = Duration::from_secs(5);
/// While a page keeps failing, warn on the first failure and then once per this many, so a
/// session whose native output cannot be recorded is visible without flooding the log.
const FAILURE_WARN_INTERVAL: u32 = 20;
/// Pages that fail in a row before the session reports that it is not being recorded. A
/// single failure is usually mended by the next page.
const REPORTED_FAILURES: u32 = 3;

type WatchKey = SessionId;

/// Sessions whose native output this daemon tries to record and cannot, with the reason.
///
/// While a session is in here its recorded history and activity are out of date, and a request
/// its native agent waits on may be missing, so its activity reports the failure.
#[derive(Debug, Default)]
pub struct ObservationFailures(Mutex<BTreeMap<SessionId, ManagedHarnessError>>);

impl ObservationFailures {
    /// What to tell the user about `session_id`, when its native output is not being recorded.
    pub(crate) fn issue(&self, session_id: SessionId) -> Option<String> {
        let error = *self.0.lock().ok()?.get(&session_id)?;
        Some(format!(
            "{session_id}: the native agent's output is not being recorded ({error}); what it \
             does and asks for may be missing here"
        ))
    }

    /// Replace the session's failure; whether that changed anything.
    fn set(&self, session_id: SessionId, failure: Option<ManagedHarnessError>) -> bool {
        let Ok(mut failures) = self.0.lock() else {
            return false;
        };
        let previous = match failure {
            Some(error) => failures.insert(session_id, error),
            None => failures.remove(&session_id),
        };
        drop(failures);
        previous != failure
    }
}

/// Record whether the session's native output is being recorded, and refresh its activity.
fn report(
    state: &Weak<ServerState>,
    query: &ManagedSessionPollRequest,
    failure: Option<ManagedHarnessError>,
) {
    let session_id = SessionId::from(query.session_id);
    if let Some(live) = state.upgrade()
        && live.observation_failures.set(session_id, failure)
    {
        live.activity_changes.for_session(session_id).notify();
    }
}

/// Report the failure that ended a watch. A changed owner is not one: whoever owns the session
/// now records it.
fn report_stopped(
    state: &Weak<ServerState>,
    query: &ManagedSessionPollRequest,
    error: ManagedHarnessError,
) {
    report(
        state,
        query,
        (error != ManagedHarnessError::StaleOwner).then_some(error),
    );
}

struct Watch {
    generation: u64,
    cancellation: CancellationToken,
    /// Driven for a delegating parent rather than an attached client.
    delegated: bool,
}

/// Live attachment watches, one per session.
pub struct ObservationWatches {
    live: Arc<Mutex<BTreeMap<WatchKey, Arc<Watch>>>>,
    long_waits: Arc<tokio::sync::Semaphore>,
}

impl Default for ObservationWatches {
    fn default() -> Self {
        Self {
            live: Arc::default(),
            long_waits: Arc::new(tokio::sync::Semaphore::new(MAX_LONG_WAITS)),
        }
    }
}

impl ObservationWatches {
    /// Start (or keep) the session's watch. A repeated request for the same generation is
    /// idempotent, whichever attached client sends it; a new generation replaces the watch.
    pub fn start(
        &self,
        state: Weak<ServerState>,
        client: ClientId,
        query: ManagedSessionPollRequest,
    ) {
        let key = SessionId::from(query.session_id);
        let watch = {
            let Ok(mut live) = self.live.lock() else {
                return;
            };
            if let Some(existing) = live.get(&key) {
                // An attached client takes over from the daemon's delegated watch.
                if existing.generation == query.generation
                    && !existing.cancellation.is_cancelled()
                    && !existing.delegated
                {
                    return;
                }
                existing.cancellation.cancel();
            }
            if !live.contains_key(&key) && live.len() >= MAX_WATCHES {
                tracing::warn!(target: "bcode_server::harness", category = "capacity", "managed observation watch rejected");
                return;
            }
            let watch = Arc::new(Watch {
                generation: query.generation,
                cancellation: CancellationToken::new(),
                delegated: false,
            });
            live.insert(key, Arc::clone(&watch));
            watch
        };
        let live = Arc::clone(&self.live);
        let long_waits = Arc::clone(&self.long_waits);
        tokio::spawn(async move {
            let stopped = drive(&state, client, &query, &watch, &long_waits).await;
            tracing::debug!(target: "bcode_server::harness", category = stopped, "managed observation watch stopped");
            if let Ok(mut live) = live.lock()
                && live
                    .get(&key)
                    .is_some_and(|current| Arc::ptr_eq(current, &watch))
            {
                live.remove(&key);
            }
        });
    }

    /// Watch `query`'s session, a managed child that its parent's tool call just opened or
    /// continued, until its native work settles. Any live watch of the session (an attached
    /// client's, or an earlier delegated one) is kept.
    pub fn start_delegated(&self, state: Weak<ServerState>, query: ManagedSessionPollRequest) {
        let key = SessionId::from(query.session_id);
        let watch = {
            let Ok(mut live) = self.live.lock() else {
                return;
            };
            if live.get(&key).is_some_and(|existing| {
                existing.generation == query.generation && !existing.cancellation.is_cancelled()
            }) {
                return;
            }
            if let Some(existing) = live.get(&key) {
                existing.cancellation.cancel();
            }
            if !live.contains_key(&key) && live.len() >= MAX_WATCHES {
                tracing::warn!(target: "bcode_server::harness", category = "capacity", "delegated observation watch rejected");
                return;
            }
            let watch = Arc::new(Watch {
                generation: query.generation,
                cancellation: CancellationToken::new(),
                delegated: true,
            });
            live.insert(key, Arc::clone(&watch));
            watch
        };
        let live = Arc::clone(&self.live);
        let long_waits = Arc::clone(&self.long_waits);
        tokio::spawn(async move {
            let stopped = drive_delegated(&state, &query, &watch, &long_waits).await;
            tracing::debug!(target: "bcode_server::harness", category = stopped, "delegated observation watch stopped");
            if let Ok(mut live) = live.lock()
                && live
                    .get(&key)
                    .is_some_and(|current| Arc::ptr_eq(current, &watch))
            {
                live.remove(&key);
            }
        });
    }

    /// Stop every watch. In-flight pages finish and commit; no new page starts.
    pub fn shutdown(&self) {
        if let Ok(mut live) = self.live.lock() {
            for watch in std::mem::take(&mut *live).into_values() {
                watch.cancellation.cancel();
            }
        }
    }
}

/// Whether a failed page ends the watch rather than being retried.
///
/// A conflict is retried: it says that this page did not fit what the adapter or the store
/// holds, which the next page can mend, while the native agent runs on and waits for answers.
const fn terminal(error: ManagedHarnessError) -> bool {
    matches!(
        error,
        ManagedHarnessError::StaleOwner
            | ManagedHarnessError::Invalid
            | ManagedHarnessError::Unsupported
    )
}

/// Delay before the next page: none after progress or a full adapter wait, growing backoff
/// after an empty page the adapter did not hold (adapters may ignore `wait_millis`).
pub(super) fn next_delay(progress: usize, waited: bool, previous: Duration) -> Duration {
    if progress > 0 || waited {
        Duration::ZERO
    } else {
        (previous * 2).clamp(MIN_IDLE_BACKOFF, MAX_IDLE_BACKOFF)
    }
}

/// Before a page: deliver what the host decided when it is due, such as an answer that could not be
/// delivered before. How long the adapter may hold the page: shorter while an answer still waits,
/// so that an idle native agent does not keep the next attempt back.
async fn deliver_due(
    backend: &dyn crate::harness_dispatch::ManagedSessionBackend,
    session_id: SessionId,
) -> u32 {
    if backend.answer_due(session_id) == Some(Duration::ZERO) {
        // A failure is logged by the backend, which keeps the answer.
        let _ = backend.apply_agent_policy(session_id).await;
    }
    let answer = backend
        .answer_due(session_id)
        .map(|due| due.max(super::native_approvals::MIN_RETRY));
    let silence = backend
        .silence_due(session_id)
        .map(|due| due.max(MIN_FAILURE_BACKOFF));
    answer
        .into_iter()
        .chain(silence)
        .min()
        .map_or(WATCH_WAIT_MILLIS, |due| {
            u32::try_from(due.as_millis())
                .map_or(WATCH_WAIT_MILLIS, |due| due.min(WATCH_WAIT_MILLIS))
        })
}

/// After a page: deliver what the host decided about the approvals in it, and for an admitted
/// client send input queued while the native agent was busy, also when the end of its turn got lost.
/// Then its parent is told what the page means. Whether any of the former happened.
async fn act_after_page(
    state: &Weak<ServerState>,
    backend: &dyn crate::harness_dispatch::ManagedSessionBackend,
    caller: Option<&crate::harness_dispatch::ManagedCaller>,
    session_id: SessionId,
) -> bool {
    let policy = backend
        .apply_agent_policy(session_id)
        .await
        .unwrap_or(false);
    let ended = backend.end_silent_turn(session_id).await.unwrap_or(false);
    let input = match caller {
        Some(caller) => backend
            .release_queued_input(caller, session_id)
            .await
            .unwrap_or(false),
        None => false,
    };
    tell_parent(state, session_id, caller.is_some()).await;
    policy || ended || input
}

/// Send what waited until the agent came to rest or got its answer. Tell the parent of a managed
/// child when its agent waits for an answer or is finished.
async fn tell_parent(state: &Weak<ServerState>, session_id: SessionId, attended: bool) {
    if let Some(live) = state.upgrade() {
        // What is sent to it now begins another turn, so it is not finished then.
        Box::pin(crate::harness_parent_notices::flush(&live, session_id)).await;
        crate::harness_wake::after_page(&live, session_id);
        Box::pin(crate::child_outcome_notifications::after_harness_page(
            &live, session_id, attended,
        ))
        .await;
    }
}

/// Who admits the next page of a session.
enum Observer {
    /// An attached client, or the one that asked for the watch.
    Client(ClientId),
    /// The daemon itself: no client is left, or the page of each was refused.
    Daemon { clients_refused: bool },
}

/// Clients whose page was refused, for example because they work in another directory. One of them
/// must not end the observation for the others.
#[derive(Default)]
struct Refused {
    clients: BTreeSet<ClientId>,
    /// When they are asked again, because what a client may do can change.
    retry_at: Option<Instant>,
}

impl Refused {
    fn add(&mut self, client: ClientId) {
        self.clients.insert(client);
        self.retry_at = Some(Instant::now() + REFUSED_RETRY);
    }

    async fn next_observer(
        &mut self,
        live: &ServerState,
        session_id: SessionId,
        preferred: ClientId,
    ) -> Observer {
        if self.retry_at.is_some_and(|at| Instant::now() >= at) {
            *self = Self::default();
        }
        if let Some(client) = live
            .managed_ingestion_caller(session_id, preferred, &self.clients)
            .await
        {
            return Observer::Client(client);
        }
        let anyone = live
            .managed_ingestion_caller(session_id, preferred, &BTreeSet::new())
            .await;
        Observer::Daemon {
            clients_refused: anyone.is_some(),
        }
    }
}

/// Nothing needs the native process any more: release it so it does not hold this daemon (or the
/// conversation) until the daemon stops. Reopening resumes it. Why the watch stops.
async fn release_idle(
    backend: &dyn crate::harness_dispatch::ManagedSessionBackend,
    query: &ManagedSessionPollRequest,
) -> &'static str {
    match backend
        .release_idle_transport(SessionId::from(query.session_id), query.generation)
        .await
    {
        Ok(true) => "released_idle",
        Ok(false) => "no_attached_client",
        Err(error) => {
            tracing::warn!(target: "bcode_server::harness", category = %error, "idle native transport was not released");
            "no_attached_client"
        }
    }
}

async fn drive(
    state: &Weak<ServerState>,
    client: ClientId,
    query: &ManagedSessionPollRequest,
    watch: &Watch,
    long_waits: &Arc<tokio::sync::Semaphore>,
) -> &'static str {
    let session_id = SessionId::from(query.session_id);
    let mut delay = Duration::ZERO;
    let mut consecutive_failures: u32 = 0;
    let mut refused = Refused::default();
    loop {
        if !delay.is_zero() {
            tokio::select! {
                biased;
                () = watch.cancellation.cancelled() => return "cancelled",
                () = tokio::time::sleep(delay) => {}
            }
        }
        if watch.cancellation.is_cancelled() {
            return "cancelled";
        }
        let Some(live) = state.upgrade() else {
            return "state_unavailable";
        };
        if live
            .shutdown_requested
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            return "shutdown";
        }
        let Some(backend) = live.managed_sessions.get().cloned() else {
            return "backend_unavailable";
        };
        let observer = refused.next_observer(&live, session_id, client).await;
        drop(live);
        let admitted = match observer {
            Observer::Client(client) => Some(client),
            Observer::Daemon { clients_refused } => {
                if !backend.native_session_busy(session_id) {
                    report(state, query, None);
                    tell_parent(state, session_id, clients_refused).await;
                    // An attached client keeps the native process, even one that is refused.
                    return if clients_refused {
                        "owner_or_caller_changed"
                    } else {
                        release_idle(backend.as_ref(), query).await
                    };
                }
                None
            }
        };
        tracing::trace!(target: "bcode_server::harness", requester = %client, admitted = ?admitted, "managed observation watch page");
        let caller = admitted.map(crate::harness_dispatch::ManagedCaller::Client);
        let hold = deliver_due(backend.as_ref(), session_id).await;
        let permit = Arc::clone(long_waits).try_acquire_owned().ok();
        let wait = if permit.is_some() { hold } else { 0 };
        let started = Instant::now();
        // Never abandon an in-flight page: the adapter may already have offered it, and the
        // canonical commit must complete before the next page acknowledges it.
        let result = match &caller {
            Some(caller) => backend.poll_observations(caller, query, wait).await,
            // No client that may: the daemon observes its own session.
            None => backend.poll_owned_observations(query, wait).await,
        };
        drop(permit);
        match result {
            Ok(progress) => {
                consecutive_failures = 0;
                report(state, query, None);
                let waited =
                    wait > 0 && started.elapsed() >= Duration::from_millis(u64::from(wait / 2));
                delay = next_delay(progress, waited, delay);
                if act_after_page(state, backend.as_ref(), caller.as_ref(), session_id).await {
                    delay = Duration::ZERO;
                }
            }
            Err(error) if terminal(error) => {
                // The client may have disconnected during the page, or may not observe the
                // session. Only the daemon's own page tells whether the owner changed.
                if error == ManagedHarnessError::StaleOwner
                    && let Some(admitted) = admitted
                {
                    refused.add(admitted);
                    delay = MIN_IDLE_BACKOFF;
                    continue;
                }
                tracing::warn!(target: "bcode_server::harness", category = %error, "managed observation watch stopped by a failed page");
                report_stopped(state, query, error);
                return "owner_or_caller_changed";
            }
            Err(error) => {
                if consecutive_failures.is_multiple_of(FAILURE_WARN_INTERVAL) {
                    tracing::warn!(target: "bcode_server::harness", category = %error, consecutive_failures = consecutive_failures + 1, "managed observation watch page failed; native output is not being recorded");
                }
                consecutive_failures = consecutive_failures.saturating_add(1);
                if consecutive_failures >= REPORTED_FAILURES {
                    report(state, query, Some(error));
                }
                delay = (delay * 2).clamp(MIN_FAILURE_BACKOFF, MAX_FAILURE_BACKOFF);
            }
        }
    }
}

/// Observe a delegated child as the daemon until its native work settles. The first page always
/// runs, so a submission whose busy evidence is not committed yet is still observed.
async fn drive_delegated(
    state: &Weak<ServerState>,
    query: &ManagedSessionPollRequest,
    watch: &Watch,
    long_waits: &Arc<tokio::sync::Semaphore>,
) -> &'static str {
    let mut delay = Duration::ZERO;
    let mut consecutive_failures: u32 = 0;
    let mut first = true;
    loop {
        if !delay.is_zero() {
            tokio::select! {
                biased;
                () = watch.cancellation.cancelled() => return "cancelled",
                () = tokio::time::sleep(delay) => {}
            }
        }
        if watch.cancellation.is_cancelled() {
            return "cancelled";
        }
        let Some(live) = state.upgrade() else {
            return "state_unavailable";
        };
        if live
            .shutdown_requested
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            return "shutdown";
        }
        let Some(backend) = live.managed_sessions.get().cloned() else {
            return "backend_unavailable";
        };
        drop(live);
        // The idle transport is kept: the parent continues the child through it.
        if !first && !backend.native_session_busy(SessionId::from(query.session_id)) {
            tell_parent(state, SessionId::from(query.session_id), false).await;
            return "settled";
        }
        first = false;
        let hold = deliver_due(backend.as_ref(), SessionId::from(query.session_id)).await;
        let permit = Arc::clone(long_waits).try_acquire_owned().ok();
        let wait = if permit.is_some() { hold } else { 0 };
        let started = Instant::now();
        let result = backend.poll_owned_observations(query, wait).await;
        drop(permit);
        match result {
            Ok(progress) => {
                consecutive_failures = 0;
                report(state, query, None);
                let waited =
                    wait > 0 && started.elapsed() >= Duration::from_millis(u64::from(wait / 2));
                delay = next_delay(progress, waited, delay);
                if act_after_page(
                    state,
                    backend.as_ref(),
                    None,
                    SessionId::from(query.session_id),
                )
                .await
                {
                    delay = Duration::ZERO;
                }
            }
            Err(error) if terminal(error) => {
                tracing::debug!(target: "bcode_server::harness", category = %error, "delegated observation watch stopped by a failed page");
                report_stopped(state, query, error);
                return "owner_changed";
            }
            Err(error) => {
                if consecutive_failures.is_multiple_of(FAILURE_WARN_INTERVAL) {
                    tracing::warn!(target: "bcode_server::harness", category = %error, consecutive_failures = consecutive_failures + 1, "delegated observation watch page failed; the child's native output is not being recorded");
                }
                consecutive_failures = consecutive_failures.saturating_add(1);
                if consecutive_failures >= REPORTED_FAILURES {
                    report(state, query, Some(error));
                }
                delay = (delay * 2).clamp(MIN_FAILURE_BACKOFF, MAX_FAILURE_BACKOFF);
            }
        }
    }
}

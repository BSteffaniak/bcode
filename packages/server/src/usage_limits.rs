//! Sessions whose sign-in reached its usage limit, and how they go on by themselves.
//!
//! A harness adapter reports that a usage limit ended a turn, with the time of the reset when the
//! harness tells it ([`HarnessUsageLimit`]). The session then waits: nothing runs in it, input that
//! was queued stays queued, and the daemon goes on with it once the limit was reset. It does so
//! once per wait. When the limit turns out to be reached still, the session waits again, longer
//! each time. Somebody can go on earlier, by a message or by asking for it, or cancel the wait.
//!
//! A wait is a small file in the session store's `usage-limits/` directory (beside the session
//! directories, which discovery ignores), so it outlives the daemon. A daemon goes on with a wait
//! only while it holds the file's lock, so one live daemon of a state location does. What was
//! already begun is written down before it is done: a daemon that ends in between leaves the
//! session at rest rather than giving its agent the same message twice.
//!
//! The daemon supplies a harness agent only while a client is attached (see
//! `docs/daemon-dormancy.md`), so it does not submit the message itself. The program that runs the
//! daemon says how ([`SessionContinuer`]). A server without one shows the wait and leaves it to
//! the user.
//!
//! Only sessions without a parent wait. A child's turn that ended is its parent's to look after.

use bcode_harness_models::{
    HarnessAuthBinding, HarnessExecutionEvent, HarnessObservation, HarnessObservationKind,
    HarnessUsageLimit,
};
use bcode_session_models::SessionId;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::future::Future;
use std::io::{Read as _, Seek as _, Write as _};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

const SECOND: u64 = 1_000;
const MINUTE: u64 = 60 * SECOND;
const HOUR: u64 = 60 * MINUTE;

/// Directory of the waits under the session store root.
const DIRECTORY: &str = "usage-limits";
/// Version of the files this build writes and reads.
const VERSION: u32 = 1;
/// Files examined in one look for waits of ended daemons, at most.
const MAX_SCANNED: usize = 4_096;
/// How long after the reset a session goes on at the earliest: clocks differ.
const MARGIN: u64 = 30 * SECOND;
/// Over how long the sessions of one reset are spread.
const SPREAD: u64 = MINUTE;
/// The least time between two sessions of one sign-in that go on.
const GAP: u64 = 15 * SECOND;
/// The waits when the reset is not known or the limit is still reached.
const GROWING: [u64; 5] = [
    5 * MINUTE,
    10 * MINUTE,
    20 * MINUTE,
    40 * MINUTE,
    60 * MINUTE,
];
/// A reset further away than this is not believed.
const FARTHEST_RESET: u64 = 35 * 24 * HOUR;
/// How long a limit without a known reset is shown when the session does not go on by itself.
const SHOWN_WITHOUT_RESET: u64 = 24 * HOUR;
/// How often a message that did not reach the agent is tried again.
const MAX_FAILURES: u32 = 10;
/// How often waits of ended daemons are looked for.
const LOOK_FOR_WAITS: u64 = MINUTE;
/// The longest sleep between two looks at the clock, which can jump while a computer sleeps.
const LONGEST_SLEEP: Duration = Duration::from_secs(30);

/// What an agent is told when its session goes on.
pub const GO_ON: &str = "The usage limit that stopped you should have reset by now. Programs \
that you started may have ended meanwhile. Go on with what you were doing. If all of it is done, \
just stop.";

/// What became of the message that lets a session go on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Continued {
    /// The agent has it.
    Delivered,
    /// Nobody can tell whether the agent has it, so it is not given again.
    Uncertain(String),
    /// The agent does not have it, for this reason.
    Failed(String),
}

/// Gives a message to the agent of a session and keeps the agent supplied, as an attached
/// client does.
pub trait SessionContinuer: Send + Sync {
    /// Give `text` to the agent of `session`, which works in `directory`.
    fn go_on(
        &self,
        session: SessionId,
        directory: PathBuf,
        text: &'static str,
    ) -> Pin<Box<dyn Future<Output = Continued> + Send>>;
}

/// A session that waits for its usage limit, as others see it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LimitWait {
    /// The session.
    pub session_id: SessionId,
    /// When the limit resets, if known.
    pub resets_at_ms: Option<u64>,
    /// When the session goes on by itself, if it does.
    pub continues_at_ms: Option<u64>,
    /// The harness's own name of the limit.
    pub window: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Phase {
    /// Nothing runs until `continue_at_ms`.
    Waiting,
    /// The message to go on is under way.
    Claimed,
    /// A turn runs that shows whether the limit was reset.
    Trying,
}

/// What a wait did before input came for its session.
#[derive(Debug, Clone, Copy)]
pub struct Interrupted(Phase);

/// One wait, as stored.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    version: u32,
    session_id: SessionId,
    /// Whose limit it is. Names no secret.
    sign_in: String,
    phase: Phase,
    reached_at_ms: u64,
    resets_at_ms: Option<u64>,
    window: Option<String>,
    /// Absent when the session does not go on by itself.
    continue_at_ms: Option<u64>,
    /// How often the limit was still reached after going on.
    attempts: u32,
    /// How often the message did not reach the agent.
    failures: u32,
}

impl Record {
    /// When to go on, seen from `now`.
    fn schedule(&self, now: u64) -> u64 {
        let growing = |step: u32| {
            let step = usize::try_from(step).unwrap_or(usize::MAX);
            GROWING[step.min(GROWING.len() - 1)]
        };
        let begin = match self.resets_at_ms {
            Some(reset) if reset > now => {
                let again = self.attempts.checked_sub(1).map_or(0, growing);
                (reset + MARGIN).max(now + again)
            }
            _ => now + growing(self.attempts),
        };
        begin + spread(self.session_id)
    }

    /// Whether the wait is only shown, and nothing is left to show.
    const fn is_over(&self, now: u64) -> bool {
        let end = match self.resets_at_ms {
            Some(reset) => reset,
            None => self.reached_at_ms + SHOWN_WITHOUT_RESET,
        };
        matches!(self.phase, Phase::Waiting) && self.continue_at_ms.is_none() && end <= now
    }
}

/// A session's own share of [`SPREAD`], always the same.
fn spread(session: SessionId) -> u64 {
    let sum = session.to_string().bytes().fold(0_u64, |sum, byte| {
        sum.wrapping_mul(31).wrapping_add(u64::from(byte))
    });
    sum % SPREAD
}

fn believable(reset: Option<u64>, now: u64) -> Option<u64> {
    reset.filter(|reset| *reset <= now.saturating_add(FARTHEST_RESET))
}

/// The file of a wait, locked while this daemon looks after it.
#[derive(Debug)]
struct Stored {
    path: PathBuf,
    file: std::fs::File,
}

impl Stored {
    fn create(directory: &Path, session: SessionId) -> std::io::Result<Self> {
        std::fs::create_dir_all(directory)?;
        let path = directory.join(format!("{session}.json"));
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)?;
        file.try_lock().map_err(std::io::Error::other)?;
        Ok(Self { path, file })
    }

    fn write(&mut self, record: &Record) -> std::io::Result<()> {
        let bytes = serde_json::to_vec(record).map_err(std::io::Error::other)?;
        self.file.set_len(0)?;
        self.file.rewind()?;
        self.file.write_all(&bytes)?;
        self.file.sync_all()
    }

    /// Lock and read the wait at `path`; `None` when a live daemon holds it, or when it cannot be
    /// read or is of another version (left as it is).
    fn take_over(path: PathBuf) -> Option<(Self, Record)> {
        let mut file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .ok()?;
        file.try_lock().ok()?;
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes).ok()?;
        let record = serde_json::from_slice::<Record>(&bytes)
            .ok()
            .filter(|record| record.version == VERSION)?;
        Some((Self { path, file }, record))
    }

    fn remove(self) {
        let _ = std::fs::remove_file(&self.path);
        drop(self.file);
    }
}

#[derive(Debug)]
struct Entry {
    record: Record,
    /// Absent without a store, or when the file could not be written: the wait then ends with
    /// this daemon.
    stored: Option<Stored>,
}

impl Entry {
    fn save(&mut self) {
        if let Some(stored) = &mut self.stored
            && let Err(error) = stored.write(&self.record)
        {
            tracing::warn!(session = %self.record.session_id, %error, "wait for a usage limit not stored");
        }
    }
}

#[derive(Debug, Default)]
struct Inner {
    directory: Option<PathBuf>,
    /// Whether sessions go on by themselves.
    continues: bool,
    entries: BTreeMap<SessionId, Entry>,
    /// When a session last went on, by sign-in.
    last_start: BTreeMap<String, u64>,
}

impl Inner {
    fn remove(&mut self, session: SessionId) -> bool {
        let Some(entry) = self.entries.remove(&session) else {
            return false;
        };
        if let Some(stored) = entry.stored {
            stored.remove();
        }
        true
    }
}

/// The sessions of this daemon that wait for a usage limit.
#[derive(Debug, Default)]
pub struct UsageLimits {
    inner: Mutex<Inner>,
    changed: tokio::sync::Notify,
}

impl UsageLimits {
    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Keep the waits under `store_root`, and say whether sessions go on by themselves.
    pub fn configure(&self, store_root: Option<PathBuf>, continues: bool) {
        let mut inner = self.lock();
        inner.directory = store_root.map(|root| root.join(DIRECTORY));
        inner.continues = continues;
    }

    /// Advance from the committed observations of one page.
    pub fn observed(
        &self,
        session: SessionId,
        sign_in: &HarnessAuthBinding,
        observations: &[HarnessObservation],
        now: u64,
    ) {
        // Evidence of one turn's end can come in either order.
        if let Some(limit) = reached(observations) {
            self.reached(session, &sign_in_key(sign_in), limit, now);
        } else if observations.iter().any(|item| ends_turn(&item.kind)) {
            self.turn_ended(session);
        }
    }

    fn reached(&self, session: SessionId, sign_in: &str, limit: HarnessUsageLimit, now: u64) {
        let mut inner = self.lock();
        let continues = inner.continues;
        let resets_at_ms = believable(limit.resets_at_ms, now);
        let mut record = Record {
            version: VERSION,
            session_id: session,
            sign_in: sign_in.to_owned(),
            phase: Phase::Waiting,
            reached_at_ms: now,
            resets_at_ms,
            window: limit.window,
            continue_at_ms: None,
            attempts: 0,
            failures: 0,
        };
        let before = inner.entries.remove(&session);
        let mut stored = None;
        if let Some(before) = before {
            let earlier = before.record;
            stored = before.stored;
            // Going on before the known reset says nothing about how long to wait after it.
            let early = earlier.resets_at_ms.is_some_and(|reset| reset > now);
            record.attempts = if earlier.phase == Phase::Waiting || early {
                earlier.attempts
            } else {
                earlier.attempts.saturating_add(1)
            };
            if early && record.resets_at_ms.is_none() {
                record.resets_at_ms = earlier.resets_at_ms;
            }
        }
        if continues {
            record.continue_at_ms = Some(record.schedule(now));
        }
        if stored.is_none()
            && let Some(directory) = &inner.directory
        {
            stored = Stored::create(directory, session)
                .inspect_err(|error| {
                    tracing::warn!(%session, %error, "wait for a usage limit not stored");
                })
                .ok();
        }
        tracing::info!(%session, resets_at_ms = record.resets_at_ms, continue_at_ms = record.continue_at_ms, attempts = record.attempts, "session waits for its usage limit");
        let mut entry = Entry { record, stored };
        entry.save();
        inner.entries.insert(session, entry);
        drop(inner);
        self.changed.notify_waiters();
    }

    /// A turn ended without a limit.
    fn turn_ended(&self, session: SessionId) {
        let mut inner = self.lock();
        if inner
            .entries
            .get(&session)
            .is_some_and(|entry| entry.record.phase == Phase::Trying)
        {
            inner.remove(session);
        }
    }

    /// Input is about to reach the agent of `session`: it waits no longer. Returns what it did,
    /// for [`Self::turn_refused`].
    pub fn turn_begins(&self, session: SessionId) -> Option<Interrupted> {
        let mut inner = self.lock();
        let entry = inner.entries.get_mut(&session)?;
        let before = entry.record.phase;
        if before == Phase::Trying {
            return None;
        }
        entry.record.phase = Phase::Trying;
        entry.save();
        drop(inner);
        Some(Interrupted(before))
    }

    /// The input of [`Self::turn_begins`] did not reach the agent after all.
    pub fn turn_refused(&self, session: SessionId, before: Interrupted) {
        let mut inner = self.lock();
        if let Some(entry) = inner.entries.get_mut(&session)
            && entry.record.phase == Phase::Trying
        {
            entry.record.phase = before.0;
            entry.save();
        }
    }

    /// Go on with `session` now. Returns whether it waits and can go on by itself.
    pub fn go_on_now(&self, session: SessionId, now: u64) -> bool {
        let mut inner = self.lock();
        let can = inner.continues;
        let Some(entry) = inner
            .entries
            .get_mut(&session)
            .filter(|entry| can && entry.record.phase == Phase::Waiting)
        else {
            return false;
        };
        entry.record.continue_at_ms = Some(now);
        entry.save();
        drop(inner);
        self.changed.notify_waiters();
        true
    }

    /// Wait no longer, and do not go on. Returns whether `session` waited.
    pub fn cancel(&self, session: SessionId) -> bool {
        let mut inner = self.lock();
        inner
            .entries
            .get(&session)
            .is_some_and(|entry| entry.record.phase == Phase::Waiting)
            && inner.remove(session)
    }

    /// Forget a deleted session.
    pub fn forget(&self, session: SessionId) {
        self.lock().remove(session);
    }

    /// The wait of `session`, if it waits.
    #[must_use]
    pub fn waiting(&self, session: SessionId) -> Option<LimitWait> {
        self.lock()
            .entries
            .get(&session)
            .and_then(|entry| seen(&entry.record))
    }

    /// Every session that waits.
    #[must_use]
    pub fn all_waiting(&self) -> Vec<LimitWait> {
        self.lock()
            .entries
            .values()
            .filter_map(|entry| seen(&entry.record))
            .collect()
    }

    /// How many sessions this daemon still has to go on with.
    #[must_use]
    pub fn pending(&self) -> usize {
        self.lock()
            .entries
            .values()
            .filter(|entry| match entry.record.phase {
                Phase::Waiting => entry.record.continue_at_ms.is_some(),
                Phase::Claimed => true,
                Phase::Trying => false,
            })
            .count()
    }

    /// Look after the waits that no live daemon looks after.
    pub fn adopt(&self, now: u64) {
        let mut inner = self.lock();
        let Some(directory) = inner.directory.clone() else {
            return;
        };
        let Ok(files) = std::fs::read_dir(&directory) else {
            return;
        };
        let paths = files
            .flatten()
            .map(|file| file.path())
            .filter(|path| path.extension().is_some_and(|name| name == "json"))
            .take(MAX_SCANNED)
            .collect::<Vec<_>>();
        for path in paths {
            let Some((stored, mut record)) = Stored::take_over(path) else {
                continue;
            };
            if record.phase != Phase::Waiting {
                // Its message was under way, or its turn ran, when the daemon ended.
                stored.remove();
                continue;
            }
            let session = record.session_id;
            record.continue_at_ms = match (inner.continues, record.continue_at_ms) {
                (true, None) => Some(record.schedule(now)),
                (true, known) => known,
                (false, _) => None,
            };
            let mut entry = Entry {
                record,
                stored: Some(stored),
            };
            entry.save();
            inner.entries.insert(session, entry);
        }
    }

    /// The sessions to go on with at `now`, at most one of each sign-in. Each is given out once.
    pub fn due(&self, now: u64) -> Vec<SessionId> {
        let mut inner = self.lock();
        let over = inner
            .entries
            .iter()
            .filter(|(_, entry)| entry.record.is_over(now))
            .map(|(session, _)| *session)
            .collect::<Vec<_>>();
        for session in over {
            inner.remove(session);
        }
        let mut waiting = inner
            .entries
            .values()
            .filter(|entry| entry.record.phase == Phase::Waiting)
            .filter_map(|entry| {
                let at = entry.record.continue_at_ms.filter(|at| *at <= now)?;
                Some((at, entry.record.session_id, entry.record.sign_in.clone()))
            })
            .collect::<Vec<_>>();
        waiting.sort();
        let mut due = Vec::new();
        for (_, session, sign_in) in waiting {
            // A clock that was set back must not hold everything up.
            let recent = inner
                .last_start
                .get(&sign_in)
                .is_some_and(|last| *last <= now && now - *last < GAP);
            if recent {
                continue;
            }
            inner.last_start.insert(sign_in, now);
            if let Some(entry) = inner.entries.get_mut(&session) {
                entry.record.phase = Phase::Claimed;
                entry.save();
                due.push(session);
            }
        }
        inner.last_start.retain(|_, last| now.abs_diff(*last) < GAP);
        due
    }

    /// Record what became of the message for a session that [`Self::due`] gave out.
    fn continued(&self, session: SessionId, outcome: &Continued, now: u64) {
        let mut inner = self.lock();
        let Some(entry) = inner
            .entries
            .get_mut(&session)
            .filter(|entry| entry.record.phase == Phase::Claimed)
        else {
            return;
        };
        match outcome {
            Continued::Delivered => {
                tracing::info!(%session, "session goes on after its usage limit");
            }
            Continued::Uncertain(reason) => {
                tracing::warn!(%session, %reason, "it is not certain that the session goes on after its usage limit");
            }
            Continued::Failed(reason) => {
                tracing::warn!(%session, %reason, "session did not go on after its usage limit");
                entry.record.failures = entry.record.failures.saturating_add(1);
                if entry.record.failures >= MAX_FAILURES {
                    inner.remove(session);
                    return;
                }
                let step = usize::try_from(entry.record.failures - 1).unwrap_or(usize::MAX);
                entry.record.phase = Phase::Waiting;
                entry.record.continue_at_ms = Some(now + GROWING[step.min(GROWING.len() - 1)]);
                entry.save();
                drop(inner);
                return;
            }
        }
        entry.record.phase = Phase::Trying;
        entry.save();
        drop(inner);
    }

    /// How long nothing is due, seen from `now`.
    fn pause(&self, now: u64) -> Duration {
        let inner = self.lock();
        inner
            .entries
            .values()
            .filter(|entry| entry.record.phase == Phase::Waiting)
            .filter_map(|entry| {
                let at = entry.record.continue_at_ms?;
                let gap = inner
                    .last_start
                    .get(&entry.record.sign_in)
                    .map_or(0, |last| last + GAP);
                Some(at.max(gap).saturating_sub(now))
            })
            .min()
            .map_or(LONGEST_SLEEP, |wait| {
                Duration::from_millis(wait.max(SECOND)).min(LONGEST_SLEEP)
            })
    }
}

fn seen(record: &Record) -> Option<LimitWait> {
    (record.phase == Phase::Waiting).then(|| LimitWait {
        session_id: record.session_id,
        resets_at_ms: record.resets_at_ms,
        continues_at_ms: record.continue_at_ms,
        window: record.window.clone(),
    })
}

/// Sessions with the same key share their limits.
fn sign_in_key(binding: &HarnessAuthBinding) -> String {
    format!(
        "{}\n{}\n{}",
        binding.provider_id, binding.credential_namespace, binding.profile
    )
}

/// The usage limit that `observations` report, if they report one.
#[must_use]
pub fn reached(observations: &[HarnessObservation]) -> Option<HarnessUsageLimit> {
    observations
        .iter()
        .rev()
        .find_map(|item| HarnessUsageLimit::from_observation(&item.kind))
}

/// Settlement is left out: it can still come for the turn before.
const fn ends_turn(kind: &HarnessObservationKind) -> bool {
    matches!(
        kind,
        HarnessObservationKind::Result { .. }
            | HarnessObservationKind::NativeTurnTerminal { .. }
            | HarnessObservationKind::Execution {
                event: HarnessExecutionEvent::SubmissionTerminal { .. },
            }
    )
}

/// Go on with every session that is due at `now`. `directory` tells where a session works; one
/// that no longer exists is forgotten.
async fn go_on<D, F>(
    limits: &Arc<UsageLimits>,
    continuer: &Arc<dyn SessionContinuer>,
    directory: D,
    now: u64,
) -> Vec<tokio::task::JoinHandle<()>>
where
    D: Fn(SessionId) -> F + Send + Sync,
    F: Future<Output = Result<PathBuf, Missing>> + Send,
{
    let mut started = Vec::new();
    for session in limits.due(now) {
        let directory = match directory(session).await {
            Ok(directory) => directory,
            Err(Missing::Deleted) => {
                limits.forget(session);
                continue;
            }
            Err(Missing::Unknown(reason)) => {
                limits.continued(session, &Continued::Failed(reason), now);
                continue;
            }
        };
        let (limits, continuer) = (Arc::clone(limits), Arc::clone(continuer));
        started.push(tokio::spawn(async move {
            let outcome = continuer.go_on(session, directory, GO_ON).await;
            limits.continued(session, &outcome, now);
        }));
    }
    started
}

/// Why the directory of a session is not known.
enum Missing {
    Deleted,
    Unknown(String),
}

/// Look after the waits of this daemon until it stops.
pub fn start(state: &Arc<crate::ServerState>, continuer: Arc<dyn SessionContinuer>) {
    let limits = Arc::clone(&state.usage_limits);
    let state = Arc::downgrade(state);
    tokio::spawn(async move {
        let mut look_at = 0;
        loop {
            let changed = limits.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            let Some(state) = state.upgrade() else {
                break;
            };
            if state
                .shutdown_requested
                .load(std::sync::atomic::Ordering::SeqCst)
            {
                break;
            }
            let now = crate::current_unix_millis();
            if now >= look_at || look_at - now > LOOK_FOR_WAITS {
                look_at = now + LOOK_FOR_WAITS;
                limits.adopt(now);
            }
            let directory = |session| {
                let sessions = &state.sessions;
                async move {
                    match sessions.session_summary_non_owning(session).await {
                        Ok(summary) => Ok(summary.working_directory),
                        Err(bcode_session::SessionError::NotFound(_)) => Err(Missing::Deleted),
                        Err(error) => Err(Missing::Unknown(error.to_string())),
                    }
                }
            };
            drop(go_on(&limits, &continuer, directory, now).await);
            drop(state);
            tokio::select! {
                () = tokio::time::sleep(limits.pause(now)) => {}
                () = changed => {}
            }
        }
    });
}

#[cfg(test)]
#[path = "usage_limits_tests.rs"]
mod tests;

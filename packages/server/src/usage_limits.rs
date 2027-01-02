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
//! Another daemon, as of a newer build, may go on with the session meanwhile. So a wait remembers
//! how far the session's history was, and is dropped when the agent got a message since. The other
//! daemon shows the wait too, and leaves a file beside it when somebody cancels it there. The
//! message to go on has a submission ID that only counts while its claim does, so whoever cancels
//! or writes first wins.
//!
//! The daemon supplies a harness agent only while a client is attached (see
//! `docs/daemon-dormancy.md`), so it does not submit the message itself. The program that runs the
//! daemon says how ([`SessionContinuer`]). A server without one shows the wait and leaves it to
//! the user.
//!
//! A wait that ends without the session going on, since that is switched off, leaves a session that
//! the limit stopped ([`UsageLimits::all_stopped`]). It holds nothing back, and is kept until its
//! agent gets a message or some days passed, so that all such sessions can be told to go on at once.
//! So does a daemon that ends while the message to go on is under way, or before its turn ends.
//!
//! Whoever tells an agent to go on asks for a moment first ([`UsageLimits::next_start`]), since the
//! sessions of one sign-in start apart from each other however they start. The submission ID of
//! that message ([`ASKED_ID`]) counts only while the session is stopped by the limit, so that no
//! agent is told twice, or after somebody cancelled its wait.
//!
//! Only sessions without a parent wait. A child's turn that ended is its parent's to look after.
//!
//! Where a harness has several sign-ins, [`crate::sign_ins`] says for which of them a session waits.
//! When another one can take over, the wait is over after a moment ([`SETTLES`]), and the session goes
//! on in the same way.

use bcode_harness_models::{
    HarnessAuthBinding, HarnessExecutionEvent, HarnessObservation, HarnessObservationKind,
    HarnessUsageLimit,
};
use bcode_session_models::SessionId;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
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
/// How long after a reached limit a session goes on with another sign-in: its turn has to end first.
const SETTLES: u64 = 10 * SECOND;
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
/// How long a session that did not go on after its limit is remembered.
const STOPPED_KEPT: u64 = 7 * 24 * HOUR;
/// A turn that lasted this long did some work, so the limit had been reset.
const WORKED: u64 = 10 * MINUTE;
/// A reset that is at least this far away is worth waiting for, however often it was before.
const FAR_RESET: u64 = HOUR;
/// Begins the submission ID of each message to go on.
const GO_ON_ID: &str = "usage-limit-go-on:";
/// Begins the submission ID of a message by which somebody lets a stopped session go on.
pub const ASKED_ID: &str = "usage-limit-asked:";
/// How often waits of ended daemons are looked for.
const LOOK_FOR_WAITS: u64 = MINUTE;
/// The longest sleep between two looks at the clock, which can jump while a computer sleeps.
const LONGEST_SLEEP: Duration = Duration::from_secs(30);

/// What an agent is told when its session goes on.
pub const GO_ON: &str = "A usage limit stopped you, and you should be able to go on by now. Programs \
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
    /// Give `text` to the agent of `session`, which works in `directory`, as the submission
    /// `submission_id`. The daemon refuses it when somebody was faster.
    fn go_on(
        &self,
        session: SessionId,
        directory: PathBuf,
        text: &'static str,
        submission_id: String,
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
    /// The message to go on did not reach the agent too often, so the user has to act.
    pub gave_up: bool,
    /// The sign-in that it waits for, where there are several.
    pub waits_for: Option<String>,
    /// Another one that it could go on with, if the user says so.
    pub could_use: Option<String>,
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
    /// Somebody cancelled the wait. Until the reset, queued input would only fail.
    Cancelled,
    /// The limit is over, but the session did not go on, or its daemon ended before that was known.
    Stopped,
}

/// What a wait did before input came for its session.
#[derive(Debug, Clone)]
pub enum Interrupted {
    /// It is this daemon's.
    Own(Before),
    /// Another daemon looks after it.
    Foreign,
}

/// What a wait of this daemon did.
#[derive(Debug, Clone)]
pub struct Before {
    phase: Phase,
    /// Of the message to go on itself. One that it was too late for counts no more.
    claim: Option<String>,
    attempts: u32,
}

/// Which wait of a session something was found out about, as it may end and another begin meanwhile.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Seen {
    reached_at_ms: u64,
    began_at_ms: Option<u64>,
    position: Option<u64>,
}

/// The message to go on came too late: somebody cancelled the wait, wrote or went on first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClaimGone;

/// A session to go on with, see [`UsageLimits::due`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Due {
    session: SessionId,
    /// The submission ID of the message.
    claim: String,
    /// Where the session's history was.
    position: Option<u64>,
}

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
    /// The last event of the session's history when the limit was reached.
    #[serde(default)]
    position: Option<u64>,
    /// The submission ID of the message that is under way.
    #[serde(default)]
    claim: Option<String>,
    /// When the turn began that shows whether the limit was reset.
    #[serde(default)]
    began_at_ms: Option<u64>,
    /// The session does not go on by itself any more.
    #[serde(default)]
    gave_up: bool,
    /// What the sign-in is called that the session waits for, where there are several.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    waits_for: Option<String>,
    /// Another one that it could go on with, if the user says so.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    could_use: Option<String>,
}

impl Record {
    const fn seen(&self) -> Seen {
        Seen {
            reached_at_ms: self.reached_at_ms,
            began_at_ms: self.began_at_ms,
            position: self.position,
        }
    }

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

    /// Whether the wait is only shown, or only holds input back, and that is over. One that was
    /// given up stays until the user acts.
    const fn is_over(&self, now: u64) -> bool {
        let end = match self.resets_at_ms {
            Some(reset) => reset,
            None => self.reached_at_ms + SHOWN_WITHOUT_RESET,
        };
        let rests = match self.phase {
            Phase::Waiting => self.continue_at_ms.is_none() && !self.gave_up,
            Phase::Cancelled => true,
            Phase::Stopped => return end.saturating_add(STOPPED_KEPT) <= now,
            Phase::Claimed | Phase::Trying => false,
        };
        rests && end <= now
    }
}

/// A session's own share of [`SPREAD`], always the same.
fn spread(session: SessionId) -> u64 {
    let sum = session.to_string().bytes().fold(0_u64, |sum, byte| {
        sum.wrapping_mul(31).wrapping_add(u64::from(byte))
    });
    sum % SPREAD
}

pub fn believable(reset: Option<u64>, now: u64) -> Option<u64> {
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
        let _ = std::fs::remove_file(cancel_mark(&self.path));
        let _ = std::fs::remove_file(&self.path);
        drop(self.file);
    }
}

/// The file that tells the daemon that looks after the wait at `path` that somebody cancelled it.
fn cancel_mark(path: &Path) -> PathBuf {
    path.with_extension("cancel")
}

/// A wait that another daemon looks after.
#[derive(Debug)]
struct Foreign {
    record: Record,
    path: PathBuf,
    /// The user went on here, which the other daemon finds in the session's history.
    is_over: bool,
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
    /// Whether this daemon looks after the waits of ended ones.
    adopts: bool,
    entries: BTreeMap<SessionId, Entry>,
    foreign: BTreeMap<SessionId, Foreign>,
    /// When a session last went on, or will next, by sign-in.
    last_start: BTreeMap<String, u64>,
    /// When somebody lets a session go on that asked for a moment.
    reserved: BTreeMap<SessionId, u64>,
    /// The sessions whose last wait somebody cancelled, and which did not go on since.
    cancelled: BTreeSet<SessionId>,
}

impl Inner {
    /// Write down the wait of `session`. Its file may still belong to another daemon, which gives
    /// it up when it sees that the session went on.
    fn store(&mut self, session: SessionId) {
        let Some(entry) = self.entries.get_mut(&session) else {
            return;
        };
        if entry.stored.is_none()
            && let Some(directory) = &self.directory
        {
            entry.stored = Stored::create(directory, session)
                .inspect_err(|error| {
                    tracing::warn!(%session, %error, "wait for a usage limit not stored");
                })
                .ok();
            if let Some(stored) = &entry.stored {
                // It was meant for the wait before.
                let _ = std::fs::remove_file(cancel_mark(&stored.path));
            }
        }
        entry.save();
    }

    /// Drop the waits that somebody cancelled in another daemon.
    fn heed_cancellations(&mut self) {
        let cancelled = self
            .entries
            .iter()
            .filter(|(_, entry)| {
                entry
                    .stored
                    .as_ref()
                    .is_some_and(|stored| cancel_mark(&stored.path).exists())
            })
            .map(|(session, _)| *session)
            .collect::<Vec<_>>();
        for session in cancelled {
            self.remove(session);
            self.cancelled.insert(session);
        }
    }

    /// What another daemon has written down of `session` by now, if the limit still stops it.
    fn foreign_stopped(&mut self, session: SessionId) -> Option<&Record> {
        let path = self.foreign.get(&session)?.path.clone();
        if cancel_mark(&path).exists() {
            self.cancelled.insert(session);
            return None;
        }
        let Some(record) = read(&path) else {
            // One that is there is being written, as when its session goes on.
            if !path.exists() {
                self.foreign.remove(&session);
            }
            return None;
        };
        if record.phase == Phase::Cancelled {
            self.cancelled.insert(session);
        }
        let foreign = self.foreign.get_mut(&session)?;
        // Another wait than the one that ended here.
        foreign.is_over &= foreign.record.reached_at_ms == record.reached_at_ms;
        foreign.record = record;
        (!foreign.is_over && is_stopped(&foreign.record)).then_some(&foreign.record)
    }

    /// Go on with the wait of an ended daemon. Its session may have `gone_on` here.
    fn take_over(&mut self, stored: Stored, mut record: Record, gone_on: bool, now: u64) {
        if cancel_mark(&stored.path).exists() {
            let _ = std::fs::remove_file(cancel_mark(&stored.path));
            record.phase = Phase::Cancelled;
            record.continue_at_ms = None;
        }
        if matches!(record.phase, Phase::Claimed | Phase::Trying) {
            if gone_on {
                stored.remove();
                return;
            }
            // Its message was under way, or its turn ran, when the daemon ended. It is not told
            // again by itself, but somebody may do that.
            if record.phase == Phase::Trying {
                // The message of the turn that did not end is no sign that it went on.
                record.position = None;
            }
            record.phase = Phase::Stopped;
            record.claim = None;
            record.continue_at_ms = None;
        }
        if record.phase == Phase::Waiting && !record.gave_up {
            record.continue_at_ms = self.continues.then(|| {
                record
                    .continue_at_ms
                    .unwrap_or_else(|| record.schedule(now))
            });
        }
        let session = record.session_id;
        if record.phase == Phase::Cancelled {
            self.cancelled.insert(session);
        }
        let mut entry = Entry {
            record,
            stored: Some(stored),
        };
        entry.save();
        self.entries.insert(session, entry);
    }

    /// When the next session of `sign_in` may go on, seen from `now`.
    fn next_start(&self, sign_in: &str, now: u64) -> u64 {
        self.last_start
            .get(sign_in)
            .filter(|last| **last <= self.farthest(now))
            .map_or(now, |last| now.max(last + GAP))
    }

    /// The latest moment that was given away. One after it comes from a clock that was set back
    /// since, and must not hold everything up.
    fn farthest(&self, now: u64) -> u64 {
        let given = self.reserved.values().filter(|at| **at > now).count();
        now + GAP * u64::try_from(given).unwrap_or(0)
    }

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

/// The sign-in whose limit a session waits for.
struct WaitsFor {
    key: String,
    title: Option<String>,
    /// Another one takes over, so that the session waits a moment only.
    goes_on: bool,
    could_use: Option<String>,
}

/// The sessions of this daemon that wait for a usage limit.
#[derive(Debug, Default)]
pub struct UsageLimits {
    /// Which sign-in each session uses.
    pub sign_ins: crate::sign_ins::SignIns,
    inner: Mutex<Inner>,
    changed: tokio::sync::Notify,
}

impl UsageLimits {
    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Keep the waits under `store_root`, and say whether sessions go on by themselves. Without
    /// `adopts` the waits of ended daemons are left to others.
    pub fn configure(&self, store_root: Option<PathBuf>, continues: bool, adopts: bool) {
        self.sign_ins.configure(store_root.as_deref());
        let mut inner = self.lock();
        inner.adopts = adopts;
        inner.directory = store_root.map(|root| root.join(DIRECTORY));
        inner.continues = continues;
    }

    /// Advance from the observations of one page. `position` is where the session's history was
    /// before it, if known.
    pub fn observed(
        &self,
        session: SessionId,
        sign_in: &HarnessAuthBinding,
        observations: &[HarnessObservation],
        position: Option<u64>,
        now: u64,
    ) {
        // Evidence of one turn's end can come in either order.
        match self.sign_ins.observed(session, observations, now) {
            crate::sign_ins::Ended::Waits {
                limit,
                key,
                title,
                goes_on,
                could_use,
            } => {
                let sign_in = WaitsFor {
                    key: key.unwrap_or_else(|| sign_in_key(sign_in)),
                    title,
                    goes_on,
                    could_use,
                };
                self.reached(session, sign_in, limit, position, now);
            }
            crate::sign_ins::Ended::Otherwise => {
                if observations.iter().any(|item| ends_turn(&item.kind)) {
                    self.turn_ended(session);
                }
            }
        }
    }

    fn reached(
        &self,
        session: SessionId,
        sign_in: WaitsFor,
        limit: HarnessUsageLimit,
        position: Option<u64>,
        now: u64,
    ) {
        let mut inner = self.lock();
        let continues = inner.continues;
        let resets_at_ms = believable(limit.resets_at_ms, now);
        let mut record = Record {
            version: VERSION,
            session_id: session,
            sign_in: sign_in.key,
            phase: Phase::Waiting,
            reached_at_ms: now,
            resets_at_ms,
            window: limit.window,
            continue_at_ms: None,
            attempts: 0,
            failures: 0,
            position,
            claim: None,
            began_at_ms: None,
            gave_up: false,
            waits_for: sign_in.title,
            could_use: sign_in.could_use,
        };
        let before = inner.entries.remove(&session);
        let mut stored = None;
        if let Some(before) = before {
            let earlier = before.record;
            stored = before.stored;
            // Going on before the known reset says nothing about how long to wait after it.
            let early = earlier.resets_at_ms.is_some_and(|reset| reset > now);
            let worked = earlier
                .began_at_ms
                .is_some_and(|began| now.saturating_sub(began) >= WORKED)
                || record
                    .resets_at_ms
                    .is_some_and(|reset| reset >= now + FAR_RESET);
            record.attempts = if earlier.phase == Phase::Waiting || early {
                earlier.attempts
            } else if worked {
                0
            } else {
                earlier.attempts.saturating_add(1)
            };
            if early && record.resets_at_ms.is_none() {
                record.resets_at_ms = earlier.resets_at_ms;
            }
        }
        if continues {
            record.continue_at_ms = Some(if sign_in.goes_on {
                now + SETTLES
            } else {
                record.schedule(now)
            });
        }
        inner.foreign.remove(&session);
        inner.cancelled.remove(&session);
        tracing::info!(%session, resets_at_ms = record.resets_at_ms, continue_at_ms = record.continue_at_ms, attempts = record.attempts, "session waits for its usage limit");
        inner.entries.insert(session, Entry { record, stored });
        inner.store(session);
        drop(inner);
        self.changed.notify_waiters();
    }

    /// The sessions of this daemon that would go on by themselves later, so that another sign-in may
    /// let them go on now.
    fn could_go_on(&self, now: u64) -> Vec<SessionId> {
        (self.lock().entries.values())
            .map(|entry| &entry.record)
            .filter(|record| {
                record.phase == Phase::Waiting
                    && record.failures == 0
                    && record.reached_at_ms + SETTLES <= now
                    && record.continue_at_ms.is_some_and(|at| at > now)
            })
            .map(|record| record.session_id)
            .collect()
    }

    /// `session` need not wait any longer: the sign-in with this key is free.
    fn is_free(&self, session: SessionId, sign_in: String, now: u64) {
        if let Some(entry) = self.lock().entries.get_mut(&session)
            && entry.record.phase == Phase::Waiting
            && entry.record.continue_at_ms.is_some_and(|at| at > now)
        {
            entry.record.sign_in = sign_in;
            entry.record.continue_at_ms = Some(now);
            entry.save();
        }
    }

    /// Look at once whether somebody can go on, since the user set which sign-ins are used.
    pub fn look_again(&self) {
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

    /// The input `submission_id` is about to reach the agent of `session`: it waits no longer.
    /// Returns what it did, for [`Self::turn_refused`].
    ///
    /// # Errors
    /// Refuses a message to go on whose wait somebody ended meanwhile.
    pub fn turn_begins(
        &self,
        session: SessionId,
        submission_id: &str,
        now: u64,
    ) -> Result<Option<Interrupted>, ClaimGone> {
        let goes_on = is_go_on(submission_id);
        let asked = submission_id.starts_with(ASKED_ID);
        let mut inner = self.lock();
        inner.heed_cancellations();
        let Some(entry) = inner.entries.get_mut(&session) else {
            if goes_on || asked && inner.foreign_stopped(session).is_none() {
                return Err(ClaimGone);
            }
            inner.cancelled.remove(&session);
            return Ok(inner.foreign.get_mut(&session).map(|foreign| {
                foreign.is_over = true;
                Interrupted::Foreign
            }));
        };
        let record = &mut entry.record;
        if goes_on
            && (record.phase != Phase::Claimed || record.claim.as_deref() != Some(submission_id))
        {
            return Err(ClaimGone);
        }
        if asked && !is_stopped(record) {
            return Err(ClaimGone);
        }
        if record.phase == Phase::Trying {
            return Ok(None);
        }
        let before = Before {
            phase: record.phase,
            claim: record.claim.take().filter(|_| goes_on),
            attempts: record.attempts,
        };
        record.phase = Phase::Trying;
        record.began_at_ms = Some(now);
        if !goes_on {
            // The user knows better, so the count begins again.
            record.attempts = 0;
        }
        entry.save();
        inner.cancelled.remove(&session);
        drop(inner);
        Ok(Some(Interrupted::Own(before)))
    }

    /// The input of [`Self::turn_begins`] did not reach the agent after all.
    pub fn turn_refused(&self, session: SessionId, before: Interrupted, now: u64) {
        let mut inner = self.lock();
        match before {
            Interrupted::Own(before) => {
                if let Some(entry) = inner.entries.get_mut(&session)
                    && entry.record.phase == Phase::Trying
                {
                    entry.record.phase = before.phase;
                    entry.record.claim = before.claim;
                    entry.record.attempts = before.attempts;
                    if before.phase == Phase::Claimed && entry.record.claim.is_none() {
                        // The message to go on was refused meanwhile, so there has to be another.
                        entry.record.phase = Phase::Waiting;
                        entry.record.continue_at_ms = Some(entry.record.schedule(now));
                    }
                    entry.save();
                }
            }
            Interrupted::Foreign => {
                if let Some(foreign) = inner.foreign.get_mut(&session) {
                    foreign.is_over = false;
                }
            }
        }
    }

    /// The next moment at which somebody may let `session` go on, apart from the
    /// others of its sign-in. `None` when no limit stops it.
    pub fn next_start(&self, session: SessionId, now: u64) -> Option<u64> {
        let mut inner = self.lock();
        inner.heed_cancellations();
        let record = if inner.entries.contains_key(&session) {
            (inner.entries.get(&session).map(|entry| &entry.record))
                .filter(|record| is_stopped(record))
        } else {
            inner.foreign_stopped(session)
        };
        let sign_in = record?.sign_in.clone();
        // Whoever asks again gets the same moment, as only one of the messages counts.
        let farthest = inner.farthest(now);
        inner.reserved.retain(|_, at| (now..=farthest).contains(at));
        if let Some(at) = inner.reserved.get(&session) {
            return Some(*at);
        }
        let at = inner.next_start(&sign_in, now);
        inner.last_start.insert(sign_in, at);
        inner.reserved.insert(session, at);
        drop(inner);
        Some(at)
    }

    /// Wait no longer, and do not go on. Returns whether `session` waited. Input that was queued
    /// stays queued until the reset, or until the user sends something. One that the limit stopped
    /// and that waits no longer is forgotten.
    pub fn cancel(&self, session: SessionId) -> bool {
        let mut inner = self.lock();
        if let Some(foreign) = inner.foreign.get(&session) {
            if foreign.is_over || !is_stopped(&foreign.record) && seen(&foreign.record).is_none() {
                return false;
            }
            if let Err(error) = std::fs::write(cancel_mark(&foreign.path), b"") {
                tracing::warn!(%session, %error, "wait of another daemon not cancelled");
                return false;
            }
            let entry = Entry {
                record: foreign.record.clone(),
                stored: None,
            };
            inner.foreign.remove(&session);
            inner.entries.insert(session, entry);
        }
        if (inner.entries.get(&session)).is_some_and(|entry| entry.record.phase == Phase::Stopped) {
            inner.remove(session);
            inner.cancelled.insert(session);
            return false;
        }
        let Some(entry) = inner
            .entries
            .get_mut(&session)
            .filter(|entry| seen(&entry.record).is_some())
        else {
            return false;
        };
        entry.record.phase = Phase::Cancelled;
        entry.record.claim = None;
        entry.record.continue_at_ms = None;
        entry.save();
        inner.cancelled.insert(session);
        drop(inner);
        true
    }

    /// Somebody cancelled a message to go on that was queued, so that `session` does not go on after
    /// all. It is as if its wait was cancelled.
    pub fn go_on_withdrawn(&self, session: SessionId) {
        let mut inner = self.lock();
        inner.cancelled.insert(session);
        if let Some(entry) = inner.entries.get_mut(&session) {
            if entry.record.phase == Phase::Trying {
                entry.record.phase = Phase::Cancelled;
                entry.record.continue_at_ms = None;
                entry.save();
            }
        } else if let Some(foreign) = inner.foreign.get_mut(&session) {
            foreign.is_over = false;
            drop(inner);
            self.cancel(session);
        }
    }

    /// Somebody cancelled a message to go on for `session` that is just being sent. It counts only if
    /// the agent does not take it.
    pub fn go_on_revoked(&self, session: SessionId) {
        self.lock().cancelled.insert(session);
    }

    /// Whether somebody cancelled the last wait of `session`, which did not go on since.
    pub fn was_cancelled(&self, session: SessionId) -> bool {
        self.lock().cancelled.contains(&session)
    }

    /// Whether queued input stays queued, because it would only reach the limit again.
    #[must_use]
    pub fn holds_input(&self, session: SessionId) -> bool {
        let inner = self.lock();
        inner.entries.get(&session).map_or_else(
            || {
                inner
                    .foreign
                    .get(&session)
                    .is_some_and(|foreign| !foreign.is_over && seen(&foreign.record).is_some())
            },
            |entry| !matches!(entry.record.phase, Phase::Trying | Phase::Stopped),
        )
    }

    /// Forget a deleted session.
    pub fn forget(&self, session: SessionId) {
        let mut inner = self.lock();
        inner.remove(session);
        inner.cancelled.remove(&session);
        drop(inner);
        self.sign_ins.forget(session);
    }

    /// The wait of `session`, if it waits.
    #[must_use]
    pub fn waiting(&self, session: SessionId) -> Option<LimitWait> {
        self.all_waiting()
            .into_iter()
            .find(|wait| wait.session_id == session)
    }

    /// Every session that waits, also those that another daemon looks after.
    #[must_use]
    pub fn all_waiting(&self) -> Vec<LimitWait> {
        let inner = self.lock();
        let foreign = inner
            .foreign
            .iter()
            .filter(|(session, foreign)| !foreign.is_over && !inner.entries.contains_key(session))
            .map(|(_, foreign)| &foreign.record);
        inner
            .entries
            .values()
            .map(|entry| &entry.record)
            .chain(foreign)
            .filter_map(seen)
            .collect()
    }

    /// Every session that a limit stopped and that waits no longer, but did not go on either. One
    /// whose wait somebody cancelled is none of them.
    #[must_use]
    pub fn all_stopped(&self) -> Vec<LimitWait> {
        let inner = self.lock();
        let foreign = (inner.foreign.iter())
            .filter(|(session, foreign)| !foreign.is_over && !inner.entries.contains_key(session))
            .map(|(_, foreign)| &foreign.record);
        (inner.entries.values().map(|entry| &entry.record))
            .chain(foreign)
            .filter(|record| record.phase == Phase::Stopped)
            .map(limit_wait)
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
                Phase::Trying | Phase::Cancelled | Phase::Stopped => false,
            })
            .count()
    }

    /// Look after the waits that no live daemon looks after, and see those of the others.
    pub fn adopt(&self, now: u64) {
        let mut inner = self.lock();
        let Some(directory) = inner.directory.clone() else {
            return;
        };
        let unstored = inner
            .entries
            .iter()
            .filter(|(_, entry)| entry.stored.is_none())
            .map(|(session, _)| *session)
            .collect::<Vec<_>>();
        for session in unstored {
            inner.store(session);
        }
        let Ok(files) = std::fs::read_dir(&directory) else {
            return;
        };
        let paths = files
            .flatten()
            .map(|file| file.path())
            .filter(|path| path.extension().is_some_and(|name| name == "json"))
            .take(MAX_SCANNED)
            .collect::<Vec<_>>();
        let mut before = std::mem::take(&mut inner.foreign);
        for path in paths {
            let taken = inner.adopts.then(|| Stored::take_over(path.clone()));
            let Some((stored, record)) = taken.flatten() else {
                if let Some(record) = read(&path)
                    && !inner.entries.contains_key(&record.session_id)
                    && !record.is_over(now)
                    && !cancel_mark(&path).exists()
                {
                    let session = record.session_id;
                    let is_over = before.remove(&session).is_some_and(|before| {
                        before.is_over && before.record.reached_at_ms == record.reached_at_ms
                    });
                    let foreign = Foreign {
                        record,
                        path,
                        is_over,
                    };
                    inner.foreign.insert(session, foreign);
                }
                continue;
            };
            let gone_on = before.get(&record.session_id).is_some_and(|before| {
                before.is_over && before.record.reached_at_ms == record.reached_at_ms
            });
            inner.take_over(stored, record, gone_on, now);
        }
    }

    /// Where the history of `session` was when it began to wait.
    pub fn position(&self, session: SessionId) -> Option<u64> {
        self.lock().entries.get(&session)?.record.position
    }

    /// The waits whose session may have gone on elsewhere.
    fn unproven(&self) -> Vec<(SessionId, Seen)> {
        self.lock()
            .entries
            .values()
            .filter(|entry| {
                matches!(
                    entry.record.phase,
                    Phase::Waiting | Phase::Cancelled | Phase::Stopped
                )
            })
            .map(|entry| (entry.record.session_id, entry.record.seen()))
            .collect()
    }

    /// End the wait of `session` if it is still the one that was `seen`.
    fn forget_seen(&self, session: SessionId, seen: Seen) {
        let mut inner = self.lock();
        if (inner.entries.get(&session)).is_some_and(|entry| entry.record.seen() == seen) {
            inner.remove(session);
        }
    }

    /// End the wait of `session` if the message `claim` is still under way for it.
    pub fn forget_claimed(&self, session: SessionId, claim: &str) {
        let mut inner = self.lock();
        if (inner.entries.get(&session))
            .is_some_and(|entry| entry.record.claim.as_deref() == Some(claim))
        {
            inner.remove(session);
        }
    }

    /// The history of `session` was at `position` when that was first known of the wait `seen`.
    fn proven_from(&self, session: SessionId, seen: Seen, position: u64) {
        if let Some(entry) = self.lock().entries.get_mut(&session)
            && entry.record.seen() == seen
        {
            entry.record.position = Some(position);
            entry.save();
        }
    }

    /// The sessions to go on with at `now`, at most one of each sign-in. Each is given out once.
    pub fn due(&self, now: u64) -> Vec<Due> {
        let mut inner = self.lock();
        inner.heed_cancellations();
        let over = inner
            .entries
            .iter()
            .filter(|(_, entry)| entry.record.is_over(now))
            .map(|(session, _)| *session)
            .collect::<Vec<_>>();
        for session in over {
            if let Some(entry) = inner.entries.get_mut(&session)
                && entry.record.phase == Phase::Waiting
            {
                entry.record.phase = Phase::Stopped;
                entry.save();
            } else {
                inner.remove(session);
            }
        }
        inner
            .foreign
            .retain(|_, foreign| !foreign.record.is_over(now));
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
            if inner.next_start(&sign_in, now) > now {
                continue;
            }
            inner.last_start.insert(sign_in, now);
            if let Some(entry) = inner.entries.get_mut(&session) {
                let claim = format!("{GO_ON_ID}{}", uuid::Uuid::new_v4());
                entry.record.phase = Phase::Claimed;
                entry.record.claim = Some(claim.clone());
                entry.save();
                due.push(Due {
                    session,
                    claim,
                    position: entry.record.position,
                });
            }
        }
        inner.last_start.retain(|_, last| now < *last + GAP);
        due
    }

    /// Record what became of the message `claim`.
    fn continued(&self, session: SessionId, claim: &str, outcome: &Continued, now: u64) {
        let mut inner = self.lock();
        let Some(entry) = inner.entries.get_mut(&session).filter(|entry| {
            entry.record.phase == Phase::Claimed && entry.record.claim.as_deref() == Some(claim)
        }) else {
            // It arrived and its turn began, or somebody was faster.
            return;
        };
        entry.record.claim = None;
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
                let step = usize::try_from(entry.record.failures - 1).unwrap_or(usize::MAX);
                entry.record.phase = Phase::Waiting;
                entry.record.gave_up = entry.record.failures >= MAX_FAILURES;
                entry.record.continue_at_ms =
                    (!entry.record.gave_up).then(|| now + GROWING[step.min(GROWING.len() - 1)]);
                entry.save();
                drop(inner);
                return;
            }
        }
        entry.record.phase = Phase::Trying;
        entry.record.began_at_ms = Some(now);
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
                let next = inner.next_start(&entry.record.sign_in, now);
                Some(at.max(next).saturating_sub(now))
            })
            .min()
            .map_or(LONGEST_SLEEP, |wait| {
                Duration::from_millis(wait.max(SECOND)).min(LONGEST_SLEEP)
            })
    }
}

/// Whether `submission_id` is a message to go on, which no user sent.
pub fn is_go_on(submission_id: &str) -> bool {
    submission_id.starts_with(GO_ON_ID)
}

/// Whether a limit stopped the session of `record` and nobody goes on with it yet.
const fn is_stopped(record: &Record) -> bool {
    matches!(record.phase, Phase::Waiting | Phase::Stopped)
}

/// Read the wait at `path`, which another daemon may just write.
fn read(path: &Path) -> Option<Record> {
    serde_json::from_slice::<Record>(&std::fs::read(path).ok()?)
        .ok()
        .filter(|record| record.version == VERSION)
}

/// What others see of a wait. One whose message is under way still waits.
fn seen(record: &Record) -> Option<LimitWait> {
    matches!(record.phase, Phase::Waiting | Phase::Claimed).then(|| limit_wait(record))
}

fn limit_wait(record: &Record) -> LimitWait {
    LimitWait {
        session_id: record.session_id,
        resets_at_ms: record.resets_at_ms,
        continues_at_ms: record.continue_at_ms,
        window: record.window.clone(),
        gave_up: record.gave_up,
        waits_for: record.waits_for.clone(),
        could_use: record.could_use.clone(),
    }
}

/// Sessions with the same key share their limits.
pub fn sign_in_key(binding: &HarnessAuthBinding) -> String {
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

/// Go on with every session that is due at `now`. `look` tells where a session works, given where
/// its history was.
async fn go_on<L, F>(
    limits: &Arc<UsageLimits>,
    continuer: &Arc<dyn SessionContinuer>,
    look: L,
    now: u64,
) -> Vec<tokio::task::JoinHandle<()>>
where
    L: Fn(SessionId, Option<u64>) -> F + Send + Sync,
    F: Future<Output = Result<PathBuf, Missing>> + Send,
{
    let mut started = Vec::new();
    for due in limits.due(now) {
        let (session, claim) = (due.session, due.claim);
        let directory = match look(session, due.position).await {
            Ok(directory) => directory,
            Err(Missing::Over) => {
                limits.forget_claimed(session, &claim);
                continue;
            }
            Err(Missing::Unknown(reason)) => {
                limits.continued(session, &claim, &Continued::Failed(reason), now);
                continue;
            }
        };
        let (limits, continuer) = (Arc::clone(limits), Arc::clone(continuer));
        started.push(tokio::spawn(async move {
            let began = std::time::Instant::now();
            let outcome = continuer
                .go_on(session, directory, GO_ON, claim.clone())
                .await;
            let took = u64::try_from(began.elapsed().as_millis()).unwrap_or(0);
            limits.continued(session, &claim, &outcome, now + took);
        }));
    }
    started
}

/// Why the daemon does not go on with a session.
enum Missing {
    /// It was deleted, or its agent got a message since.
    Over,
    Unknown(String),
}

/// Whether the agent of `session` got a message since its history was at `position`, other than
/// one to go on or one that it certainly did not get.
///
/// # Errors
/// Tells why the history cannot be read, as when a newer build changed it.
pub async fn moved_on(
    sessions: &bcode_session::SessionManager,
    session: SessionId,
    position: u64,
) -> Result<bool, bcode_session::SessionError> {
    let since = sessions
        .external_harness_submissions_after(session, position)
        .await?;
    Ok(since.iter().any(|submission| !is_go_on(submission)))
}

/// Drop the waits of sessions that went on, as in another daemon.
async fn compare_history(limits: &UsageLimits, sessions: &bcode_session::SessionManager) {
    for (session, seen) in limits.unproven() {
        match seen.position {
            Some(position) => {
                let moved = moved_on(sessions, session, position).await;
                // Also one that was deleted while no daemon looked after its wait.
                if matches!(
                    moved,
                    Ok(true) | Err(bcode_session::SessionError::NotFound(_))
                ) {
                    tracing::info!(%session, "session went on elsewhere; its wait for a usage limit ends");
                    limits.forget_seen(session, seen);
                }
            }
            None => {
                if let Ok(position) = sessions.external_harness_position(session).await {
                    limits.proven_from(session, seen, position);
                }
            }
        }
    }
}

/// Look after the waits of this daemon until it stops. Without a `continuer` they only end.
pub fn start(state: &Arc<crate::ServerState>, continuer: Option<Arc<dyn SessionContinuer>>) {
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
                compare_history(&limits, &state.sessions).await;
            }
            let look = |session, position: Option<u64>| {
                let sessions = &state.sessions;
                async move {
                    let unknown = |error: bcode_session::SessionError| match error {
                        bcode_session::SessionError::NotFound(_) => Missing::Over,
                        error => Missing::Unknown(error.to_string()),
                    };
                    let summary = sessions
                        .session_summary_non_owning(session)
                        .await
                        .map_err(unknown)?;
                    if let Some(position) = position
                        && moved_on(sessions, session, position)
                            .await
                            .map_err(unknown)?
                    {
                        return Err(Missing::Over);
                    }
                    Ok(summary.working_directory)
                }
            };
            for session in limits.could_go_on(now) {
                if let Some(sign_in) = crate::sign_in_catalog::free_for(&state, session, now).await
                {
                    limits.is_free(session, sign_in, now);
                }
            }
            if let Some(continuer) = &continuer {
                drop(go_on(&limits, continuer, look, now).await);
            } else {
                // Nothing is due, but what is over goes.
                limits.due(now);
            }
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

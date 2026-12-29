//! Several keys for one API: which one a request gets, and which ones rest because they are used up.
//!
//! The strategies are those of Bcode's auth pools. An auth pool itself chooses among accounts of a
//! model provider for Bcode's own turns; this chooses for requests that only pass through.
use crate::{
    contract::{RelayRefusal, RelayRefusalEnd, RelayRefusalMeaning, RelayStrategy},
    shared_access::SharedAccess,
};
use chrono::Datelike as _;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicUsize, Ordering},
    },
};

/// What a key without a name of its own is called.
pub const DEFAULT_KEY: &str = "default";
const FIRST_PAUSE_SECONDS: u64 = 5 * 60;
const LONGEST_PAUSE_SECONDS: u64 = 6 * 60 * 60;
/// How long others leave a key alone that one request tries again.
const TRIAL_SECONDS: u64 = 60;
/// A limit that is said to end with the month may still be there just after it.
const MONTH_BEGINS_SECONDS: u64 = 60 * 60;
/// No rest is longer, so one that seems to be comes from a clock that was wrong.
const LONGEST_REST_SECONDS: u64 = 32 * 24 * 60 * 60;

/// Why a key is not used now.
#[derive(Clone, Debug, Deserialize, Serialize)]
struct Rest {
    cooldown_until_unix: u64,
    reason: String,
    /// It does not count any more, rather than being used up.
    ended: bool,
    /// How often in a row it was refused.
    refusals: u32,
}

impl Rest {
    const fn is_over(&self, now: u64) -> bool {
        self.cooldown_until_unix <= now || self.cooldown_until_unix - now > LONGEST_REST_SECONDS
    }
}

type ByKey = BTreeMap<String, Rest>;

/// The keys that rest, by API and name. It holds no part of a key.
#[derive(Clone, Default)]
pub struct Rests {
    /// Absent when nothing is kept across a restart.
    file: Option<PathBuf>,
    resting: Arc<Mutex<BTreeMap<String, ByKey>>>,
}

impl Rests {
    /// Keep them in `file`. A damaged one counts as empty, so that every key is tried again.
    #[must_use]
    pub fn open(file: PathBuf) -> Self {
        let resting = std::fs::read(&file)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        Self {
            file: Some(file),
            resting: Arc::new(Mutex::new(resting)),
        }
    }

    fn lock(&self) -> MutexGuard<'_, BTreeMap<String, ByKey>> {
        // Every change leaves the record usable.
        self.resting.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// A change is rare and the file small, so it is written while the record is held.
    fn save(&self, resting: &BTreeMap<String, ByKey>) {
        let write = |file: &Path| {
            if let Some(directory) = file.parent() {
                std::fs::create_dir_all(directory)?;
            }
            let staged = file.with_extension("new");
            std::fs::write(&staged, serde_json::to_vec(resting)?)?;
            std::fs::rename(staged, file)
        };
        if self
            .file
            .as_deref()
            .is_some_and(|file| write(file).is_err())
        {
            eprintln!("auth broker: which keys are used up could not be saved");
        }
    }
}

/// The keys of one API in the owner's order. Clones share them.
#[derive(Clone)]
pub struct Keys {
    inner: Arc<Inner>,
}

struct Inner {
    api: String,
    keys: Vec<(String, SharedAccess)>,
    choice: Choice,
    turn: AtomicUsize,
    /// Why keys were refused last, by name, where that may have been the request's fault. Only told.
    doubts: Mutex<BTreeMap<String, String>>,
}

/// How to choose among the keys of an API.
pub struct Choice {
    /// Which one a request gets first.
    pub strategy: RelayStrategy,
    /// Whether others than the first are used at all.
    pub switching: bool,
    /// What tells that a refusal is about the key.
    pub refusals: Vec<RelayRefusal>,
    /// Where it is noted which ones rest.
    pub rests: Rests,
}

impl Default for Choice {
    fn default() -> Self {
        Self {
            strategy: RelayStrategy::Failover,
            switching: true,
            refusals: Vec::new(),
            rests: Rests::default(),
        }
    }
}

/// One key.
impl From<SharedAccess> for Keys {
    fn from(access: SharedAccess) -> Self {
        Self::new(
            String::new(),
            vec![(DEFAULT_KEY.to_owned(), access)],
            Choice::default(),
        )
    }
}

/// Why another key may help.
pub struct Refused {
    reason: String,
    meaning: RelayRefusalMeaning,
    ends: Option<RelayRefusalEnd>,
}

impl Refused {
    /// The key itself is refused or missing.
    #[must_use]
    pub fn key_ended(reason: &str) -> Self {
        Self {
            reason: reason.to_owned(),
            meaning: RelayRefusalMeaning::KeyEnded,
            ends: None,
        }
    }
}

/// How a key is, for the owner.
#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct KeyLook {
    name: String,
    state: KeyState,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cooldown_until_unix: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum KeyState {
    /// Requests get it now.
    Used,
    /// It is next when others are used up.
    Ready,
    Rests,
    /// Switching is off, and it is not the first.
    Off,
}

fn at<'a>(body: &'a Value, path: &str) -> Option<&'a str> {
    path.split('.')
        .try_fold(body, |value, name| value.get(name))?
        .as_str()
}

fn matches(refusal: &RelayRefusal, status: u16, body: &Value) -> bool {
    refusal.status == u32::from(status)
        && (refusal.equals.iter()).all(|(path, text)| at(body, path) == Some(text))
        && (refusal.begins.iter())
            .all(|(path, text)| at(body, path).is_some_and(|found| found.starts_with(text)))
}

/// 00:00 UTC on the first day of the next month, unless this one has only just begun.
fn next_month(now: u64) -> Option<u64> {
    let today = chrono::DateTime::from_timestamp(i64::try_from(now).ok()?, 0)?.date_naive();
    let seconds = |date: chrono::NaiveDate| {
        u64::try_from(date.and_time(chrono::NaiveTime::MIN).and_utc().timestamp()).ok()
    };
    let first = today.with_day(1)?;
    (now > seconds(first)?.saturating_add(MONTH_BEGINS_SECONDS))
        .then(|| seconds(first.checked_add_months(chrono::Months::new(1))?))
        .flatten()
}

fn pause(refusals: u32) -> u64 {
    FIRST_PAUSE_SECONDS
        .saturating_mul(1 << refusals.min(10))
        .min(LONGEST_PAUSE_SECONDS)
}

impl Keys {
    /// The keys of `api` by name, the first one preferred.
    #[must_use]
    pub fn new(api: String, keys: Vec<(String, SharedAccess)>, choice: Choice) -> Self {
        let turn = AtomicUsize::new(0);
        Self {
            inner: Arc::new(Inner {
                api,
                keys,
                choice,
                turn,
                doubts: Mutex::default(),
            }),
        }
    }

    /// The keys that a request may get.
    fn usable(&self) -> &[(String, SharedAccess)] {
        let all = &self.inner.keys;
        if self.inner.choice.switching {
            all
        } else {
            &all[..all.len().min(1)]
        }
    }

    /// The keys for one request, one after the other.
    #[must_use]
    pub fn turns(&self) -> Turns<'_> {
        let first = match self.inner.choice.strategy {
            RelayStrategy::Failover => 0,
            RelayStrategy::RoundRobin => self.inner.turn.fetch_add(1, Ordering::Relaxed),
        };
        Turns {
            keys: self,
            first,
            tried: BTreeSet::new(),
        }
    }

    /// Whether an answer with this status may be about the key, so that its body is needed.
    #[must_use]
    pub fn may_refuse(&self, status: u16) -> bool {
        status == 401
            || status >= 400
                && (self.inner.choice.refusals.iter())
                    .any(|refusal| refusal.status == u32::from(status))
    }

    /// Why another key may help, when it may. `None` is an answer for the machine.
    #[must_use]
    pub fn refused(&self, status: u16, body: &[u8]) -> Option<Refused> {
        let body = serde_json::from_slice(body).unwrap_or_default();
        let known =
            (self.inner.choice.refusals.iter()).find(|refusal| matches(refusal, status, &body));
        let Some(known) = known else {
            return (status == 401).then(|| Refused::key_ended("the service refuses it"));
        };
        let usual = match known.meaning {
            RelayRefusalMeaning::Request => return None,
            RelayRefusalMeaning::UsedUp => "used up",
            RelayRefusalMeaning::KeyEnded => "the service refuses it",
        };
        Some(Refused {
            reason: known.reason.clone().unwrap_or_else(|| usual.to_owned()),
            meaning: known.meaning,
            ends: known.ends,
        })
    }

    fn doubts(&self) -> MutexGuard<'_, BTreeMap<String, String>> {
        (self.inner.doubts.lock()).unwrap_or_else(PoisonError::into_inner)
    }

    /// Note a refusal that may be the request's fault. It changes nothing but what the owner sees.
    pub fn doubt(&self, turn: &Turn, refused: &Refused) {
        let reason = format!("was refused lately: {}", refused.reason);
        self.doubts().insert(turn.name.clone(), reason);
    }

    /// Have a key rest that was refused.
    pub fn rest(&self, turn: &Turn, refused: Refused, now: u64) {
        self.doubts().remove(&turn.name);
        let mut resting = self.inner.choice.rests.lock();
        let of_api = resting.entry(self.inner.api.clone()).or_default();
        let before = of_api.get(&turn.name).map_or(0, |rest| rest.refusals);
        // Of many requests that were refused together, one counts. One that tried a key that rests
        // tells nothing new.
        if before != turn.refusals || turn.was_resting {
            return;
        }
        let known = refused.ends.and_then(|ends| match ends {
            RelayRefusalEnd::NextMonth => next_month(now),
        });
        let rest = Rest {
            cooldown_until_unix: known.unwrap_or_else(|| now.saturating_add(pause(before))),
            reason: refused.reason,
            ended: refused.meaning == RelayRefusalMeaning::KeyEnded,
            refusals: before.saturating_add(1),
        };
        of_api.insert(turn.name.clone(), rest);
        self.inner.choice.rests.save(&resting);
        drop(resting);
    }

    /// Note that a key works, so that it does not rest any more.
    pub fn works(&self, turn: &Turn) {
        self.doubts().remove(&turn.name);
        if turn.refusals == 0 {
            return;
        }
        let mut resting = self.inner.choice.rests.lock();
        let Some(of_api) = resting.get_mut(&self.inner.api) else {
            return;
        };
        // One that was refused since then rests all the same.
        if (of_api.get(&turn.name)).is_some_and(|rest| rest.refusals == turn.refusals) {
            of_api.remove(&turn.name);
            self.inner.choice.rests.save(&resting);
        }
        drop(resting);
    }

    /// How each key is.
    #[must_use]
    pub fn look(&self, now: u64) -> Vec<KeyLook> {
        let resting = self.inner.choice.rests.lock();
        let of_api = resting.get(&self.inner.api);
        let usable = self.usable().len();
        let doubts = self.doubts();
        let mut is_first = true;
        let look = |(index, (name, _)): (usize, &(String, SharedAccess))| {
            let rest = (of_api.and_then(|keys| keys.get(name))).filter(|rest| !rest.is_over(now));
            let state = if index >= usable {
                KeyState::Off
            } else if rest.is_some() {
                KeyState::Rests
            } else if std::mem::take(&mut is_first)
                || self.inner.choice.strategy == RelayStrategy::RoundRobin
            {
                KeyState::Used
            } else {
                KeyState::Ready
            };
            KeyLook {
                name: name.clone(),
                state,
                reason: rest
                    .map(|rest| &rest.reason)
                    .or_else(|| doubts.get(name))
                    .cloned(),
                cooldown_until_unix: rest.map(|rest| rest.cooldown_until_unix),
            }
        };
        let looks = self.inner.keys.iter().enumerate().map(look).collect();
        drop(doubts);
        drop(resting);
        looks
    }
}

/// A key that one request gets.
///
/// Others leave a key alone that rested and is tried again. When that ends without telling anything
/// about the key, also as the machine goes away, the next request may try it.
pub struct Turn {
    /// The credential.
    pub access: SharedAccess,
    name: String,
    refusals: u32,
    was_resting: bool,
    trial: Option<Trial>,
}

struct Trial {
    keys: Keys,
    begun: u64,
}

impl Drop for Turn {
    fn drop(&mut self) {
        let Some(Trial { keys, begun }) = &self.trial else {
            return;
        };
        let mut resting = keys.inner.choice.rests.lock();
        if let Some(rest) = (resting.get_mut(&keys.inner.api))
            .and_then(|of_api| of_api.get_mut(&self.name))
            // Otherwise it was refused since, or another request tries it.
            .filter(|rest| {
                rest.refusals == self.refusals
                    && rest.cooldown_until_unix == begun.saturating_add(TRIAL_SECONDS)
            })
        {
            rest.cooldown_until_unix = *begun;
        }
        drop(resting);
    }
}

/// The keys for one request.
pub struct Turns<'a> {
    keys: &'a Keys,
    first: usize,
    tried: BTreeSet<usize>,
}

impl Turns<'_> {
    /// The next key that does not rest. When there is none, each one that does is tried once all the
    /// same: it may have credit again, and the machine gets what the service says rather than a guess.
    pub fn next(&mut self, now: u64) -> Option<Turn> {
        let inner = &self.keys.inner;
        let usable = self.keys.usable();
        let count = usable.len();
        let left: Vec<_> = (0..count)
            .map(|step| (self.first % count + step) % count)
            .filter(|index| !self.tried.contains(index))
            .collect();
        let mut resting = inner.choice.rests.lock();
        let of_api = resting.entry(inner.api.clone()).or_default();
        let rest = |index: usize| of_api.get(&usable[index].0);
        let is_free = |index: &usize| rest(*index).is_none_or(|rest| rest.is_over(now));
        let free = left.iter().copied().find(is_free);
        let index = free
            // One that is only used up says more than one that does not count any more.
            .or_else(|| {
                (left.iter().copied()).find(|index| rest(*index).is_some_and(|it| !it.ended))
            })
            .or_else(|| left.first().copied())?;
        self.tried.insert(index);
        let (name, access) = &usable[index];
        let mut refusals = 0;
        let mut trial = None;
        if let Some(rest) = of_api.get_mut(name) {
            refusals = rest.refusals;
            if free.is_some() {
                rest.cooldown_until_unix = now.saturating_add(TRIAL_SECONDS);
                trial = Some(Trial {
                    keys: self.keys.clone(),
                    begun: now,
                });
            }
        }
        drop(resting);
        Some(Turn {
            access: access.clone(),
            name: name.clone(),
            refusals,
            was_resting: free.is_none(),
            trial,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn day(text: &str) -> u64 {
        let time = chrono::DateTime::parse_from_rfc3339(text).expect("time");
        u64::try_from(time.timestamp()).expect("after 1970")
    }

    #[test]
    fn a_month_ends_at_midnight_and_is_not_believed_to_end_as_it_begins() {
        let next = |now| next_month(day(now));
        assert_eq!(
            next("2026-12-29T10:00:00Z"),
            Some(day("2027-01-01T00:00:00Z"))
        );
        assert_eq!(
            next("2027-01-31T23:59:59Z"),
            Some(day("2027-02-01T00:00:00Z"))
        );
        // Otherwise a limit that ends a little late would rest its key for another month.
        assert_eq!(next("2027-02-01T00:00:05Z"), None);
        assert!(next("2027-02-01T02:00:00Z").is_some());
    }

    #[test]
    fn pauses_grow_up_to_a_limit() {
        assert_eq!([0, 1, 2].map(pause), [300, 600, 1200]);
        assert_eq!([7, 100, u32::MAX].map(pause), [LONGEST_PAUSE_SECONDS; 3]);
    }

    #[test]
    fn a_rest_from_a_clock_that_was_wrong_is_over() {
        let now = day("2026-12-01T00:00:00Z");
        let until = |cooldown_until_unix| Rest {
            cooldown_until_unix,
            reason: String::new(),
            ended: false,
            refusals: 1,
        };
        assert!(!until(day("2027-01-01T00:00:00Z")).is_over(now));
        assert!(until(day("2027-02-01T00:00:00Z")).is_over(now));
        assert!(until(now).is_over(now));
    }

    #[test]
    fn a_trial_that_tells_nothing_ends_at_once() {
        struct Unused;
        impl crate::shared_access::Renewer for Unused {
            fn renew(&self, _refused: Option<String>) -> crate::shared_access::Renewal {
                Box::pin(async { Err(crate::shared_access::RenewError::Unavailable) })
            }
        }
        let key = |name: &str| {
            let access = crate::shared_access::AccessToken {
                token: String::new(),
                expires_at: 0,
            };
            (name.to_owned(), SharedAccess::new(access, Unused, || 0))
        };
        let keys = Keys::new("ai".into(), ["a", "b"].map(key).into(), Choice::default());
        let next = |now| keys.turns().next(now).expect("a key");
        keys.rest(&next(1000), Refused::key_ended("refused"), 1000);
        assert_eq!(next(1299).name, "b");
        let trial = next(1300);
        assert_eq!(trial.name, "a");
        // Others wait for what it tells.
        assert_eq!(next(1301).name, "b");
        drop(trial);
        let trial = next(1302);
        assert_eq!(trial.name, "a");
        // One that takes long does not end the trial of another.
        let later = next(1362);
        assert_eq!(later.name, "a");
        drop(trial);
        assert_eq!(next(1363).name, "b");
        keys.rest(&later, Refused::key_ended("refused"), 1364);
        drop(later);
        assert_eq!(next(1365).name, "b");
        assert_eq!(next(1364 + 600).name, "a");
    }

    #[test]
    fn everything_that_a_refusal_names_has_to_be_there() {
        let refusal = RelayRefusal {
            status: 400,
            equals: [("error.type".to_owned(), "invalid".to_owned())].into(),
            begins: [("error.message".to_owned(), "No credit".to_owned())].into(),
            meaning: RelayRefusalMeaning::UsedUp,
            reason: None,
            ends: None,
        };
        let is = |status, kind: &str, message: &str| {
            let body = serde_json::json!({ "error": { "type": kind, "message": message } });
            matches(&refusal, status, &body)
        };
        assert!(is(400, "invalid", "No credit is left"));
        assert!(!is(402, "invalid", "No credit is left"));
        assert!(!is(400, "other", "No credit is left"));
        assert!(!is(400, "invalid", "You wrote: No credit is left"));
        assert!(!matches(&refusal, 400, &Value::Null));
    }
}

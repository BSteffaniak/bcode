//! Spaces out refreshes while the sign-in service answers with server errors.

use std::collections::BTreeMap;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use sha2::{Digest as _, Sha256};

const SHORTEST: Duration = Duration::from_secs(5);
const LONGEST: Duration = Duration::from_mins(5);

struct Failures {
    count: u32,
    retry_at: Instant,
}

/// The waits of this process, by hash of the refresh credential. So a new sign-in never waits.
#[derive(Default)]
pub struct RefreshBackoff(Mutex<BTreeMap<[u8; 32], Failures>>);

impl RefreshBackoff {
    /// How long `credential` still has to wait for its next refresh.
    pub fn remaining(&self, credential: &str) -> Option<Duration> {
        self.failures()
            .get(&key(credential))
            .map(|failures| failures.retry_at.saturating_duration_since(Instant::now()))
            .filter(|remaining| !remaining.is_zero())
    }

    /// Record a server error for `credential`, and return the wait until its next refresh.
    ///
    /// The wait doubles with each error in a row, and is not shorter than what the service
    /// `asked` for, within [`LONGEST`].
    pub fn failed(&self, credential: &str, asked: Option<Duration>) -> Duration {
        let now = Instant::now();
        let mut failures = self.failures();
        failures.retain(|_, failures| now.duration_since(failures.retry_at) < LONGEST);
        let entry = failures.entry(key(credential)).or_insert(Failures {
            count: 0,
            retry_at: now,
        });
        let wait = SHORTEST
            .saturating_mul(2_u32.saturating_pow(entry.count))
            .max(asked.unwrap_or_default())
            .min(LONGEST);
        entry.count = entry.count.saturating_add(1);
        entry.retry_at = now + wait;
        drop(failures);
        wait
    }

    /// Forget the errors of `credential`: the service answered.
    pub fn answered(&self, credential: &str) {
        self.failures().remove(&key(credential));
    }

    fn failures(&self) -> MutexGuard<'_, BTreeMap<[u8; 32], Failures>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Let every wait end now, keeping the count of errors.
    #[cfg(test)]
    pub fn elapse(&self) {
        for failures in self.failures().values_mut() {
            failures.retry_at = Instant::now();
        }
    }
}

fn key(credential: &str) -> [u8; 32] {
    Sha256::digest(credential.as_bytes()).into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn waits_grow_to_a_limit_and_belong_to_one_credential() {
        let backoff = RefreshBackoff::default();
        assert_eq!(backoff.remaining("one"), None);
        assert_eq!(backoff.failed("one", None), SHORTEST);
        assert!(backoff.remaining("one").is_some());
        assert_eq!(backoff.remaining("two"), None);
        assert_eq!(backoff.failed("one", None), SHORTEST * 2);
        let asked = Duration::from_secs(60);
        assert_eq!(backoff.failed("one", Some(asked)), asked);
        for _ in 0..40 {
            backoff.failed("one", None);
        }
        assert_eq!(backoff.failed("one", Some(LONGEST * 2)), LONGEST);
        backoff.answered("one");
        assert_eq!(backoff.remaining("one"), None);
        assert_eq!(backoff.failed("one", None), SHORTEST);
    }
}

//! The monotonic clock this process's bounded waits are judged by.

use std::sync::Arc;
use std::time::Instant;

/// The monotonic clock a bounded wait is judged by: the system's, or one a test holds still
/// until the work reached a known point, so how slowly a loaded machine runs that work cannot
/// decide what the wait sees. Waits re-read it at least every few milliseconds, so moving an
/// injected clock takes effect without waking anything.
#[derive(Clone, Default)]
pub struct WaitClock(Option<Arc<dyn Fn() -> Instant + Send + Sync>>);

impl WaitClock {
    /// A clock that reads `now`.
    #[cfg(test)]
    pub fn injected(now: impl Fn() -> Instant + Send + Sync + 'static) -> Self {
        Self(Some(Arc::new(now)))
    }

    /// The current instant.
    pub fn now(&self) -> Instant {
        self.0.as_ref().map_or_else(Instant::now, |now| now())
    }
}

impl std::fmt::Debug for WaitClock {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(if self.0.is_some() {
            "WaitClock(injected)"
        } else {
            "WaitClock(system)"
        })
    }
}

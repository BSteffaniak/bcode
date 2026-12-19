//! Injectable time.
//!
//! The engine reads time only through a [`Clock`] and waits for deadlines only through it, so
//! durable sleeps can be tested deterministically with a [`ManualClock`].

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use bcode_workflow_models::Timestamp;
use tokio::sync::watch;

/// A source of wall-clock time that can also wait until a time.
#[async_trait]
pub trait Clock: Send + Sync + std::fmt::Debug {
    /// The current time.
    fn now(&self) -> Timestamp;

    /// Resolve once the clock reaches `at`. May resolve late; callers check the clock again.
    async fn sleep_until(&self, at: Timestamp);
}

/// The system clock.
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemClock;

#[async_trait]
impl Clock for SystemClock {
    fn now(&self) -> Timestamp {
        let millis = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |elapsed| {
                u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
            });
        Timestamp(millis)
    }

    async fn sleep_until(&self, at: Timestamp) {
        let wait = at.since(self.now());
        if wait > 0 {
            tokio::time::sleep(Duration::from_millis(wait)).await;
        }
    }
}

/// A clock that moves only when told to.
#[derive(Debug, Clone)]
pub struct ManualClock {
    now: Arc<AtomicU64>,
    changed: Arc<watch::Sender<u64>>,
}

impl ManualClock {
    /// A clock starting at `start`.
    #[must_use]
    pub fn new(start: Timestamp) -> Self {
        let (changed, _) = watch::channel(start.0);
        Self {
            now: Arc::new(AtomicU64::new(start.0)),
            changed: Arc::new(changed),
        }
    }

    /// Move the clock forward by `millis`.
    pub fn advance(&self, millis: u64) {
        let now = self.now.fetch_add(millis, Ordering::SeqCst) + millis;
        self.changed.send_replace(now);
    }

    /// Set the clock to `at`.
    pub fn set(&self, at: Timestamp) {
        self.now.store(at.0, Ordering::SeqCst);
        self.changed.send_replace(at.0);
    }
}

#[async_trait]
impl Clock for ManualClock {
    fn now(&self) -> Timestamp {
        Timestamp(self.now.load(Ordering::SeqCst))
    }

    async fn sleep_until(&self, at: Timestamp) {
        let mut changes = self.changed.subscribe();
        while self.now() < at {
            if changes.changed().await.is_err() {
                return;
            }
        }
    }
}

//! A followed feed as the UI holds it: the latest snapshot and how far to trust it.

use bcode_workflow_ui_models::FeedState;
use tokio::sync::mpsc::error::TryRecvError;

use crate::host::{Feed, FeedEvent, HostError};

/// Events drained from one feed per poll, so a flooding host cannot stall a frame.
const DRAIN_LIMIT: usize = 256;

/// What a view shows for a feed: loading, failed to subscribe, or the latest snapshot.
#[derive(Debug)]
pub struct Live<T> {
    feed: Option<Feed<T>>,
    snapshot: Option<T>,
    state: FeedState,
    error: Option<String>,
}

impl<T> Default for Live<T> {
    fn default() -> Self {
        Self {
            feed: None,
            snapshot: None,
            state: FeedState::Live,
            error: None,
        }
    }
}

/// What one poll of a feed found.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Polled {
    /// A new snapshot arrived.
    pub fresh: bool,
    /// Anything visible changed (a snapshot or the feed state).
    pub changed: bool,
}

/// What the UI shows for a feed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase<'a> {
    /// No snapshot has arrived yet, even when [`Live::state`] says the feed is disconnected.
    Loading,
    /// The subscription failed.
    Failed(&'a str),
    /// A snapshot is on screen.
    Ready,
}

impl<T> Live<T> {
    /// Follow the feed `subscribe` returns (replacing any earlier one).
    pub fn subscribe(&mut self, subscribe: Result<Feed<T>, HostError>) {
        self.snapshot = None;
        self.state = FeedState::Live;
        match subscribe {
            Ok(feed) => {
                self.feed = Some(feed);
                self.error = None;
            }
            Err(error) => {
                self.feed = None;
                self.error = Some(error.message);
            }
        }
    }

    /// Whether a feed is held or subscribing failed; `false` again once [`Self::poll`] finds
    /// that the host closed the feed.
    #[must_use]
    pub const fn is_subscribed(&self) -> bool {
        self.feed.is_some() || self.error.is_some()
    }

    /// Drain pending events, at most 256 a call. A closed feed becomes disconnected.
    pub fn poll(&mut self) -> Polled {
        let Some(feed) = self.feed.as_mut() else {
            return Polled::default();
        };
        let mut changed = false;
        let mut fresh = 0usize;
        for _ in 0..DRAIN_LIMIT {
            match feed.events.try_recv() {
                Ok(FeedEvent::Snapshot(snapshot)) => {
                    self.snapshot = Some(snapshot);
                    self.state = FeedState::Live;
                    fresh += 1;
                    changed = true;
                }
                Ok(FeedEvent::State(state)) => {
                    changed |= self.state != state;
                    self.state = state;
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    self.feed = None;
                    let state = FeedState::Disconnected {
                        reason: "the host closed the feed".to_owned(),
                    };
                    changed |= self.state != state;
                    self.state = state;
                    break;
                }
            }
        }
        Polled {
            fresh: fresh > 0,
            changed,
        }
    }

    /// The latest snapshot.
    #[must_use]
    pub const fn snapshot(&self) -> Option<&T> {
        self.snapshot.as_ref()
    }

    /// How far to trust it.
    #[must_use]
    pub const fn state(&self) -> &FeedState {
        &self.state
    }

    /// Loading, failed or ready.
    #[must_use]
    pub fn phase(&self) -> Phase<'_> {
        if self.snapshot.is_some() {
            Phase::Ready
        } else if let Some(error) = &self.error {
            Phase::Failed(error)
        } else {
            Phase::Loading
        }
    }
}

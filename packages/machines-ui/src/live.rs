//! A followed feed as the UI holds it: the latest snapshot and how far to trust it.

use tokio::sync::mpsc::error::TryRecvError;

use crate::host::{Feed, FeedEvent, FeedState, HostError};

/// Events drained from one feed per poll, so a flooding host cannot stall a frame.
const DRAIN_LIMIT: usize = 256;

/// What a view shows for a feed: loading, failed to subscribe, or the latest snapshot.
#[derive(Debug)]
pub struct Live<T> {
    feed: Option<Feed<T>>,
    snapshot: Option<T>,
    state: FeedState,
    error: Option<String>,
    /// What came since the last frame was drawn.
    arrived: Option<T>,
    arrived_state: Option<FeedState>,
}

impl<T> Default for Live<T> {
    fn default() -> Self {
        Self {
            feed: None,
            snapshot: None,
            state: FeedState::Live,
            error: None,
            arrived: None,
            arrived_state: None,
        }
    }
}

/// What the UI shows for a feed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase<'a> {
    /// Subscribed; nothing has arrived yet.
    Loading,
    /// The subscription or the first answer failed.
    Failed(&'a str),
    /// A snapshot is on screen.
    Ready,
}

impl<T> Live<T> {
    /// Follow the feed `subscribe` returns (replacing any earlier one).
    pub fn subscribe(&mut self, subscribe: Result<Feed<T>, HostError>) {
        *self = Self::default();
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

    /// Follow this feed from now on, and show what is known until it brings something.
    pub fn resume(&mut self, subscribe: Result<Feed<T>, HostError>) {
        let known = self.snapshot.take();
        self.subscribe(subscribe);
        self.snapshot = known;
        if let Some(error) = self.error.clone() {
            self.state = FeedState::Disconnected { reason: error };
        }
    }

    /// Follow nothing, and keep what is known.
    pub fn rest(&mut self) {
        self.poll();
        self.take();
        self.feed = None;
        self.state = FeedState::Live;
    }

    /// Drain pending events, at most 256 a call. A closed feed becomes disconnected. Returns
    /// whether something waits for [`Self::take`].
    pub fn poll(&mut self) -> bool {
        for _ in 0..DRAIN_LIMIT {
            let Some(feed) = self.feed.as_mut() else {
                break;
            };
            let state = match feed.events.try_recv() {
                Ok(FeedEvent::Snapshot(snapshot)) => {
                    self.arrived = Some(snapshot);
                    FeedState::Live
                }
                Ok(FeedEvent::State(state)) => state,
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    self.feed = None;
                    FeedState::Disconnected {
                        reason: "the host closed the feed".to_owned(),
                    }
                }
            };
            self.arrived_state = (self.state != state).then_some(state);
        }
        self.arrived.is_some() || self.arrived_state.is_some()
    }

    /// Show what arrived. Returns whether there is another snapshot.
    pub fn take(&mut self) -> bool {
        if let Some(state) = self.arrived_state.take() {
            self.state = state;
        }
        let arrived = self.arrived.take();
        let fresh = arrived.is_some();
        if fresh {
            self.snapshot = arrived;
        }
        fresh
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
        } else if let Some(error) = self.error.as_deref().or_else(|| self.state.reason()) {
            Phase::Failed(error)
        } else {
            Phase::Loading
        }
    }
}

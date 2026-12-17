//! Serving plugin service change notifications.
//!
//! A plugin that pushes changes of one of its service interfaces keeps a [`NotificationFeed`],
//! calls [`NotificationFeed::notify`] whenever its data changes (typically from its own watcher
//! thread), and answers the host's
//! [`OP_WATCH_NOTIFICATIONS`](bcode_plugin_models::notification::OP_WATCH_NOTIFICATIONS)
//! invocation with [`NotificationFeed::serve`]. The plugin must be a
//! [`ConcurrentRustPlugin`](crate::ConcurrentRustPlugin): the watch stays open for as long as
//! the host consumes it, and it occupies one of the plugin's declared concurrency slots.
//!
//! The contract is defined in [`bcode_plugin_models::notification`].

use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::Duration;

pub use bcode_plugin_models::notification::{
    MAX_NOTIFICATION_SCOPES, OP_WATCH_NOTIFICATIONS, PluginNotification, WatchNotificationsRequest,
    normalize_scopes, supported_notification_version,
};

use crate::{NativeServiceContext, ServiceResponse};

/// Changes remembered for computing a watch's coalesced scopes.
const FEED_LOG: usize = 64;
/// How long a served watch waits for further changes after the first one, so a burst (one git
/// operation touching several files, for example) becomes one notification.
const SETTLE: Duration = Duration::from_millis(50);
/// Longest a served watch blocks before re-checking host cancellation, which exposes no wake.
const CANCELLATION_CHECK: Duration = Duration::from_millis(250);

#[derive(Debug, Default)]
struct FeedState {
    revision: u64,
    /// `(revision, scopes)` of the latest changes, oldest first.
    log: VecDeque<(u64, Option<Vec<String>>)>,
}

impl FeedState {
    /// Scopes changed after `revision`: `None` for "anything", including when the log no longer
    /// reaches back far enough.
    fn scopes_since(&self, revision: u64) -> Option<Vec<String>> {
        let oldest = self.log.front().map_or(self.revision, |(at, _)| *at);
        if oldest > revision.saturating_add(1) {
            return None;
        }
        let mut scopes = Vec::new();
        for (_, changed) in self.log.iter().filter(|(at, _)| *at > revision) {
            scopes.extend(changed.as_ref()?.iter().cloned());
        }
        normalize_scopes(Some(scopes))
    }
}

#[derive(Debug, Default)]
struct Shared {
    state: Mutex<FeedState>,
    changed: Condvar,
}

/// A plugin's record of changes to one service interface's data, served to the host as a
/// notification stream. Clones share the feed; it is cheap to bump from any thread.
#[derive(Debug, Clone, Default)]
pub struct NotificationFeed {
    shared: Arc<Shared>,
}

impl NotificationFeed {
    /// An empty feed at revision zero.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn state(&self) -> std::sync::MutexGuard<'_, FeedState> {
        self.shared
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// The current revision, incremented by every change.
    #[must_use]
    pub fn revision(&self) -> u64 {
        self.state().revision
    }

    fn record(&self, scopes: Option<Vec<String>>) {
        let mut state = self.state();
        state.revision = state.revision.wrapping_add(1);
        let revision = state.revision;
        state.log.push_back((revision, scopes));
        while state.log.len() > FEED_LOG {
            state.log.pop_front();
        }
        drop(state);
        self.shared.changed.notify_all();
    }

    /// Record that the named scopes changed, in the interface's own scope vocabulary.
    pub fn notify<I, S>(&self, scopes: I)
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.record(Some(scopes.into_iter().map(Into::into).collect()));
    }

    /// Record that anything may have changed.
    pub fn notify_everything(&self) {
        self.record(None);
    }

    /// Wait until the revision differs from `seen` or `cancelled` reports true. Returns the new
    /// revision, or `None` once cancelled.
    fn wait_change(&self, seen: u64, cancelled: &dyn Fn() -> bool) -> Option<u64> {
        let mut state = self.state();
        loop {
            if cancelled() {
                return None;
            }
            if state.revision != seen {
                return Some(state.revision);
            }
            state = self
                .shared
                .changed
                .wait_timeout(state, CANCELLATION_CHECK)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }

    /// Serve one host watch invocation: emit an initial notification, then one coalesced
    /// notification per change until the host cancels the invocation or stops consuming it.
    ///
    /// Emitting waits for the host's event credit, so a slow host never makes the feed queue:
    /// changes made meanwhile are folded into the next notification. Blocks the calling
    /// invocation thread for the life of the watch.
    #[must_use]
    pub fn serve(&self, context: &NativeServiceContext) -> ServiceResponse {
        let request = if context.request.payload.is_empty() {
            WatchNotificationsRequest::default()
        } else {
            match context.request.payload_json::<WatchNotificationsRequest>() {
                Ok(request) => request,
                Err(error) => return ServiceResponse::error("invalid_request", error.to_string()),
            }
        };
        if !supported_notification_version(request.contract_version) {
            return ServiceResponse::error(
                "unsupported_contract_version",
                format!(
                    "unsupported notification contract version {}",
                    request.contract_version
                ),
            );
        }
        if !context.events.is_available() {
            return ServiceResponse::error(
                "notifications_unavailable",
                "the host did not open an event stream for this watch",
            );
        }
        let cancellation = context.cancellation.clone();
        let cancelled = move || cancellation.is_cancelled();
        let mut emitted = self.revision();
        if emit(context, &PluginNotification::everything(emitted)).is_err() {
            return ended();
        }
        while let Some(revision) = self.wait_change(emitted, &cancelled) {
            // Fold a burst of changes into one notification.
            if context.cancellation.wait_cancelled(SETTLE) {
                break;
            }
            let state = self.state();
            let notification = PluginNotification {
                scopes: state.scopes_since(emitted),
                revision: state.revision.max(revision),
                ..PluginNotification::everything(0)
            };
            drop(state);
            if emit(context, &notification).is_err() {
                break;
            }
            emitted = notification.revision;
        }
        ended()
    }
}

fn emit(context: &NativeServiceContext, notification: &PluginNotification) -> Result<(), String> {
    let payload = serde_json::to_vec(notification).map_err(|error| error.to_string())?;
    context.events.try_emit(&payload)
}

fn ended() -> ServiceResponse {
    ServiceResponse::text("notification watch ended")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scopes_coalesce_since_a_revision_and_widen_when_unknown() {
        let feed = NotificationFeed::new();
        let start = feed.revision();
        feed.notify(["nodes"]);
        feed.notify(["decorations", "nodes"]);
        assert_eq!(
            feed.state().scopes_since(start),
            Some(vec!["decorations".to_owned(), "nodes".to_owned()])
        );
        let latest = feed.revision();
        assert_eq!(feed.state().scopes_since(latest), Some(Vec::new()));
        feed.notify_everything();
        assert_eq!(feed.state().scopes_since(start), None);
        let latest = feed.revision();
        assert_eq!(
            feed.state().scopes_since(latest - 1),
            None,
            "the latest change was unscoped"
        );
    }

    #[test]
    fn a_log_that_no_longer_reaches_back_reports_everything() {
        let feed = NotificationFeed::new();
        for _ in 0..FEED_LOG + 2 {
            feed.notify(["nodes"]);
        }
        assert_eq!(feed.state().scopes_since(0), None);
        let latest = feed.revision();
        assert_eq!(
            feed.state().scopes_since(latest - 2),
            Some(vec!["nodes".to_owned()])
        );
    }

    #[test]
    fn waiting_wakes_on_change_and_stops_on_cancellation() {
        let feed = NotificationFeed::new();
        let notifier = feed.clone();
        let thread = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            notifier.notify(["nodes"]);
        });
        assert_eq!(feed.wait_change(0, &|| false), Some(1));
        thread.join().unwrap();
        assert_eq!(feed.wait_change(1, &|| true), None);
    }
}

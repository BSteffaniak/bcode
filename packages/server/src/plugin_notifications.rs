//! Daemon-side fan-out of plugin service change notifications.
//!
//! The first subscription to an interface opens one notification stream per loaded provider
//! (`PluginRuntimeHost::open_notification_stream`); later subscriptions share them, and the
//! last one to leave stops them. Each provider's stream folds every notification into shared
//! state: its stream status, a contiguous sequence, the latest revision and a bounded log of
//! changed scopes. Subscribers are woken through a watch channel and build their own complete
//! replacement when they are ready for it, so a slow subscriber coalesces instead of queueing,
//! and the scopes it receives are computed relative to what it was last sent.
//!
//! A stream that fails is reopened with back-off under a new stream identity, which tells
//! subscribers to resynchronize that provider. A provider that does not implement the watch
//! operation is reported as unsupported and is not retried. Nothing here is plugin-specific:
//! what scopes mean belongs to the interface.

use bcode_plugin::{PluginLoadError, PluginRuntimeHost, StreamingServiceInvocationEvent};
use bcode_plugin_models::notification::{
    MAX_NOTIFICATION_MESSAGE_BYTES, MAX_NOTIFICATION_PROVIDERS, PluginNotificationProvider,
    PluginNotificationSnapshot, PluginNotificationStatus, normalize_scopes, valid_scope,
};
use bcode_session_models::application::SessionApplicationFailure as Failure;
use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use tokio::sync::watch;

/// Largest encoded snapshot one plugin notification delivery carries.
pub const MAX_SNAPSHOT_BYTES: usize = 256 * 1024;
/// Notifications remembered per provider for computing a subscriber's changed scopes.
const CHANGE_LOG: usize = 64;
/// First and longest wait before reopening a failed stream.
const RETRY_INITIAL: Duration = Duration::from_secs(1);
const RETRY_MAX: Duration = Duration::from_secs(60);

fn failure(code: &str, message: &str) -> Failure {
    Failure {
        code: code.into(),
        message: message.into(),
    }
}

fn bounded(message: &str) -> String {
    let mut end = message.len().min(MAX_NOTIFICATION_MESSAGE_BYTES);
    while !message.is_char_boundary(end) {
        end -= 1;
    }
    message[..end].to_owned()
}

#[derive(Debug, Clone)]
struct ProviderState {
    stream: u64,
    status: PluginNotificationStatus,
    sequence: u64,
    revision: Option<u64>,
    /// `(sequence, scopes)` of the latest notifications, oldest first.
    log: VecDeque<(u64, Option<Vec<String>>)>,
}

impl ProviderState {
    /// Scopes changed by notifications after `since`; `None` when unknown or unbounded.
    fn scopes_since(&self, since: u64) -> Option<Vec<String>> {
        let oldest = self.log.front().map_or(self.sequence, |(at, _)| *at);
        if oldest > since.saturating_add(1) {
            return None;
        }
        let mut scopes = Vec::new();
        for (_, changed) in self.log.iter().filter(|(at, _)| *at > since) {
            scopes.extend(changed.as_ref()?.iter().cloned());
        }
        normalize_scopes(Some(scopes))
    }
}

/// One interface's shared notification state.
struct InterfaceFeed {
    interface_id: String,
    providers: Mutex<BTreeMap<String, ProviderState>>,
    version: watch::Sender<u64>,
    stop: watch::Sender<bool>,
    subscribers: Mutex<usize>,
}

impl InterfaceFeed {
    fn providers(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, ProviderState>> {
        self.providers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn update(&self, plugin_id: &str, apply: impl FnOnce(&mut ProviderState)) {
        if let Some(provider) = self.providers().get_mut(plugin_id) {
            apply(provider);
        }
        self.version
            .send_modify(|version| *version = version.wrapping_add(1));
    }
}

/// Daemon-wide registry of plugin notification feeds, keyed by interface.
pub struct PluginNotificationHub {
    feeds: Mutex<BTreeMap<String, Arc<InterfaceFeed>>>,
    next_stream: Arc<AtomicU64>,
}

impl Default for PluginNotificationHub {
    fn default() -> Self {
        // Stream identities start from the clock so a consumer that reconnects to a
        // replacement daemon cannot mistake a new stream for one it already applied.
        let seed = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(1, |elapsed| {
                u64::try_from(elapsed.as_micros()).unwrap_or(u64::MAX / 2)
            });
        Self {
            feeds: Mutex::default(),
            next_stream: Arc::new(AtomicU64::new(seed)),
        }
    }
}

impl std::fmt::Debug for PluginNotificationHub {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PluginNotificationHub")
            .finish_non_exhaustive()
    }
}

impl PluginNotificationHub {
    fn feeds(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, Arc<InterfaceFeed>>> {
        self.feeds.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Subscribe to `interface_id`'s notifications, opening its provider streams when this is
    /// the first subscriber.
    ///
    /// # Errors
    ///
    /// Rejects an invalid interface identifier.
    pub fn subscribe(
        self: &Arc<Self>,
        runtime: &PluginRuntimeHost,
        interface_id: &str,
    ) -> Result<PluginNotificationSubscriber, Failure> {
        if !valid_scope(interface_id) {
            return Err(failure(
                "session_subscription_invalid_target",
                "Plugin notification interface identifier is invalid.",
            ));
        }
        let mut feeds = self.feeds();
        let feed = Arc::clone(
            feeds
                .entry(interface_id.to_owned())
                .or_insert_with(|| self.open_feed(runtime, interface_id)),
        );
        *feed
            .subscribers
            .lock()
            .unwrap_or_else(PoisonError::into_inner) += 1;
        drop(feeds);
        Ok(PluginNotificationSubscriber {
            hub: Arc::downgrade(self),
            version: feed.version.subscribe(),
            feed,
            delivered: BTreeMap::new(),
            first: true,
        })
    }

    fn open_feed(&self, runtime: &PluginRuntimeHost, interface_id: &str) -> Arc<InterfaceFeed> {
        let mut plugins: Vec<String> = runtime
            .service_summaries()
            .into_iter()
            .filter(|(_, service)| service.interface_id == interface_id)
            .map(|(plugin_id, _)| plugin_id)
            .collect();
        plugins.sort();
        plugins.dedup();
        plugins.truncate(MAX_NOTIFICATION_PROVIDERS);
        let providers = plugins
            .iter()
            .map(|plugin_id| {
                (
                    plugin_id.clone(),
                    ProviderState {
                        stream: self.next_stream.fetch_add(1, Ordering::Relaxed),
                        status: PluginNotificationStatus::Starting,
                        sequence: 0,
                        revision: None,
                        log: VecDeque::new(),
                    },
                )
            })
            .collect();
        let feed = Arc::new(InterfaceFeed {
            interface_id: interface_id.to_owned(),
            providers: Mutex::new(providers),
            version: watch::channel(0).0,
            stop: watch::channel(false).0,
            subscribers: Mutex::new(0),
        });
        for plugin_id in plugins {
            tokio::spawn(run_provider(
                runtime.clone(),
                Arc::clone(&feed),
                plugin_id,
                Arc::clone(&self.next_stream),
            ));
        }
        feed
    }

    /// Forget one subscriber; the last one stops the interface's streams.
    fn release(&self, feed: &Arc<InterfaceFeed>) {
        let mut feeds = self.feeds();
        let mut subscribers = feed
            .subscribers
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        *subscribers = subscribers.saturating_sub(1);
        if *subscribers == 0 {
            if feeds
                .get(&feed.interface_id)
                .is_some_and(|current| Arc::ptr_eq(current, feed))
            {
                feeds.remove(&feed.interface_id);
            }
            feed.stop.send_replace(true);
        }
        drop(subscribers);
        drop(feeds);
    }

    #[cfg(test)]
    pub fn feed_count(&self) -> usize {
        self.feeds().len()
    }
}

impl Drop for PluginNotificationHub {
    fn drop(&mut self) {
        // Subscribers that are left cannot give their feed back any more.
        for feed in self.feeds().values() {
            feed.stop.send_replace(true);
        }
    }
}

/// One subscription's view of an interface feed. Dropping it releases the feed.
pub struct PluginNotificationSubscriber {
    hub: std::sync::Weak<PluginNotificationHub>,
    feed: Arc<InterfaceFeed>,
    version: watch::Receiver<u64>,
    /// `(stream, sequence)` last delivered per provider.
    delivered: BTreeMap<String, (u64, u64)>,
    first: bool,
}

impl PluginNotificationSubscriber {
    /// The next complete replacement: immediately for the first call, then once anything
    /// changed since the previous one was built.
    pub async fn next(&mut self) -> PluginNotificationSnapshot {
        if !self.first {
            // The feed outlives this subscriber, so its sender is never dropped first.
            let _ = self.version.changed().await;
        }
        self.first = false;
        self.version.borrow_and_update();
        self.snapshot()
    }

    fn snapshot(&mut self) -> PluginNotificationSnapshot {
        let providers = self.feed.providers().clone();
        let mut snapshot = PluginNotificationSnapshot {
            interface_id: self.feed.interface_id.clone(),
            providers: providers
                .iter()
                .map(|(plugin_id, state)| {
                    let since = match self.delivered.get(plugin_id) {
                        Some((stream, sequence)) if *stream == state.stream => *sequence,
                        _ => 0,
                    };
                    PluginNotificationProvider {
                        plugin_id: plugin_id.clone(),
                        stream: state.stream,
                        status: state.status.clone(),
                        sequence: state.sequence,
                        revision: state.revision,
                        since_sequence: since,
                        scopes: state.scopes_since(since),
                    }
                })
                .collect(),
        };
        let encoded = serde_json::to_vec(&snapshot).map_or(usize::MAX, |bytes| bytes.len());
        if encoded > MAX_SNAPSHOT_BYTES {
            // Widening is always safe: subscribers re-read more.
            for provider in &mut snapshot.providers {
                provider.scopes = None;
            }
        }
        self.delivered = snapshot
            .providers
            .iter()
            .map(|provider| {
                (
                    provider.plugin_id.clone(),
                    (provider.stream, provider.sequence),
                )
            })
            .collect();
        snapshot
    }
}

impl Drop for PluginNotificationSubscriber {
    fn drop(&mut self) {
        if let Some(hub) = self.hub.upgrade() {
            hub.release(&self.feed);
        }
    }
}

enum StreamEnd {
    Stopped,
    Unsupported,
    Failed { code: String, message: String },
}

/// Keep one provider's stream open until the feed stops, reopening it with back-off.
async fn run_provider(
    runtime: PluginRuntimeHost,
    feed: Arc<InterfaceFeed>,
    plugin_id: String,
    next_stream: Arc<AtomicU64>,
) {
    let mut stop = feed.stop.subscribe();
    let mut backoff = RETRY_INITIAL;
    let mut first = true;
    loop {
        if !first {
            let stream = next_stream.fetch_add(1, Ordering::Relaxed);
            feed.update(&plugin_id, |provider| {
                provider.stream = stream;
                provider.status = PluginNotificationStatus::Starting;
                provider.sequence = 0;
                provider.revision = None;
                provider.log.clear();
            });
        }
        first = false;
        let end = tokio::select! {
            biased;
            _ = stop.wait_for(|stopped| *stopped) => StreamEnd::Stopped,
            end = serve_stream(&runtime, &feed, &plugin_id, &mut backoff) => end,
        };
        match end {
            StreamEnd::Stopped => return,
            StreamEnd::Unsupported => {
                feed.update(&plugin_id, |provider| {
                    provider.status = PluginNotificationStatus::Unsupported;
                });
                return;
            }
            StreamEnd::Failed { code, message } => {
                tracing::debug!(
                    target: "bcode_server::plugin_notifications",
                    plugin_id = %plugin_id,
                    interface_id = %feed.interface_id,
                    code = %code,
                    "plugin notification stream ended; reopening"
                );
                feed.update(&plugin_id, |provider| {
                    provider.status = PluginNotificationStatus::Unavailable {
                        code,
                        message: bounded(&message),
                    };
                });
            }
        }
        tokio::select! {
            biased;
            _ = stop.wait_for(|stopped| *stopped) => return,
            () = tokio::time::sleep(backoff) => {}
        }
        backoff = (backoff * 2).min(RETRY_MAX);
    }
}

/// Open one stream and fold its notifications into the feed until it ends. Dropping the
/// returned future (the feed stopped) drops the stream, which cancels the provider's watch.
async fn serve_stream(
    runtime: &PluginRuntimeHost,
    feed: &InterfaceFeed,
    plugin_id: &str,
    backoff: &mut Duration,
) -> StreamEnd {
    let mut stream = match runtime
        .open_notification_stream(plugin_id, &feed.interface_id)
        .await
    {
        Ok(stream) => stream,
        Err(PluginLoadError::NotificationStreamUnsupported { .. }) => {
            return StreamEnd::Unsupported;
        }
        Err(error) => {
            return StreamEnd::Failed {
                code: "notification_stream_unavailable".into(),
                message: error.to_string(),
            };
        }
    };
    let end = fold_stream(&mut stream, feed, plugin_id, backoff).await;
    drop(stream);
    end
}

/// Fold one open stream's notifications into the feed until it ends.
async fn fold_stream(
    stream: &mut bcode_plugin::PluginNotificationStream,
    feed: &InterfaceFeed,
    plugin_id: &str,
    backoff: &mut Duration,
) -> StreamEnd {
    let mut received = false;
    loop {
        match stream.next_event().await {
            Ok(StreamingServiceInvocationEvent::Event(payload)) => {
                match bcode_plugin_models::notification::decode(&payload) {
                    Ok(notification) => {
                        received = true;
                        *backoff = RETRY_INITIAL;
                        feed.update(plugin_id, |provider| {
                            provider.status = PluginNotificationStatus::Live;
                            provider.sequence += 1;
                            provider.revision = Some(notification.revision);
                            provider
                                .log
                                .push_back((provider.sequence, notification.scopes));
                            while provider.log.len() > CHANGE_LOG {
                                provider.log.pop_front();
                            }
                        });
                    }
                    Err(message) => {
                        stream.cancel();
                        return StreamEnd::Failed {
                            code: "notification_malformed".into(),
                            message,
                        };
                    }
                }
            }
            Ok(StreamingServiceInvocationEvent::Response(Ok(response))) => {
                return match response.error {
                    Some(error)
                        if !received
                            && bcode_plugin_sdk::is_unsupported_service_code(&error.code) =>
                    {
                        StreamEnd::Unsupported
                    }
                    Some(error) => StreamEnd::Failed {
                        code: error.code,
                        message: error.message,
                    },
                    None => StreamEnd::Failed {
                        code: "notification_stream_ended".into(),
                        message: "The provider ended its notification stream.".into(),
                    },
                };
            }
            Ok(StreamingServiceInvocationEvent::Response(Err(error))) | Err(error) => {
                return StreamEnd::Failed {
                    code: "notification_stream_failed".into(),
                    message: error.to_string(),
                };
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(sequence: u64, log: &[(u64, Option<&[&str]>)]) -> ProviderState {
        ProviderState {
            stream: 1,
            status: PluginNotificationStatus::Live,
            sequence,
            revision: Some(sequence),
            log: log
                .iter()
                .map(|(at, scopes)| {
                    (
                        *at,
                        scopes
                            .map(|scopes| scopes.iter().map(|scope| (*scope).to_owned()).collect()),
                    )
                })
                .collect(),
        }
    }

    #[test]
    fn scopes_are_computed_relative_to_what_was_delivered() {
        let provider = state(
            3,
            &[(1, Some(&["a"])), (2, Some(&["b"])), (3, Some(&["a"]))],
        );
        assert_eq!(
            provider.scopes_since(1),
            Some(vec!["a".to_owned(), "b".to_owned()])
        );
        assert_eq!(provider.scopes_since(3), Some(Vec::new()));
        let unscoped = state(2, &[(1, Some(&["a"])), (2, None)]);
        assert_eq!(unscoped.scopes_since(1), None);
        // The log no longer reaches back to the delivered sequence.
        let trimmed = state(9, &[(8, Some(&["a"])), (9, Some(&["b"]))]);
        assert_eq!(trimmed.scopes_since(3), None);
        assert_eq!(trimmed.scopes_since(7), Some(vec!["a".into(), "b".into()]));
    }

    #[test]
    fn messages_are_bounded_on_a_character_boundary() {
        let long = "é".repeat(MAX_NOTIFICATION_MESSAGE_BYTES);
        let message = bounded(&long);
        assert!(message.len() <= MAX_NOTIFICATION_MESSAGE_BYTES);
        assert!(message.chars().all(|character| character == 'é'));
    }
}

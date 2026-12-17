//! Plugin service change notifications: a typed, versioned push channel from a plugin service
//! to the host and on to subscribed clients.
//!
//! Any plugin service interface can push "my data changed" notifications instead of being
//! polled. The host opens one long-lived invocation of [`OP_WATCH_NOTIFICATIONS`] on each
//! provider of an interface that clients subscribe to; the provider answers it by emitting
//! [`PluginNotification`]s as invocation events until the host cancels the invocation. What a
//! notification's scopes mean is defined by the interface that carries it, not by the host.
//!
//! # Plugin to host
//!
//! * A provider emits one notification as soon as the watch starts (scopes `None`), then one
//!   whenever its data changes.
//! * `revision` is the provider's own opaque data revision; the host passes it through without
//!   assuming any order.
//! * `scopes` names what changed since the provider's previous notification on this watch;
//!   `None` means anything may have changed.
//! * The invocation's event credit window is the backpressure: a provider whose consumer is
//!   behind waits to emit, and coalesces further changes into its next notification.
//! * A provider that does not implement the operation answers it with an error; the host then
//!   reports the provider as [`PluginNotificationStatus::Unsupported`].
//!
//! # Host to client
//!
//! Clients receive [`PluginNotificationSnapshot`]s: complete replacements listing every loaded
//! provider of the interface with its stream status, so provider additions and removals are
//! pushed as well. Each provider carries a host-assigned `stream` identity and a contiguous
//! `sequence` of notifications received on that stream. A consumer applies a provider entry as
//! follows:
//!
//! * a provider that is new, or whose `stream` differs from the one last applied, is
//!   resynchronized in full: its stream restarted, so changes may have been missed;
//! * an unchanged `sequence` means nothing changed;
//! * otherwise `scopes` lists everything that changed after `since_sequence`. When
//!   `since_sequence` is the sequence the consumer last applied and `scopes` is present, the
//!   consumer re-reads only those scopes; in every other case it re-reads everything.
//!
//! Snapshots are state transfer, not a durable resume protocol: after a lost connection, a
//! consumer resubscribes and resynchronizes once from the first snapshot.

use serde::{Deserialize, Serialize};

/// Operation every notifying service interface answers with a notification stream.
pub const OP_WATCH_NOTIFICATIONS: &str = "bcode.watch_notifications";
/// Current notification contract version.
pub const PLUGIN_NOTIFICATION_CONTRACT_VERSION: u32 = 1;
/// Oldest notification contract version hosts accept.
pub const MIN_PLUGIN_NOTIFICATION_CONTRACT_VERSION: u32 = 1;
/// Maximum scopes named by one notification or delivered change.
pub const MAX_NOTIFICATION_SCOPES: usize = 64;
/// Maximum UTF-8 bytes of one scope.
pub const MAX_NOTIFICATION_SCOPE_BYTES: usize = 256;
/// Maximum encoded bytes of one notification event.
pub const MAX_NOTIFICATION_BYTES: usize = 32 * 1024;
/// Maximum providers listed for one interface.
pub const MAX_NOTIFICATION_PROVIDERS: usize = 64;
/// Maximum UTF-8 bytes of a status message.
pub const MAX_NOTIFICATION_MESSAGE_BYTES: usize = 512;

/// Whether `version` is a notification contract version hosts accept.
#[must_use]
pub const fn supported_notification_version(version: u32) -> bool {
    version >= MIN_PLUGIN_NOTIFICATION_CONTRACT_VERSION
        && version <= PLUGIN_NOTIFICATION_CONTRACT_VERSION
}

/// Whether `scope` is a valid scope: 1..=[`MAX_NOTIFICATION_SCOPE_BYTES`] bytes without control
/// characters.
#[must_use]
pub fn valid_scope(scope: &str) -> bool {
    !scope.is_empty()
        && scope.len() <= MAX_NOTIFICATION_SCOPE_BYTES
        && !scope.chars().any(char::is_control)
}

/// Sort and de-duplicate scopes, or widen them to "everything" (`None`) when one is invalid or
/// there are more than [`MAX_NOTIFICATION_SCOPES`]. Widening is always safe: it only makes a
/// consumer re-read more.
#[must_use]
pub fn normalize_scopes(scopes: Option<Vec<String>>) -> Option<Vec<String>> {
    let mut scopes = scopes?;
    if !scopes.iter().all(|scope| valid_scope(scope)) {
        return None;
    }
    scopes.sort();
    scopes.dedup();
    (scopes.len() <= MAX_NOTIFICATION_SCOPES).then_some(scopes)
}

/// Request payload of [`OP_WATCH_NOTIFICATIONS`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct WatchNotificationsRequest {
    /// Notification contract version the host speaks.
    pub contract_version: u32,
}

impl Default for WatchNotificationsRequest {
    fn default() -> Self {
        Self {
            contract_version: PLUGIN_NOTIFICATION_CONTRACT_VERSION,
        }
    }
}

/// One change notification, emitted by a provider as an event of its watch invocation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginNotification {
    /// Notification contract version of this event.
    pub contract_version: u32,
    /// The provider's opaque data revision after the change.
    pub revision: u64,
    /// What changed since the previous notification on this watch, in the interface's
    /// vocabulary; `None` means anything may have changed.
    #[serde(default)]
    pub scopes: Option<Vec<String>>,
}

impl PluginNotification {
    /// A notification that anything may have changed.
    #[must_use]
    pub const fn everything(revision: u64) -> Self {
        Self {
            contract_version: PLUGIN_NOTIFICATION_CONTRACT_VERSION,
            revision,
            scopes: None,
        }
    }

    /// Decode, version-check and normalize one notification event.
    ///
    /// # Errors
    ///
    /// Returns an error when the event is larger than [`MAX_NOTIFICATION_BYTES`], does not
    /// decode, or uses an unsupported contract version.
    pub fn decode(payload: &[u8]) -> Result<Self, String> {
        if payload.len() > MAX_NOTIFICATION_BYTES {
            return Err("notification too large".to_owned());
        }
        let mut notification: Self =
            serde_json::from_slice(payload).map_err(|error| error.to_string())?;
        if !supported_notification_version(notification.contract_version) {
            return Err(format!(
                "unsupported notification contract version {}",
                notification.contract_version
            ));
        }
        notification.scopes = normalize_scopes(notification.scopes.take());
        Ok(notification)
    }
}

/// The state of one provider's notification stream.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PluginNotificationStatus {
    /// The host is opening the stream; no notification arrived yet.
    Starting,
    /// The provider confirmed the stream with its first notification.
    Live,
    /// The provider does not push notifications; its data is read once per resynchronization.
    Unsupported,
    /// The stream failed; the host reopens it with back-off under a new `stream` identity.
    Unavailable {
        /// Stable failure code.
        code: String,
        /// Bounded, secret-safe message.
        message: String,
    },
}

/// One provider of the subscribed interface.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginNotificationProvider {
    /// The providing plugin.
    pub plugin_id: String,
    /// Host-assigned identity of the provider's current stream. A new value means the stream
    /// restarted and earlier changes may have been missed.
    pub stream: u64,
    /// Stream status.
    pub status: PluginNotificationStatus,
    /// Notifications received on this stream.
    pub sequence: u64,
    /// The provider's latest reported revision on this stream.
    #[serde(default)]
    pub revision: Option<u64>,
    /// The sequence `scopes` is relative to: the sequence previously delivered for this
    /// provider and stream on this subscription, or zero.
    pub since_sequence: u64,
    /// Scopes changed by the notifications after `since_sequence` through `sequence`; `None`
    /// means anything may have changed (or the host could not bound the set).
    #[serde(default)]
    pub scopes: Option<Vec<String>>,
}

/// Complete replacement of one interface's notification state, delivered to subscribers.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct PluginNotificationSnapshot {
    /// The subscribed service interface.
    pub interface_id: String,
    /// Every loaded provider of the interface, in plugin ID order, at most
    /// [`MAX_NOTIFICATION_PROVIDERS`].
    pub providers: Vec<PluginNotificationProvider>,
}

impl PluginNotificationSnapshot {
    /// The entry of `plugin_id`.
    #[must_use]
    pub fn provider(&self, plugin_id: &str) -> Option<&PluginNotificationProvider> {
        self.providers
            .iter()
            .find(|provider| provider.plugin_id == plugin_id)
    }
}

/// What a consumer must re-read for one provider entry, given the stream and sequence it last
/// applied (see the module documentation).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PluginNotificationChange {
    /// Nothing changed since the last applied entry.
    None,
    /// Only these scopes changed.
    Scopes(Vec<String>),
    /// Re-read everything of this provider.
    Everything,
}

impl PluginNotificationProvider {
    /// What changed relative to the last applied `(stream, sequence)`, or `None` for a provider
    /// not applied before.
    #[must_use]
    pub fn change_since(&self, applied: Option<(u64, u64)>) -> PluginNotificationChange {
        match applied {
            Some((stream, sequence)) if stream == self.stream => {
                if sequence == self.sequence {
                    PluginNotificationChange::None
                } else if sequence == self.since_sequence
                    && let Some(scopes) = &self.scopes
                {
                    PluginNotificationChange::Scopes(scopes.clone())
                } else {
                    PluginNotificationChange::Everything
                }
            }
            _ => PluginNotificationChange::Everything,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn provider(
        stream: u64,
        sequence: u64,
        since: u64,
        scopes: Option<&[&str]>,
    ) -> PluginNotificationProvider {
        PluginNotificationProvider {
            plugin_id: "example".into(),
            stream,
            status: PluginNotificationStatus::Live,
            sequence,
            revision: Some(sequence),
            since_sequence: since,
            scopes: scopes.map(|scopes| scopes.iter().map(|scope| (*scope).to_owned()).collect()),
        }
    }

    #[test]
    fn notifications_decode_and_normalize_scopes() {
        let decoded = PluginNotification::decode(
            br#"{"contract_version":1,"revision":7,"scopes":["nodes","decorations","nodes"]}"#,
        )
        .unwrap();
        assert_eq!(decoded.revision, 7);
        assert_eq!(
            decoded.scopes,
            Some(vec!["decorations".to_owned(), "nodes".to_owned()])
        );

        let widened = PluginNotification::decode(
            br#"{"contract_version":1,"revision":1,"scopes":["ok","bad\nscope"]}"#,
        )
        .unwrap();
        assert_eq!(widened.scopes, None);

        let many: Vec<String> = (0..=MAX_NOTIFICATION_SCOPES)
            .map(|n| n.to_string())
            .collect();
        assert_eq!(normalize_scopes(Some(many)), None);

        assert!(PluginNotification::decode(br#"{"contract_version":9,"revision":1}"#).is_err());
        assert!(PluginNotification::decode(b"not json").is_err());
        assert!(PluginNotification::decode(&vec![b' '; MAX_NOTIFICATION_BYTES + 1]).is_err());
    }

    #[test]
    fn consumers_reread_only_what_changed_since_what_they_applied() {
        let entry = provider(3, 5, 4, Some(&["nodes"]));
        assert_eq!(
            entry.change_since(Some((3, 4))),
            PluginNotificationChange::Scopes(vec!["nodes".into()])
        );
        assert_eq!(
            entry.change_since(Some((3, 5))),
            PluginNotificationChange::None
        );
        // A skipped delivery: scopes are relative to a sequence this consumer never applied.
        assert_eq!(
            entry.change_since(Some((3, 2))),
            PluginNotificationChange::Everything
        );
        // A restarted stream or a provider seen for the first time.
        assert_eq!(
            entry.change_since(Some((2, 4))),
            PluginNotificationChange::Everything
        );
        assert_eq!(
            entry.change_since(None),
            PluginNotificationChange::Everything
        );
        assert_eq!(
            provider(3, 5, 4, None).change_since(Some((3, 4))),
            PluginNotificationChange::Everything
        );
    }
}

//! Plugin service change notifications: a typed push channel from a plugin service to the
//! host and on to subscribed clients.
//!
//! Any plugin service interface can push "my data changed" notifications instead of being
//! polled. Its provider serves `plugin-notification/v1` ([`contract`], declared in
//! `bpdl/plugin-notification.bpdl`) beside it; the host opens one long-lived `watch` of the
//! interface on each provider that clients subscribe to, and the provider answers it by
//! emitting [`PluginNotification`]s as invocation events until the host cancels the
//! invocation. What a notification's scopes mean is defined by the watched interface, not by
//! the host.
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
//! * A provider that does not serve `plugin-notification/v1`, or answers the watch with an
//!   unsupported-interface error, is reported as [`PluginNotificationStatus::Unsupported`].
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

/// The notification contract generated from `bpdl/plugin-notification.bpdl`.
///
/// `unused_variables`: the generated plain dispatcher decodes a request body that an
/// interface whose only operation streams never reads.
#[allow(
    clippy::all,
    clippy::pedantic,
    clippy::nursery,
    clippy::cargo,
    missing_docs,
    unreachable_pub,
    unused_variables
)]
pub mod bpdl {
    include!(concat!(env!("OUT_DIR"), "/plugin_notification.rs"));
}

/// Interface identity, operation and endpoint of `plugin-notification/v1`: `watch` (a
/// [`WatchSubject`] answered by a stream of [`PluginNotification`] events).
pub use bpdl::plugin_notification as contract;
/// One change notification, emitted by a provider as an event of its watch invocation.
pub use bpdl::plugin_notification::PluginNotification;
/// Which of the provider's interfaces a watch observes.
pub use bpdl::plugin_notification::WatchSubject;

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

/// A notification that anything may have changed.
#[must_use]
pub const fn everything(revision: u64) -> PluginNotification {
    PluginNotification {
        revision,
        scopes: None,
    }
}

/// The checked request frame of a watch of `interface_id`.
///
/// # Errors
///
/// Returns an error when the request cannot be encoded.
#[cfg(not(target_arch = "wasm32"))]
pub fn watch_payload(interface_id: &str) -> Result<Vec<u8>, String> {
    let message = bmux_plugin_sdk::encode_service_message(&contract::client::WatchRequest {
        request: WatchSubject {
            interface_id: interface_id.to_owned(),
        },
    })
    .map_err(|error| error.to_string())?;
    bmux_plugin_sdk::service_contract::encode(
        contract::INTERFACE_ID_STR,
        contract::SERVICE_CONTRACT,
        &message,
    )
    .map_err(|error| error.to_string())
}

/// Encode one notification as the watch's typed event frame.
///
/// # Errors
///
/// Returns an error when the notification cannot be encoded.
#[cfg(not(target_arch = "wasm32"))]
pub fn encode(notification: &PluginNotification) -> Result<Vec<u8>, String> {
    bmux_plugin_sdk::encode_service_message::<contract::client::WatchEvent>(notification)
        .map_err(|error| error.to_string())
}

/// Decode and normalize one notification event frame.
///
/// # Errors
///
/// Returns an error when the event is larger than [`MAX_NOTIFICATION_BYTES`] or is not a
/// notification frame.
#[cfg(not(target_arch = "wasm32"))]
pub fn decode(payload: &[u8]) -> Result<PluginNotification, String> {
    if payload.len() > MAX_NOTIFICATION_BYTES {
        return Err("notification too large".to_owned());
    }
    let mut notification =
        bmux_plugin_sdk::decode_service_message::<contract::client::WatchEvent>(payload)
            .map_err(|error| error.to_string())?;
    notification.scopes = normalize_scopes(notification.scopes.take());
    Ok(notification)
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
        let frame = |scopes: &[&str]| {
            encode(&PluginNotification {
                revision: 7,
                scopes: Some(scopes.iter().map(|scope| (*scope).to_owned()).collect()),
            })
            .unwrap()
        };
        let decoded = decode(&frame(&["nodes", "decorations", "nodes"])).unwrap();
        assert_eq!(decoded.revision, 7);
        assert_eq!(
            decoded.scopes,
            Some(vec!["decorations".to_owned(), "nodes".to_owned()])
        );

        let widened = decode(&frame(&["ok", "bad\nscope"])).unwrap();
        assert_eq!(widened.scopes, None);

        let many: Vec<String> = (0..=MAX_NOTIFICATION_SCOPES)
            .map(|n| n.to_string())
            .collect();
        assert_eq!(normalize_scopes(Some(many)), None);

        assert_eq!(
            decode(&encode(&everything(3)).unwrap()).unwrap(),
            everything(3)
        );
        assert!(decode(b"not a frame").is_err());
        assert!(decode(&vec![b' '; MAX_NOTIFICATION_BYTES + 1]).is_err());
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

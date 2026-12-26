//! Multiplexed, connection-owned session subscriptions.
//!
//! One dedicated connection carries many subscriptions: activity, glance and child-window
//! watches, bounded semantic window observations, and plugin service change notifications.
//! Budgets are negotiated when the connection opens its subscription session and are reported
//! in [`SessionSubscriptionCapabilities`], separately for live windows, condensed windows,
//! activity watches and plugin notifications.
//!
//! Every delivery is a complete bounded replacement of the subscription's state. Deliveries for
//! one subscription are ordered and carry a contiguous per-subscription sequence starting at
//! zero; there is no ordering between subscriptions. A subscription produces its next delivery
//! only after the previous one was written. Backpressure coalesces activity and plugin
//! notifications, so a slow consumer observes fewer, newer replacements instead of an unbounded
//! queue. Window updates are not coalesced but wait in a bounded queue. Losing any of them ends
//! the subscription with an explicit terminal delivery; resynchronization is a fresh
//! subscription, never replay. None of this is a durable resume protocol.

use crate::observation::{SessionObservationEnvelope, SessionObservationRequest};
use crate::{SessionActivityWatchDelivery, SessionActivityWatchScope};
use bcode_plugin_models::notification::PluginNotificationSnapshot;
use serde::{Deserialize, Serialize};

/// Hard ceiling for live-window subscriptions on one connection.
pub const MAX_LIVE_SESSION_SUBSCRIPTIONS: u16 = 8;
/// Hard ceiling for condensed-window subscriptions on one connection.
pub const MAX_WINDOW_SESSION_SUBSCRIPTIONS: u16 = 32;
/// Hard ceiling for activity and glance subscriptions on one connection.
pub const MAX_ACTIVITY_SESSION_SUBSCRIPTIONS: u16 = 64;
/// Hard ceiling for plugin notification subscriptions on one connection.
pub const MAX_PLUGIN_NOTIFICATION_SUBSCRIPTIONS: u16 = 8;
/// Hard ceiling for live and condensed window subscriptions across one daemon.
pub const MAX_DAEMON_WINDOW_SUBSCRIPTIONS: usize = 128;
/// Largest encoded snapshot a live-window subscription may request.
pub const MAX_LIVE_SUBSCRIPTION_SNAPSHOT_BYTES: usize = 1024 * 1024;
/// Largest encoded snapshot a condensed-window subscription may request.
pub const MAX_WINDOW_SUBSCRIPTION_SNAPSHOT_BYTES: usize = 256 * 1024;
/// Largest cumulative source-update budget any window subscription may request.
pub const MAX_SUBSCRIPTION_WINDOW_UPDATES: usize = 10_000;

/// Requested subscription counts per class. Zero requests none of that class.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSubscriptionBudgets {
    /// Live-window subscriptions: full interactive panels.
    pub live: u16,
    /// Condensed-window subscriptions: readable but non-interactive panels.
    pub windows: u16,
    /// Activity, glance and child-window watch subscriptions.
    pub activity: u16,
    /// Plugin service notification subscriptions.
    #[serde(default)]
    pub plugins: u16,
}

impl SessionSubscriptionBudgets {
    /// The largest budgets a daemon grants.
    #[must_use]
    pub const fn maximum() -> Self {
        Self {
            live: MAX_LIVE_SESSION_SUBSCRIPTIONS,
            windows: MAX_WINDOW_SESSION_SUBSCRIPTIONS,
            activity: MAX_ACTIVITY_SESSION_SUBSCRIPTIONS,
            plugins: MAX_PLUGIN_NOTIFICATION_SUBSCRIPTIONS,
        }
    }

    /// Clamp each requested count to the daemon ceiling.
    #[must_use]
    pub fn granted(self) -> Self {
        let maximum = Self::maximum();
        Self {
            live: self.live.min(maximum.live),
            windows: self.windows.min(maximum.windows),
            activity: self.activity.min(maximum.activity),
            plugins: self.plugins.min(maximum.plugins),
        }
    }
}

/// Limits that apply to one subscription class on this connection.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSubscriptionClassLimits {
    /// Concurrent subscriptions granted for this class.
    pub max_subscriptions: u16,
    /// Largest encoded snapshot a subscription of this class may request or receive.
    pub max_snapshot_bytes: usize,
    /// Largest cumulative source-update budget a window subscription may request.
    /// Zero for classes without a cumulative budget.
    pub max_updates: usize,
}

/// Negotiated limits, reported once when subscriptions open. Clients must not hard-code these.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSubscriptionCapabilities {
    /// Live-window limits.
    pub live: SessionSubscriptionClassLimits,
    /// Condensed-window limits.
    pub windows: SessionSubscriptionClassLimits,
    /// Activity, glance and child-window watch limits.
    pub activity: SessionSubscriptionClassLimits,
    /// Plugin notification limits; `max_snapshot_bytes` bounds one encoded snapshot.
    #[serde(default)]
    pub plugins: SessionSubscriptionClassLimits,
    /// Window subscriptions of either kind are also bounded across the daemon; admission
    /// beyond this shared ceiling is rejected even within the per-connection budget.
    pub daemon_window_subscriptions: usize,
}

impl SessionSubscriptionCapabilities {
    /// Capabilities for granted budgets.
    #[must_use]
    pub const fn for_budgets(
        granted: SessionSubscriptionBudgets,
        activity_bytes: usize,
        plugin_bytes: usize,
    ) -> Self {
        Self {
            live: SessionSubscriptionClassLimits {
                max_subscriptions: granted.live,
                max_snapshot_bytes: MAX_LIVE_SUBSCRIPTION_SNAPSHOT_BYTES,
                max_updates: MAX_SUBSCRIPTION_WINDOW_UPDATES,
            },
            windows: SessionSubscriptionClassLimits {
                max_subscriptions: granted.windows,
                max_snapshot_bytes: MAX_WINDOW_SUBSCRIPTION_SNAPSHOT_BYTES,
                max_updates: MAX_SUBSCRIPTION_WINDOW_UPDATES,
            },
            activity: SessionSubscriptionClassLimits {
                max_subscriptions: granted.activity,
                max_snapshot_bytes: activity_bytes,
                max_updates: 0,
            },
            plugins: SessionSubscriptionClassLimits {
                max_subscriptions: granted.plugins,
                max_snapshot_bytes: plugin_bytes,
                max_updates: 0,
            },
            daemon_window_subscriptions: MAX_DAEMON_WINDOW_SUBSCRIPTIONS,
        }
    }
}

/// Window subscription class.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionSubscriptionTier {
    /// Interactive panel, counted against the live budget.
    Live,
    /// Condensed panel, counted against the window budget.
    Window,
}

/// What one subscription observes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SessionSubscriptionTarget {
    /// An activity watch scope: activity targets, direct-child windows and glances.
    Activity {
        /// Same scope and limits as a dedicated activity watch.
        scope: SessionActivityWatchScope,
    },
    /// A bounded semantic window observation of one session.
    Window {
        /// Budget class.
        tier: SessionSubscriptionTier,
        /// Same request as a dedicated session observation, within the tier's limits.
        request: SessionObservationRequest,
    },
    /// Change notifications pushed by every loaded provider of one plugin service interface,
    /// together with the provider list itself.
    PluginNotifications {
        /// The service interface, such as `atlas/v1`.
        interface_id: String,
    },
}

impl SessionSubscriptionTarget {
    /// Budget class of this target.
    #[must_use]
    pub const fn class(&self) -> SessionSubscriptionClass {
        match self {
            Self::Activity { .. } => SessionSubscriptionClass::Activity,
            Self::PluginNotifications { .. } => SessionSubscriptionClass::Plugin,
            Self::Window {
                tier: SessionSubscriptionTier::Live,
                ..
            } => SessionSubscriptionClass::Live,
            Self::Window {
                tier: SessionSubscriptionTier::Window,
                ..
            } => SessionSubscriptionClass::Window,
        }
    }
}

/// Budget class.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionSubscriptionClass {
    /// Live windows.
    Live,
    /// Condensed windows.
    Window,
    /// Activity, glance and child-window watches.
    Activity,
    /// Plugin service notifications.
    Plugin,
}

/// Why a subscription stopped. A terminal delivery is always the subscription's last.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SessionSubscriptionEnd {
    /// The source ended normally, for example a window observation reached its own terminal
    /// outcome, which was delivered before this end.
    SourceEnded,
    /// The source failed. Subscribe again for a fresh bounded snapshot.
    Failed {
        /// Stable failure code.
        code: String,
        /// Normalized message.
        message: String,
    },
    /// The connection was lost or the daemon stopped. Produced by clients, never sent by a
    /// daemon. Open a new subscription connection; no replay is implied.
    ConnectionLost,
}

/// Payload of one subscription delivery.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SessionSubscriptionPayload<W> {
    /// Complete activity-watch replacement, with its own `Initial`/`Changed`/`Reset` semantics.
    Activity {
        /// The watch delivery.
        delivery: SessionActivityWatchDelivery,
    },
    /// Window observation delivery. Its `Ended` event is followed by `Ended { SourceEnded }`.
    Window {
        /// The observation envelope.
        envelope: SessionObservationEnvelope<W>,
    },
    /// Complete replacement of a plugin interface's notification state. Each provider entry's
    /// scopes are relative to the entry previously delivered on this subscription (see
    /// [`bcode_plugin_models::notification`]).
    PluginNotifications {
        /// The interface's providers and their stream states.
        snapshot: PluginNotificationSnapshot,
    },
    /// Terminal delivery; nothing follows for this subscription.
    Ended {
        /// Why the subscription stopped.
        reason: SessionSubscriptionEnd,
    },
}

/// One ordered delivery for one subscription on a multiplexed connection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSubscriptionDelivery<W> {
    /// Client-chosen subscription identity, unique among the connection's live subscriptions.
    pub subscription_id: u64,
    /// Zero-based contiguous sequence within this subscription.
    pub sequence: u64,
    /// Delivered state or terminal outcome.
    pub payload: SessionSubscriptionPayload<W>,
}

impl<W> SessionSubscriptionDelivery<W> {
    /// Whether nothing follows this delivery for its subscription.
    #[must_use]
    pub const fn is_terminal(&self) -> bool {
        matches!(self.payload, SessionSubscriptionPayload::Ended { .. })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn budgets_are_clamped_to_daemon_ceilings() {
        let granted = SessionSubscriptionBudgets {
            live: u16::MAX,
            windows: 3,
            activity: u16::MAX,
            plugins: 2,
        }
        .granted();
        assert_eq!(granted.live, MAX_LIVE_SESSION_SUBSCRIPTIONS);
        assert_eq!(granted.windows, 3);
        assert_eq!(granted.activity, MAX_ACTIVITY_SESSION_SUBSCRIPTIONS);
        let capabilities = SessionSubscriptionCapabilities::for_budgets(granted, 1024, 2048);
        assert_eq!(capabilities.windows.max_subscriptions, 3);
        assert_eq!(capabilities.activity.max_snapshot_bytes, 1024);
        assert_eq!(capabilities.plugins.max_subscriptions, 2);
        assert_eq!(capabilities.plugins.max_snapshot_bytes, 2048);
    }

    #[test]
    fn targets_report_their_budget_class() {
        let scope = SessionActivityWatchScope::default();
        assert_eq!(
            SessionSubscriptionTarget::Activity { scope }.class(),
            SessionSubscriptionClass::Activity
        );
    }
}

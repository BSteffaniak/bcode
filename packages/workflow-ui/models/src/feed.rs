//! The state of a live feed between snapshots.

use serde::{Deserialize, Serialize};

/// How current a feed's latest snapshot is.
///
/// A feed starts without a snapshot (the UI shows it as loading). The host reports changes
/// of trust in it, possibly before the first one arrives: still live, stale (the source
/// stopped answering but the connection holds), disconnected, or resynchronizing (reconnected
/// and catching up). The last snapshot stays on screen in every state.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum FeedState {
    /// Snapshots arrive as things change.
    #[default]
    Live,
    /// The last snapshot may be out of date.
    Stale {
        /// Why.
        reason: String,
    },
    /// The source is unreachable, refused the request or closed the feed; nothing new arrives
    /// unless it reconnects, which it may never do.
    Disconnected {
        /// Why.
        reason: String,
    },
    /// Reconnected; a fresh snapshot is on its way.
    Resynchronizing,
}

impl FeedState {
    /// A short label for the state.
    #[must_use]
    pub const fn label(&self) -> &'static str {
        match self {
            Self::Live => "live",
            Self::Stale { .. } => "stale",
            Self::Disconnected { .. } => "disconnected",
            Self::Resynchronizing => "resynchronizing",
        }
    }

    /// The reason given, when there is one.
    #[must_use]
    pub fn reason(&self) -> Option<&str> {
        match self {
            Self::Stale { reason } | Self::Disconnected { reason } => Some(reason),
            Self::Live | Self::Resynchronizing => None,
        }
    }
}

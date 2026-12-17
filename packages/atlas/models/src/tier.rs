//! Data tiers: how much live data a node keeps resident.

use serde::{Deserialize, Serialize};

use crate::DetailBand;

/// Amount of data a node keeps resident, ordered from least to most.
///
/// Every tier includes what the tiers below it provide for drawing purposes, but tiers
/// consume different budgets: see the residency planner in `bcode_atlas`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DataTier {
    /// The catalog row only. Always available for any node in the world graph.
    Catalog,
    /// Live activity states (running, waiting, failed and so on).
    Activity,
    /// Card data: activity evidence, current operation and runtime summary.
    Glance,
    /// Glance plus milestones and a short message preview.
    Outline,
    /// A followed projection window (readable transcript).
    Window,
    /// A followed projection window plus composer state; interactive.
    Live,
}

impl DataTier {
    /// Every tier, lowest first.
    pub const ALL: [Self; 6] = [
        Self::Catalog,
        Self::Activity,
        Self::Glance,
        Self::Outline,
        Self::Window,
        Self::Live,
    ];

    /// The tier one step lower, or `None` for [`Self::Catalog`].
    #[must_use]
    pub const fn lower(self) -> Option<Self> {
        match self {
            Self::Catalog => None,
            Self::Activity => Some(Self::Catalog),
            Self::Glance => Some(Self::Activity),
            Self::Outline => Some(Self::Glance),
            Self::Window => Some(Self::Outline),
            Self::Live => Some(Self::Window),
        }
    }

    /// The tier whose data a band needs to draw fully.
    #[must_use]
    pub const fn for_band(band: DetailBand) -> Self {
        match band {
            DetailBand::Point => Self::Catalog,
            DetailBand::Label => Self::Activity,
            DetailBand::Card => Self::Glance,
            DetailBand::Outline => Self::Outline,
            DetailBand::Condensed => Self::Window,
            DetailBand::Live => Self::Live,
        }
    }

    /// Whether this tier follows a projection window.
    #[must_use]
    pub const fn follows_window(self) -> bool {
        matches!(self, Self::Window | Self::Live)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lowering_walks_every_tier_in_order() {
        let mut tier = DataTier::Live;
        let mut seen = vec![tier];
        while let Some(lower) = tier.lower() {
            assert!(lower < tier);
            tier = lower;
            seen.push(tier);
        }
        seen.reverse();
        assert_eq!(seen, DataTier::ALL);
    }
}

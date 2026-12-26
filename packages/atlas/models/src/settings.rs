//! User-selectable view settings.

use serde::{Deserialize, Serialize};

use crate::{BandThresholds, DetailBand};

/// Calendar granularity of date grouping.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DateBucket {
    /// One zone per UTC calendar day.
    Day,
    /// One zone per ISO-like week starting Monday (UTC).
    Week,
    /// One zone per UTC calendar month.
    Month,
}

/// One level of zone grouping. Several levels nest outermost first.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GroupingStrategy {
    /// The project a session belongs to: its working directory, except that anything inside a
    /// `<repo>/.bcode/worktrees/<name>` checkout belongs to `<repo>`.
    Project,
    /// The exact working directory.
    WorkingDirectory,
    /// The worktree within a project: the `<name>` of a `.bcode/worktrees/<name>` checkout,
    /// or `main` for any other directory.
    Worktree,
    /// The session's creation date.
    Date(DateBucket),
    /// A plugin-contributed grouping strategy (milestone M6 extension point), named by its
    /// [`qualified_id`](crate::plugin::qualified_id).
    Plugin(String),
}

/// Where a session's child sessions are placed relative to the parent panel.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum ChildPlacementPolicy {
    /// Nested inside the parent's transcript where they were spawned.
    #[default]
    InlineAtSpawn,
    /// Nested in a gallery region of the parent panel, independent of transcript scroll.
    SideGallery,
    /// Siblings outside the parent, laid out as a graph with connectors.
    ExternalGraph,
}

/// Which sessions the view shows.
///
/// Hiding a session also hides the sessions below it, even those that pass the filters.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ViewFilters {
    /// Show sessions observed to be idle. Sessions with no observed activity state are not
    /// hidden by this filter.
    pub show_idle: bool,
    /// Show only sessions with an observed failure.
    pub only_failed: bool,
    /// Show only sessions created by these origin application IDs; empty shows all.
    pub origin_app_ids: Vec<String>,
    /// Hide sessions not updated within this many days.
    pub max_age_days: Option<u32>,
    /// Show sessions that normal pickers hide (for example background executions).
    pub include_hidden: bool,
}

impl Default for ViewFilters {
    fn default() -> Self {
        Self {
            show_idle: true,
            only_failed: false,
            origin_app_ids: Vec::new(),
            max_age_days: None,
            include_hidden: false,
        }
    }
}

/// Snap behaviour.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SnapSettings {
    /// Whether manual zoom near a panel's fill zoom snaps to it.
    pub magnetism: bool,
    /// Relative zoom distance from the fill zoom within which magnetism engages.
    pub magnet_threshold: f64,
    /// Whether a single click (rather than a double click) snaps.
    pub single_click_snaps: bool,
}

impl Default for SnapSettings {
    fn default() -> Self {
        Self {
            magnetism: true,
            magnet_threshold: 0.12,
            single_click_snaps: false,
        }
    }
}

/// Visibility of navigation chrome.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ChromeVisibility {
    /// Show the overview (minimap).
    pub overview: bool,
    /// Show the zoom slider.
    pub zoom_slider: bool,
}

impl Default for ChromeVisibility {
    fn default() -> Self {
        Self {
            overview: true,
            zoom_slider: false,
        }
    }
}

/// Every setting a view carries. Unset fields take their defaults when loaded.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ViewSettings {
    /// Zone grouping levels, outermost first; empty places every session in the root zone.
    pub grouping: Vec<GroupingStrategy>,
    /// Child placement policy.
    pub child_placement: ChildPlacementPolicy,
    /// Session filters.
    pub filters: ViewFilters,
    /// Detail band thresholds.
    pub bands: BandThresholds,
    /// The least detailed band at which the residency planner asks for a session's children
    /// to be discovered.
    pub children_band: DetailBand,
    /// Snap behaviour.
    pub snap: SnapSettings,
    /// Navigation chrome visibility.
    pub chrome: ChromeVisibility,
    /// Theme chosen for this view; `None` means no choice. The terminal frontend does not
    /// apply this setting yet and always uses the application's theme.
    pub theme: Option<String>,
}

impl Default for ViewSettings {
    fn default() -> Self {
        Self {
            grouping: vec![GroupingStrategy::Project],
            child_placement: ChildPlacementPolicy::default(),
            filters: ViewFilters::default(),
            bands: BandThresholds::default(),
            children_band: DetailBand::Condensed,
            snap: SnapSettings::default(),
            chrome: ChromeVisibility::default(),
            theme: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_fields_take_defaults() {
        let settings: ViewSettings =
            serde_json::from_str(r#"{"child_placement":"side_gallery"}"#).unwrap();
        assert_eq!(settings.child_placement, ChildPlacementPolicy::SideGallery);
        assert_eq!(settings.grouping, vec![GroupingStrategy::Project]);
        assert!(settings.snap.magnetism);
    }

    #[test]
    fn grouping_round_trips() {
        let settings = ViewSettings {
            grouping: vec![
                GroupingStrategy::Project,
                GroupingStrategy::Date(DateBucket::Week),
            ],
            ..ViewSettings::default()
        };
        let text = serde_json::to_string(&settings).unwrap();
        assert_eq!(
            serde_json::from_str::<ViewSettings>(&text).unwrap(),
            settings
        );
    }
}

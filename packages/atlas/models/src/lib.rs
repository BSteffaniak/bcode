#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Portable models for Atlas, Bcode's zoomable session plane.
//!
//! These types describe *what* the plane contains and how a user has chosen to view it:
//! node and frame identities, frame transforms in abstract world units, detail bands, data
//! tiers, view settings and the persisted per-view state. They carry no terminal or renderer
//! types (only the [`plugin`] contract bindings use BMUX's plugin service plumbing), so any
//! frontend can consume them. Behaviour (graph building, layout, residency planning and data
//! coordination) lives in the `bcode_atlas` crate.

mod band;
mod geometry;
mod ids;
pub mod plugin;
mod settings;
mod tier;
mod view_state;

pub use band::{BandInput, BandThreshold, BandThresholds, DetailBand};
pub use geometry::{FrameTransform, Point, Rect, Size};
pub use ids::{FrameId, NodeId, PluginNodeKey, ZoneKey};
pub use settings::{
    ChildPlacementPolicy, ChromeVisibility, DateBucket, GroupingStrategy, SnapSettings,
    ViewFilters, ViewSettings,
};
pub use tier::DataTier;
pub use view_state::{
    ATLAS_VIEW_STATE_VERSION, AtlasViewState, NamedView, NodeSizeOverride, PinnedPlacement,
    ViewStateCompatibility,
};

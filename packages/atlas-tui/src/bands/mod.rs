//! Detail bands: the purpose-built renderers a panel is drawn with at each zoom.
//!
//! The ladder is the models' `DetailBand`: `Point`, `Label`, `Card`, `Outline`, `Condensed`
//! and `Live`, chosen from the panel's on-screen size.
//!
//! * [`live`]: the interactive transcript and composer (`LiveBand`), drawn at `Live` once a
//!   window is resident (the plane adapter in `app` picks it; without a window `Live` draws
//!   as `Condensed`).
//! * [`band_content`]: every other band of a session panel or plugin node, as the plane's
//!   `ItemContent`, drawn from a [`BandData`] borrowed from the world graph's cached tiers.
//!   Each tier is explicitly loaded, pending or absent ([`Cached`]); a band draws the best
//!   tier it has and keeps placeholder rows for some pending ones, so that data fills its row
//!   in without moving the rows below.
//! * [`point_tone`]: the colour of an item's point and frame dot.
//! * [`condensed_child_slots`]: where nested children sit in a `Condensed` transcript.

pub mod data;
pub mod dispatch;
pub mod live;
pub mod parts;
pub mod plugin;
pub mod session;
pub mod status;

#[cfg(test)]
mod tests;

pub use data::{
    AdapterVisual, BandData, BandSubject, Cached, ChildRef, Motion, PluginData, SessionData,
};
pub use dispatch::{
    BandBody, ChildSlot, band_content, condensed_child_slots, faded_band_content, label_line,
    point_tone,
};

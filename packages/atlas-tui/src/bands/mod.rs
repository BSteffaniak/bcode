//! Detail bands: the purpose-built renderers a panel is drawn with at each zoom.
//!
//! The ladder is the models' `DetailBand`: `Point`, `Label`, `Card`, `Outline`, `Condensed`
//! and `Live`, chosen from the panel's on-screen size.
//!
//! * [`live`]: the interactive transcript and composer (`LiveBand`).
//! * [`band_content`]: every other band of a session panel or plugin node, as the plane's
//!   `ItemContent`, drawn from a [`BandData`] borrowed from the world graph's cached tiers.
//!   Each tier is explicitly loaded, pending or absent ([`Cached`]); a band draws the best
//!   tier it has and keeps placeholder rows for pending ones, so arriving data fills rows in
//!   without moving the rows below.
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
    BandBody, ChildSlot, band_content, condensed_child_slots, label_line, point_tone,
};

/// A session panel's detail band.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Band {
    /// The full transcript and composer, interactive, at 1:1 cells.
    Live,
}

impl Band {
    /// The band a panel is drawn at for its on-screen `columns` × `rows` at `zoom`.
    ///
    /// Only `Live` exists yet: a panel locked to the viewport is always at zoom 1.
    #[must_use]
    pub const fn for_screen(columns: f64, rows: f64, zoom: f64) -> Self {
        let _ = (columns, rows, zoom);
        Self::Live
    }
}

//! Detail bands: the purpose-built renderers a session panel is drawn with at each zoom.
//!
//! The plan's ladder is `Point`, `Label`, `Card`, `Outline`, `Condensed` and `Live`, chosen from
//! the panel's on-screen size. This milestone implements `Live`; the others slot in as further
//! variants with their own renderer modules, selected by [`Band::for_screen`], and the
//! renderer-neutral `DetailBand` of the Atlas models replaces this enum once that crate lands.

pub mod live;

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

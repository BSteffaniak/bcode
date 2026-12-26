//! Detail bands chosen from a panel's on-screen size.

use serde::{Deserialize, Serialize};

/// How much of a session panel is drawn, ordered from least to most detail.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DetailBand {
    /// A sub-cell dot coloured by activity state.
    Point,
    /// Title plus a status glyph.
    Label,
    /// Title, status, current operation, runtime summary and child count.
    Card,
    /// The card plus milestones, and recent message previews if a projection window is resident.
    Outline,
    /// A readable condensed transcript with nested child cards.
    Condensed,
    /// The full interactive transcript and composer at native size.
    Live,
}

impl DetailBand {
    /// Every band, least detail first.
    pub const ALL: [Self; 6] = [
        Self::Point,
        Self::Label,
        Self::Card,
        Self::Outline,
        Self::Condensed,
        Self::Live,
    ];
}

/// Minimum on-screen size, in renderer cells, for one band.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct BandThreshold {
    /// Minimum on-screen width.
    pub min_width: f64,
    /// Minimum on-screen height.
    pub min_height: f64,
}

impl BandThreshold {
    /// A threshold of `min_width` by `min_height` cells.
    #[must_use]
    pub const fn new(min_width: f64, min_height: f64) -> Self {
        Self {
            min_width,
            min_height,
        }
    }

    fn admits(self, input: BandInput, factor: f64) -> bool {
        input.width >= self.min_width * factor && input.height >= self.min_height * factor
    }
}

/// On-screen measurement of a panel used to select its band.
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
pub struct BandInput {
    /// On-screen width in renderer cells.
    pub width: f64,
    /// On-screen height in renderer cells.
    pub height: f64,
    /// On-screen cells per panel-local cell (1.0 is native size).
    pub scale: f64,
}

/// Configurable band thresholds with hysteresis.
///
/// A band is selected when the panel's on-screen size meets that band's threshold. To avoid
/// flicker at a boundary, a band *above* the previous one must be exceeded by the hysteresis
/// fraction before it is entered, and a band at or below the previous one is kept until the
/// size falls the same fraction under its threshold.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct BandThresholds {
    /// Minimum size for [`DetailBand::Label`].
    pub label: BandThreshold,
    /// Minimum size for [`DetailBand::Card`].
    pub card: BandThreshold,
    /// Minimum size for [`DetailBand::Outline`].
    pub outline: BandThreshold,
    /// Minimum size for [`DetailBand::Condensed`].
    pub condensed: BandThreshold,
    /// Minimum on-screen scale for [`DetailBand::Live`] (content near native cells). `Live`
    /// also requires the [`Self::condensed`] size.
    pub live_min_scale: f64,
    /// Fractional hysteresis applied around every threshold, for example `0.1`.
    /// [`Self::select`] clamps it to `0.0..=0.9`.
    pub hysteresis: f64,
}

impl Default for BandThresholds {
    fn default() -> Self {
        Self {
            label: BandThreshold::new(4.0, 1.0),
            card: BandThreshold::new(18.0, 4.0),
            outline: BandThreshold::new(32.0, 10.0),
            condensed: BandThreshold::new(48.0, 18.0),
            live_min_scale: 0.9,
            hysteresis: 0.1,
        }
    }
}

impl BandThresholds {
    /// Select the band for a panel measured as `input`, given the band it had last frame.
    #[must_use]
    pub fn select(&self, input: BandInput, previous: Option<DetailBand>) -> DetailBand {
        let hysteresis = self.hysteresis.clamp(0.0, 0.9);
        let factor = |band: DetailBand| match previous {
            Some(previous) if band > previous => 1.0 + hysteresis,
            Some(_) => 1.0 - hysteresis,
            None => 1.0,
        };
        let live = self.condensed.admits(input, factor(DetailBand::Live))
            && input.scale >= self.live_min_scale * factor(DetailBand::Live);
        if live {
            return DetailBand::Live;
        }
        for (band, threshold) in [
            (DetailBand::Condensed, self.condensed),
            (DetailBand::Outline, self.outline),
            (DetailBand::Card, self.card),
            (DetailBand::Label, self.label),
        ] {
            if threshold.admits(input, factor(band)) {
                return band;
            }
        }
        DetailBand::Point
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input(width: f64, height: f64, scale: f64) -> BandInput {
        BandInput {
            width,
            height,
            scale,
        }
    }

    #[test]
    fn bands_grow_with_size() {
        let thresholds = BandThresholds::default();
        let bands: Vec<_> = [
            input(0.5, 0.5, 0.01),
            input(10.0, 2.0, 0.05),
            input(24.0, 6.0, 0.2),
            input(40.0, 12.0, 0.3),
            input(80.0, 24.0, 0.5),
            input(120.0, 40.0, 1.0),
        ]
        .into_iter()
        .map(|input| thresholds.select(input, None))
        .collect();
        assert_eq!(bands, DetailBand::ALL);
    }

    #[test]
    fn hysteresis_holds_a_band_near_its_boundary() {
        let thresholds = BandThresholds::default();
        // Just above the card threshold: entered from below only with margin.
        let near = input(19.0, 4.2, 0.1);
        assert_eq!(
            thresholds.select(near, Some(DetailBand::Label)),
            DetailBand::Label
        );
        assert_eq!(
            thresholds.select(near, Some(DetailBand::Card)),
            DetailBand::Card
        );
        // Just below: kept from above.
        let under = input(17.0, 3.8, 0.1);
        assert_eq!(
            thresholds.select(under, Some(DetailBand::Card)),
            DetailBand::Card
        );
        assert_eq!(thresholds.select(under, None), DetailBand::Label);
    }

    #[test]
    fn live_needs_native_scale() {
        let thresholds = BandThresholds::default();
        assert_eq!(
            thresholds.select(input(200.0, 60.0, 0.5), None),
            DetailBand::Condensed
        );
        assert_eq!(
            thresholds.select(input(200.0, 60.0, 1.0), None),
            DetailBand::Live
        );
    }
}

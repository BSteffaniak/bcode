//! The camera lock: one world rectangle exactly filling the viewport at 1:1 cells.
//!
//! This is the seam the BMUX camera lock replaces. Today a locked panel is re-derived from the
//! viewport on every paint: its world rectangle becomes the viewport's size at the world
//! origin, and the camera is placed at zoom 1 centred on it, so world cell `(x, y)` is drawn at
//! screen cell `(x, y)` exactly, and a resize re-places it without animation. When the plane
//! gains frames and a lock that follows a world rectangle across resizes, [`ViewportLock`]
//! delegates to it and keeps this interface.

use bmux_tui::geometry::Rect;
use bmux_tui_components::plane::{PlaneCamera, PlaneState, WorldRect};

/// Keeps the locked panel filling the viewport.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct ViewportLock {
    locked: Option<(Rect, WorldRect)>,
}

impl ViewportLock {
    /// Lock the camera of `state` onto a panel filling `viewport`; returns the panel's world
    /// rectangle. Settles the camera: a locked panel never animates into place on resize.
    pub fn fill(&mut self, state: &mut PlaneState, viewport: Rect) -> WorldRect {
        let rect = WorldRect::new(
            0.0,
            0.0,
            f64::from(viewport.width),
            f64::from(viewport.height),
        );
        state.set_viewport(viewport);
        state.set_camera(PlaneCamera::new(rect.width / 2.0, rect.height / 2.0, 1.0));
        self.locked = Some((viewport, rect));
        rect
    }

    /// Whether the last [`Self::fill`] was for `viewport`.
    #[must_use]
    pub fn is_locked_to(&self, viewport: Rect) -> bool {
        self.locked.is_some_and(|(locked, _)| locked == viewport)
    }

    /// The locked panel's world rectangle.
    #[must_use]
    pub fn rect(&self) -> Option<WorldRect> {
        self.locked.map(|(_, rect)| rect)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_locked_panel_maps_world_cells_to_screen_cells_exactly() {
        let mut state = PlaneState::default();
        let mut lock = ViewportLock::default();
        for (width, height) in [(140, 45), (81, 17), (1, 1), (0, 0), (7, 300)] {
            let viewport = Rect::new(0, 0, width, height);
            let rect = lock.fill(&mut state, viewport);
            assert!(lock.is_locked_to(viewport));
            assert_eq!(state.to_screen(rect.x, rect.y), (0.0, 0.0));
            assert_eq!(
                state.to_screen(rect.right(), rect.bottom()),
                (f64::from(width), f64::from(height))
            );
            assert!((state.camera().zoom - 1.0).abs() < f64::EPSILON);
            assert!(!state.is_animating());
        }
    }
}

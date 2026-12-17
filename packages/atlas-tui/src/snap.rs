//! Snapping: flying to a panel, morphing it to the viewport's shape and locking the camera on
//! it at native 1:1 cells.
//!
//! A snapped panel's drawn rectangle eases, in its own frame's coordinates (its cells), from
//! where it is drawn toward the viewport-sized rectangle centred on its natural extent. Every
//! frame the camera's lock follows that rectangle ([`FrameStack::set_lock_rect`]), so the
//! camera and the morph arrive together, re-rooting through every frame they pass. Once
//! arrived, a terminal resize re-derives the rectangle and re-places the camera exactly. Any
//! manual pan or zoom releases the lock; the panel then eases back to its natural extent.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use bmux_tui::geometry::Rect;
use bmux_tui::style::Easing;
use bmux_tui_components::plane::{FrameId, FrameStack, PlaneState, WorldRect};

/// How long a panel takes to morph to (or from) the viewport's shape.
pub const MORPH: Duration = Duration::from_millis(280);

/// A rectangle easing between two others in one frame's coordinates.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Morph {
    /// Where it started.
    pub from: WorldRect,
    /// Where it is heading.
    pub to: WorldRect,
    /// When it started; `None` once arrived.
    pub start: Option<Instant>,
}

impl Morph {
    /// The rectangle at `now`.
    #[must_use]
    pub fn at(&self, now: Instant) -> WorldRect {
        let Some(start) = self.start else {
            return self.to;
        };
        let t = Easing::EaseOut.progress(now.saturating_duration_since(start), MORPH);
        let lerp = |a: f64, b: f64| (b - a).mul_add(t, a);
        WorldRect::new(
            lerp(self.from.x, self.to.x),
            lerp(self.from.y, self.to.y),
            lerp(self.from.width, self.to.width),
            lerp(self.from.height, self.to.height),
        )
    }

    /// Whether it has arrived by `now`.
    #[must_use]
    pub fn arrived(&self, now: Instant) -> bool {
        self.start
            .is_none_or(|start| now.saturating_duration_since(start) >= MORPH)
    }
}

/// The rectangle of `viewport`'s size, in a panel's cells, centred on its natural `bounds`:
/// what a snapped panel morphs to, so it fills the viewport at one cell per cell.
#[must_use]
pub fn viewport_shaped(bounds: WorldRect, viewport: Rect) -> WorldRect {
    let (width, height) = (f64::from(viewport.width), f64::from(viewport.height));
    if width <= 0.0 || height <= 0.0 {
        return bounds;
    }
    let (cx, cy) = bounds.center();
    WorldRect::new(
        (cx - width / 2.0).round(),
        (cy - height / 2.0).round(),
        width,
        height,
    )
}

/// The snap state: the snapped frame and the drawn rectangles of panels that morph.
#[derive(Debug, Default)]
pub struct Snap {
    snapped: Option<FrameId>,
    morphs: BTreeMap<FrameId, Morph>,
    bounds: BTreeMap<FrameId, WorldRect>,
}

impl Snap {
    /// The snapped frame (flying there or arrived).
    #[must_use]
    pub const fn snapped(&self) -> Option<FrameId> {
        self.snapped
    }

    /// The rectangle `frame`'s panel is drawn at, in its own coordinates, at `now`; `bounds`
    /// when it does not morph.
    #[must_use]
    pub fn rect(&self, frame: FrameId, bounds: WorldRect, now: Instant) -> WorldRect {
        self.morphs
            .get(&frame)
            .map_or(bounds, |morph| morph.at(now))
    }

    /// The rectangle `frame`'s panel heads for, in its own coordinates: where its morph ends
    /// (the viewport-shaped rectangle when snapped), else `bounds`.
    #[must_use]
    pub fn target_rect(&self, frame: FrameId, bounds: WorldRect) -> WorldRect {
        self.morphs.get(&frame).map_or(bounds, |morph| morph.to)
    }

    /// Whether any panel is still on its way to where its morph ends.
    #[must_use]
    pub fn animating(&self) -> bool {
        self.morphs.values().any(|morph| morph.start.is_some())
    }

    /// Whether `frame`'s panel is drawn away from its natural extent.
    #[must_use]
    pub fn morphing(&self, frame: FrameId) -> bool {
        self.morphs.contains_key(&frame)
    }

    /// Fly to `frame` (natural extent `bounds`) and lock on it, morphing it to fill `viewport`.
    /// Returns whether the frame is known.
    pub fn snap(
        &mut self,
        stack: &mut FrameStack,
        state: &mut PlaneState,
        frame: FrameId,
        bounds: WorldRect,
        viewport: Rect,
        now: Instant,
    ) -> bool {
        if stack.frame(frame).is_none() {
            return false;
        }
        if let Some(old) = self.snapped.take()
            && old != frame
        {
            self.release_frame(old, now);
        }
        let from = self.rect(frame, bounds, now);
        self.bounds.insert(frame, bounds);
        self.morphs.insert(
            frame,
            Morph {
                from,
                to: viewport_shaped(bounds, viewport),
                start: Some(now),
            },
        );
        let locked = stack.lock(state, frame, from);
        self.snapped = Some(frame);
        locked
    }

    /// Snap at once, without any motion (the first frame, or a restored view).
    pub fn snap_now(
        &mut self,
        stack: &mut FrameStack,
        state: &mut PlaneState,
        frame: FrameId,
        bounds: WorldRect,
        viewport: Rect,
    ) -> bool {
        if stack.frame(frame).is_none() {
            return false;
        }
        let to = viewport_shaped(bounds, viewport);
        self.bounds.insert(frame, bounds);
        self.morphs.insert(
            frame,
            Morph {
                from: to,
                to,
                start: None,
            },
        );
        self.snapped = Some(frame);
        let locked = stack.lock(state, frame, to);
        state.settle();
        let _ = stack.update(state);
        state.settle();
        locked
    }

    fn release_frame(&mut self, frame: FrameId, now: Instant) {
        let Some(bounds) = self.bounds.get(&frame).copied() else {
            self.morphs.remove(&frame);
            return;
        };
        let from = self.rect(frame, bounds, now);
        self.morphs.insert(
            frame,
            Morph {
                from,
                to: bounds,
                start: Some(now),
            },
        );
    }

    /// Release the snap: the panel eases back to its natural extent; the camera stays.
    pub fn release(&mut self, state: &mut PlaneState, now: Instant) {
        if let Some(frame) = self.snapped.take() {
            state.unlock();
            self.release_frame(frame, now);
        }
    }

    /// Forget a frame that left the plane.
    pub fn forget(&mut self, frame: FrameId) {
        self.morphs.remove(&frame);
        self.bounds.remove(&frame);
        if self.snapped == Some(frame) {
            self.snapped = None;
        }
    }

    /// Bring the lock up to date for `viewport` at `now` (call each frame before re-rooting):
    /// the snapped panel's target follows the viewport's size, and the lock follows its drawn
    /// rectangle. Returns `false` when a manual camera change released the lock (the snap is
    /// then released).
    pub fn follow(
        &mut self,
        stack: &mut FrameStack,
        state: &mut PlaneState,
        viewport: Rect,
        now: Instant,
    ) -> bool {
        let Some(frame) = self.snapped else {
            return true;
        };
        let Some(bounds) = self.bounds.get(&frame).copied() else {
            return true;
        };
        let shaped = viewport_shaped(bounds, viewport);
        if let Some(morph) = self.morphs.get_mut(&frame)
            && morph.to != shaped
        {
            if morph.arrived(now) {
                *morph = Morph {
                    from: shaped,
                    to: shaped,
                    start: None,
                };
            } else {
                morph.to = shaped;
            }
        }
        let rect = self.rect(frame, bounds, now);
        if stack.set_lock_rect(state, frame, rect) {
            return true;
        }
        self.snapped = None;
        self.release_frame(frame, now);
        false
    }

    /// Drop morphs that arrived back at their natural extent; returns whether any panel still
    /// morphs after `now`.
    pub fn advance(&mut self, now: Instant) -> bool {
        let snapped = self.snapped;
        let bounds = &self.bounds;
        self.morphs.retain(|frame, morph| {
            Some(*frame) == snapped
                || !morph.arrived(now)
                || bounds.get(frame).is_none_or(|b| morph.to != *b)
        });
        self.bounds
            .retain(|frame, _| self.morphs.contains_key(frame) || Some(*frame) == snapped);
        for morph in self.morphs.values_mut() {
            if morph.start.is_some() && morph.arrived(now) {
                morph.from = morph.to;
                morph.start = None;
            }
        }
        self.morphs.values().any(|morph| morph.start.is_some())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bmux_tui_components::plane::{Frame, FrameStackConfig, PlaneConfig, ZoomLimits};

    const BOUNDS: WorldRect = WorldRect::new(0.0, 0.0, 120.0, 40.0);

    fn plane() -> (FrameStack, PlaneState) {
        let mut stack = FrameStack::new(
            FrameStackConfig::DEFAULT,
            FrameId(0),
            WorldRect::new(0.0, 0.0, 1000.0, 400.0),
        );
        stack.set_frame(
            FrameId(1),
            Frame::nested(
                FrameId(0),
                bmux_tui_components::plane::WorldTransform::new(1.0, 300.0, 100.0),
                BOUNDS,
            ),
        );
        stack.set_frame(
            FrameId(2),
            Frame::nested(
                FrameId(1),
                bmux_tui_components::plane::WorldTransform::new(0.2, 10.0, 20.0),
                BOUNDS,
            ),
        );
        let mut state = PlaneState::new(PlaneConfig {
            zoom: ZoomLimits {
                min: 0.002,
                max: 40.0,
            },
            ..PlaneConfig::DEFAULT
        });
        state.set_viewport(Rect::new(0, 0, 140, 45));
        (stack, state)
    }

    fn run(snap: &mut Snap, stack: &mut FrameStack, state: &mut PlaneState, start: Instant) {
        let viewport = state.viewport();
        for step in 1..=120 {
            let now = start + Duration::from_millis(step * 16);
            assert!(snap.follow(stack, state, viewport, now));
            let _ = stack.update(state);
            let _ = state.step(now);
            let _ = stack.update(state);
            let _ = snap.advance(now);
        }
    }

    #[test]
    fn a_nested_snap_lands_at_one_to_one_and_survives_resizes_exactly() {
        let (mut stack, mut state) = plane();
        let mut snap = Snap::default();
        let start = Instant::now();
        let viewport = state.viewport();
        assert!(snap.snap(&mut stack, &mut state, FrameId(2), BOUNDS, viewport, start));
        run(&mut snap, &mut stack, &mut state, start);
        assert_eq!(
            stack.anchor(),
            FrameId(2),
            "re-rooted into the snapped frame"
        );
        assert!(state.is_lock_engaged());
        assert!((state.camera().zoom - 1.0).abs() < 1e-9, "1:1 cells");
        let rect = snap.rect(FrameId(2), BOUNDS, start + Duration::from_secs(5));
        let (x, y) = state.to_screen(rect.x, rect.y);
        assert!(x.abs() < 1e-6 && y.abs() < 1e-6);
        for (width, height) in [(100, 30), (200, 60), (3, 1)] {
            let viewport = Rect::new(0, 0, width, height);
            state.set_viewport(viewport);
            let now = start + Duration::from_secs(6);
            assert!(snap.follow(&mut stack, &mut state, viewport, now));
            assert!(!state.is_animating(), "a resize re-places exactly");
            let rect = snap.rect(FrameId(2), BOUNDS, now);
            assert_eq!(state.to_screen(rect.x, rect.y), (0.0, 0.0));
            assert_eq!(
                state.to_screen(rect.right(), rect.bottom()),
                (f64::from(width), f64::from(height))
            );
        }
    }

    #[test]
    fn a_manual_zoom_releases_the_snap_and_the_panel_eases_back() {
        let (mut stack, mut state) = plane();
        let mut snap = Snap::default();
        let start = Instant::now();
        let viewport = state.viewport();
        snap.snap_now(&mut stack, &mut state, FrameId(1), BOUNDS, viewport);
        assert!(state.is_lock_engaged());
        state.zoom_by(0.5, None);
        let now = start + Duration::from_millis(10);
        assert!(!snap.follow(&mut stack, &mut state, viewport, now));
        assert_eq!(snap.snapped(), None);
        assert!(snap.morphing(FrameId(1)));
        let later = now + MORPH * 2;
        assert!(!snap.advance(later));
        assert_eq!(snap.rect(FrameId(1), BOUNDS, later), BOUNDS);
        assert!(!snap.morphing(FrameId(1)));
    }
}

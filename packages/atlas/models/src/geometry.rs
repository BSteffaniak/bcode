//! Abstract world-unit geometry and frame transforms.
//!
//! One unit is one terminal-independent "cell" of the frame it is expressed in: a panel's
//! local frame measures its own content, and the root frame measures top-level panels at
//! their natural size. A renderer decides how many device pixels or terminal cells a unit
//! occupies at a given zoom.

use serde::{Deserialize, Serialize};

/// A point in some frame's units.
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
pub struct Point {
    /// Horizontal coordinate.
    pub x: f64,
    /// Vertical coordinate (grows downward).
    pub y: f64,
}

impl Point {
    /// A point at `(x, y)`.
    #[must_use]
    pub const fn new(x: f64, y: f64) -> Self {
        Self { x, y }
    }
}

/// A size in some frame's units.
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
pub struct Size {
    /// Horizontal extent.
    pub width: f64,
    /// Vertical extent.
    pub height: f64,
}

impl Size {
    /// A size of `width` by `height`.
    #[must_use]
    pub const fn new(width: f64, height: f64) -> Self {
        Self { width, height }
    }

    /// Area; zero for degenerate or negative sizes.
    #[must_use]
    pub fn area(self) -> f64 {
        self.width.max(0.0) * self.height.max(0.0)
    }
}

/// An axis-aligned rectangle in some frame's units.
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
pub struct Rect {
    /// Left edge.
    pub x: f64,
    /// Top edge.
    pub y: f64,
    /// Width; never negative for rectangles produced by this crate.
    pub width: f64,
    /// Height; never negative for rectangles produced by this crate.
    pub height: f64,
}

impl Rect {
    /// A rectangle with its top-left corner at `(x, y)`.
    #[must_use]
    pub const fn new(x: f64, y: f64, width: f64, height: f64) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    /// A rectangle at `origin` with `size`.
    #[must_use]
    pub const fn from_origin_size(origin: Point, size: Size) -> Self {
        Self::new(origin.x, origin.y, size.width, size.height)
    }

    /// Top-left corner.
    #[must_use]
    pub const fn origin(self) -> Point {
        Point::new(self.x, self.y)
    }

    /// Width and height.
    #[must_use]
    pub const fn size(self) -> Size {
        Size::new(self.width, self.height)
    }

    /// Right edge.
    #[must_use]
    pub fn right(self) -> f64 {
        self.x + self.width
    }

    /// Bottom edge.
    #[must_use]
    pub fn bottom(self) -> f64 {
        self.y + self.height
    }

    /// Centre point.
    #[must_use]
    pub const fn center(self) -> Point {
        Point::new(
            self.width.mul_add(0.5, self.x),
            self.height.mul_add(0.5, self.y),
        )
    }

    /// Whether the rectangle has no positive area.
    #[must_use]
    pub fn is_empty(self) -> bool {
        self.width <= 0.0 || self.height <= 0.0
    }

    /// The overlapping region, or `None` when the rectangles do not overlap with positive area.
    #[must_use]
    pub fn intersection(self, other: Self) -> Option<Self> {
        let x = self.x.max(other.x);
        let y = self.y.max(other.y);
        let right = self.right().min(other.right());
        let bottom = self.bottom().min(other.bottom());
        (right > x && bottom > y).then(|| Self::new(x, y, right - x, bottom - y))
    }

    /// Whether the rectangles overlap with positive area.
    #[must_use]
    pub fn intersects(self, other: Self) -> bool {
        self.intersection(other).is_some()
    }

    /// Whether `point` lies inside (left/top inclusive, right/bottom exclusive).
    #[must_use]
    pub fn contains(self, point: Point) -> bool {
        point.x >= self.x && point.y >= self.y && point.x < self.right() && point.y < self.bottom()
    }

    /// The smallest rectangle containing both.
    #[must_use]
    pub fn union(self, other: Self) -> Self {
        let x = self.x.min(other.x);
        let y = self.y.min(other.y);
        Self::new(
            x,
            y,
            self.right().max(other.right()) - x,
            self.bottom().max(other.bottom()) - y,
        )
    }

    /// Distance from this rectangle's centre to `point`.
    #[must_use]
    pub fn center_distance(self, point: Point) -> f64 {
        let center = self.center();
        (center.x - point.x).hypot(center.y - point.y)
    }

    /// This rectangle grown by `margin` on every side (shrunk when negative, never below zero).
    #[must_use]
    pub const fn inflate(self, margin: f64) -> Self {
        let width = 2.0f64.mul_add(margin, self.width).max(0.0);
        let height = 2.0f64.mul_add(margin, self.height).max(0.0);
        let center = self.center();
        Self::new(
            width.mul_add(-0.5, center.x),
            height.mul_add(-0.5, center.y),
            width,
            height,
        )
    }
}

/// Places a child frame inside its parent: `parent = translation + scale × local`.
///
/// Transforms are uniform (one scale for both axes) so a nested panel keeps its aspect
/// ratio. They compose and invert exactly up to floating-point rounding, which keeps deep
/// nesting stable when a renderer re-roots its camera through them.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct FrameTransform {
    /// Parent units per local unit. [`Self::fit`] never makes it negative, but makes it zero
    /// for degenerate input.
    pub scale: f64,
    /// Parent-frame position of the local origin, horizontal.
    pub translate_x: f64,
    /// Parent-frame position of the local origin, vertical.
    pub translate_y: f64,
}

impl Default for FrameTransform {
    fn default() -> Self {
        Self::IDENTITY
    }
}

impl FrameTransform {
    /// The transform that changes nothing.
    pub const IDENTITY: Self = Self {
        scale: 1.0,
        translate_x: 0.0,
        translate_y: 0.0,
    };

    /// A transform with the given scale and translation.
    #[must_use]
    pub const fn new(scale: f64, translate_x: f64, translate_y: f64) -> Self {
        Self {
            scale,
            translate_x,
            translate_y,
        }
    }

    /// The transform that maps a local frame of `natural` size into `slot` (parent units),
    /// fitting uniformly and aligning to the slot's top-left corner.
    ///
    /// Degenerate natural sizes yield a zero-scale transform at the slot origin.
    #[must_use]
    pub fn fit(natural: Size, slot: Rect) -> Self {
        let scale = if natural.width > 0.0 && natural.height > 0.0 {
            (slot.width / natural.width)
                .min(slot.height / natural.height)
                .max(0.0)
        } else {
            0.0
        };
        Self::new(scale, slot.x, slot.y)
    }

    /// Map a local point into the parent frame.
    #[must_use]
    pub const fn apply_point(self, point: Point) -> Point {
        Point::new(
            self.scale.mul_add(point.x, self.translate_x),
            self.scale.mul_add(point.y, self.translate_y),
        )
    }

    /// Map a local rectangle into the parent frame.
    #[must_use]
    pub const fn apply_rect(self, rect: Rect) -> Rect {
        let origin = self.apply_point(rect.origin());
        Rect::new(
            origin.x,
            origin.y,
            rect.width * self.scale,
            rect.height * self.scale,
        )
    }

    /// `self ∘ inner`: first apply `inner` (child → self's local), then `self`.
    #[must_use]
    pub const fn then_inner(self, inner: Self) -> Self {
        let origin = self.apply_point(Point::new(inner.translate_x, inner.translate_y));
        Self::new(self.scale * inner.scale, origin.x, origin.y)
    }

    /// The inverse transform (parent → local), or `None` unless the scale is finite and
    /// positive.
    #[must_use]
    pub fn inverse(self) -> Option<Self> {
        (self.scale.is_finite() && self.scale > 0.0).then(|| {
            let scale = self.scale.recip();
            Self::new(scale, -self.translate_x * scale, -self.translate_y * scale)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(a: f64, b: f64) -> bool {
        (a - b).abs() <= 1e-9 * a.abs().max(b.abs()).max(1.0)
    }

    #[test]
    fn fit_preserves_aspect_and_aligns_top_left() {
        let transform =
            FrameTransform::fit(Size::new(100.0, 50.0), Rect::new(10.0, 20.0, 50.0, 40.0));
        assert!(close(transform.scale, 0.5));
        let mapped = transform.apply_rect(Rect::new(0.0, 0.0, 100.0, 50.0));
        assert_eq!(mapped, Rect::new(10.0, 20.0, 50.0, 25.0));
    }

    #[test]
    fn composition_matches_sequential_application_and_inverts() {
        let outer = FrameTransform::new(0.25, 3.0, -7.0);
        let inner = FrameTransform::new(0.125, 11.0, 5.0);
        let composed = outer.then_inner(inner);
        let point = Point::new(13.0, 17.0);
        let direct = outer.apply_point(inner.apply_point(point));
        let via = composed.apply_point(point);
        assert!(close(direct.x, via.x) && close(direct.y, via.y));
        let back = composed.inverse().unwrap().apply_point(via);
        assert!(close(back.x, point.x) && close(back.y, point.y));
        assert!(FrameTransform::new(0.0, 1.0, 1.0).inverse().is_none());
    }

    #[test]
    fn rect_set_operations() {
        let a = Rect::new(0.0, 0.0, 10.0, 10.0);
        let b = Rect::new(5.0, 5.0, 10.0, 10.0);
        assert_eq!(a.intersection(b), Some(Rect::new(5.0, 5.0, 5.0, 5.0)));
        assert!(!a.intersects(Rect::new(10.0, 0.0, 5.0, 5.0)));
        assert_eq!(a.union(b), Rect::new(0.0, 0.0, 15.0, 15.0));
        assert!(a.contains(Point::new(0.0, 9.999)));
        assert!(!a.contains(Point::new(10.0, 1.0)));
        assert_eq!(a.inflate(1.0), Rect::new(-1.0, -1.0, 12.0, 12.0));
        assert_eq!(a.inflate(-6.0).size(), Size::new(0.0, 0.0));
    }
}

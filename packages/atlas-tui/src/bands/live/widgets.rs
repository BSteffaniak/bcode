//! Small layout components the live band composes from BMUX primitives.

use std::borrow::Cow;
use std::cell::RefCell;

use bmux_tui::blend::CellBlend;
use bmux_tui::component::{
    ChildLayout, Component, ComponentRevision, Constraints, Element, EventCx, LayoutCx, LayoutId,
    LayoutNode, LogicalSize,
};
use bmux_tui::event::{Event, EventOutcome, MouseButton, MouseEventKind};
use bmux_tui::geometry::Rect;
use bmux_tui::hit::{HitRegion, HitRole};
use bmux_tui::paint::{LocalRect, PaintCx};
use bmux_tui::style::Style;
use bmux_tui::text::Line;

/// Fewest content columns a [`Gutter`] keeps beside its marker; narrower, the marker is
/// dropped and the content takes the whole width.
pub const GUTTER_MIN_CONTENT: u64 = 4;

/// A one-row marker (`› `, `● `) beside content indented by the marker's painted width.
///
/// The marker's width comes from BMUX's display-width measurement of the marker line, and the
/// same value places the content, paints the marker and offsets the content's hit regions.
/// Below [`GUTTER_MIN_CONTENT`] spare columns the marker is dropped (explicit narrow
/// degradation) rather than squeezing the content to nothing.
pub struct Gutter<'a> {
    marker: Line,
    child: Element<'a>,
}

impl<'a> Gutter<'a> {
    /// Content `child` behind `marker`.
    #[must_use]
    pub fn new(marker: Line, child: impl Component + 'a) -> Self {
        Self {
            marker,
            child: Element::new(child),
        }
    }

    /// The marker's width in cells.
    fn marker_width(&self) -> u64 {
        u64::try_from(self.marker.width()).unwrap_or(u64::MAX)
    }
}

impl Component for Gutter<'_> {
    fn layout(&self, constraints: Constraints, cx: &mut LayoutCx) -> LayoutNode {
        let width = constraints.max_width();
        let marker = self.marker_width();
        let indent = if width >= marker.saturating_add(GUTTER_MIN_CONTENT) {
            marker
        } else {
            0
        };
        let child = self.child.layout(constraints.inset(indent, 0), cx);
        let height = child.size.height.max(u64::from(indent > 0));
        LayoutNode::with_children(
            LayoutId::new("atlas.gutter"),
            constraints.constrain(LogicalSize::new(width, height)),
            vec![ChildLayout::new(indent, 0, child)],
        )
    }

    fn paint(&self, layout: &LayoutNode, cx: &mut PaintCx<'_, '_>) {
        let Some(child) = layout.children.first() else {
            return;
        };
        if child.x > 0 {
            cx.write_line(
                LocalRect::new(0, 0, u16::try_from(child.x).unwrap_or(u16::MAX), 1),
                &self.marker,
            );
        }
        cx.paint_retained(&self.child, child);
    }

    fn event(&self, event: &Event, layout: &LayoutNode, cx: &mut EventCx<'_>) -> EventOutcome {
        layout
            .children
            .first()
            .map_or(EventOutcome::Ignored, |child| {
                cx.with_child(child, |cx| self.child.event(event, &child.node, cx))
            })
    }

    fn revision(&self) -> ComponentRevision {
        self.child.revision()
    }
}

/// A full-width horizontal rule.
pub struct Rule {
    pub symbol: &'static str,
    pub style: Style,
}

impl Component for Rule {
    fn layout(&self, constraints: Constraints, cx: &mut LayoutCx) -> LayoutNode {
        cx.record_measurement();
        LayoutNode::leaf(
            LayoutId::new("atlas.rule"),
            constraints.constrain(LogicalSize::new(constraints.max_width(), 1)),
        )
    }

    fn paint(&self, layout: &LayoutNode, cx: &mut PaintCx<'_, '_>) {
        let width = u16::try_from(layout.size.width).unwrap_or(u16::MAX);
        if width > 0 && layout.size.height > 0 {
            cx.fill(LocalRect::new(0, 0, width, 1), self.symbol, self.style);
        }
    }
}

/// A clickable region around one child that records its key into a caller-owned queue when
/// pressed with the left button.
///
/// The hit region is registered over exactly the laid-out rectangle the child is painted in,
/// and the press test uses the same rectangle clipped to what is visible, so painting, hit
/// regions and input agree under clipping and scrolling.
pub struct Toggle<'a> {
    id: LayoutId,
    key: Cow<'a, str>,
    child: Element<'a>,
    pressed: &'a RefCell<Vec<String>>,
    forward: bool,
}

impl<'a> Toggle<'a> {
    /// A toggle for item `key` around `child`, queueing presses into `pressed`.
    #[must_use]
    pub fn new(
        key: impl Into<Cow<'a, str>>,
        child: impl Component + 'a,
        pressed: &'a RefCell<Vec<String>>,
    ) -> Self {
        let key = key.into();
        Self {
            id: LayoutId::new(format!("atlas.toggle.{key}")),
            key,
            child: Element::new(child),
            pressed,
            forward: false,
        }
    }

    /// Return this toggle identified under `prefix` instead of `atlas.toggle` (its hit region
    /// and layout identity), for presses that are not transcript item toggles.
    #[must_use]
    pub fn scoped(mut self, prefix: &str) -> Self {
        self.id = LayoutId::new(format!("{prefix}.{}", self.key));
        self
    }

    /// Return this toggle passing every event on to its child after recording a press (a
    /// focusable region around an interactive child, such as the composer).
    #[must_use]
    pub const fn forwarding(mut self) -> Self {
        self.forward = true;
        self
    }
}

impl Component for Toggle<'_> {
    fn layout(&self, constraints: Constraints, cx: &mut LayoutCx) -> LayoutNode {
        let child = self.child.layout(constraints, cx);
        LayoutNode::with_children(
            self.id.clone(),
            child.size,
            vec![ChildLayout::new(0, 0, child)],
        )
    }

    fn paint(&self, layout: &LayoutNode, cx: &mut PaintCx<'_, '_>) {
        if let Some(child) = layout.children.first() {
            cx.paint_retained(&self.child, child);
        }
        let width = u16::try_from(layout.size.width).unwrap_or(u16::MAX);
        let height = u16::try_from(layout.size.height).unwrap_or(u16::MAX);
        if width > 0 && height > 0 {
            cx.push_hit(
                HitRegion::new(self.id.as_str().to_owned(), Rect::new(0, 0, width, height))
                    .role(HitRole::Action),
            );
        }
    }

    fn event(&self, event: &Event, layout: &LayoutNode, cx: &mut EventCx<'_>) -> EventOutcome {
        let pressed = match event {
            Event::Mouse(mouse) if mouse.kind == MouseEventKind::Down(MouseButton::Left) => cx
                .find_visible_rect(&layout.id)
                .is_some_and(|visible| visible.contains(mouse.position)),
            _ => false,
        };
        if pressed {
            self.pressed
                .borrow_mut()
                .push(self.key.clone().into_owned());
        }
        if self.forward
            && let Some(child) = layout.children.first()
        {
            let outcome = cx.with_child(child, |cx| self.child.event(event, &child.node, cx));
            if outcome != EventOutcome::Ignored || !pressed {
                return outcome;
            }
        }
        if pressed {
            EventOutcome::Redraw
        } else {
            EventOutcome::Ignored
        }
    }

    fn revision(&self) -> ComponentRevision {
        self.child.revision()
    }
}

/// One-row children laid out left to right, separated by `gap` columns, going on in the next
/// row when one does not fit beside the previous.
///
/// A child wider than a whole row is cut to it. Children past the rows available are left out
/// (not painted, not routed).
pub struct Flow<'a> {
    id: LayoutId,
    gap: u64,
    children: Vec<Element<'a>>,
}

impl<'a> Flow<'a> {
    /// An empty flow identified as `id`.
    #[must_use]
    pub fn new(id: impl Into<String>, gap: u64) -> Self {
        Self {
            id: LayoutId::new(id.into()),
            gap,
            children: Vec::new(),
        }
    }

    /// Append `child`.
    #[must_use]
    pub fn child(mut self, child: impl Component + 'a) -> Self {
        self.children.push(Element::new(child));
        self
    }
}

impl Component for Flow<'_> {
    fn layout(&self, constraints: Constraints, cx: &mut LayoutCx) -> LayoutNode {
        let width = constraints.max_width();
        let rows = constraints.max_height().unwrap_or(u64::MAX);
        let (mut x, mut y) = (0u64, 0u64);
        let mut placed = Vec::new();
        for child in &self.children {
            if width == 0 {
                break;
            }
            let node = child.layout(Constraints::new(0, width, 1, Some(1)), cx);
            if x > 0 && x.saturating_add(node.size.width) > width {
                x = 0;
                y += 1;
            }
            if y >= rows {
                break;
            }
            let next = x.saturating_add(node.size.width);
            placed.push(ChildLayout::new(x, y, node));
            x = next.saturating_add(self.gap);
        }
        let height = placed.last().map_or(0, |last| last.y + 1);
        LayoutNode::with_children(
            self.id.clone(),
            constraints.constrain(LogicalSize::new(width, height)),
            placed,
        )
    }

    fn paint(&self, layout: &LayoutNode, cx: &mut PaintCx<'_, '_>) {
        for (child, placed) in self.children.iter().zip(&layout.children) {
            cx.paint_retained(child, placed);
        }
    }

    fn event(&self, event: &Event, layout: &LayoutNode, cx: &mut EventCx<'_>) -> EventOutcome {
        for (child, placed) in self.children.iter().zip(&layout.children) {
            let outcome = cx.with_child(placed, |cx| child.event(event, &placed.node, cx));
            if outcome != EventOutcome::Ignored {
                return outcome;
            }
        }
        EventOutcome::Ignored
    }
}

/// A child that records `id` in `seen` when a frame paints any of it.
pub struct Seen<'a> {
    /// The child.
    pub child: Element<'a>,
    /// What the child shows.
    pub id: String,
    /// Where it is recorded.
    pub seen: &'a RefCell<Option<String>>,
}

impl Component for Seen<'_> {
    fn layout(&self, constraints: Constraints, cx: &mut LayoutCx) -> LayoutNode {
        self.child.layout(constraints, cx)
    }

    fn paint(&self, layout: &LayoutNode, cx: &mut PaintCx<'_, '_>) {
        self.child.paint(layout, cx);
        if layout.size.width > 0 && layout.size.height > 0 && !cx.clip().is_empty() {
            *self.seen.borrow_mut() = Some(self.id.clone());
        }
    }

    fn event(&self, event: &Event, layout: &LayoutNode, cx: &mut EventCx<'_>) -> EventOutcome {
        self.child.event(event, layout, cx)
    }
}

/// A child drawn faded toward its background by a cell blend after it paints: the crossfade
/// of content that just changed. Symbols, geometry, hit regions and input are the child's.
pub struct Faded<C> {
    /// The child.
    pub child: C,
    /// The blend applied over the child's cells.
    pub blend: CellBlend,
}

impl<C: Component> Component for Faded<C> {
    fn layout(&self, constraints: Constraints, cx: &mut LayoutCx) -> LayoutNode {
        self.child.layout(constraints, cx)
    }

    fn paint(&self, layout: &LayoutNode, cx: &mut PaintCx<'_, '_>) {
        self.child.paint(layout, cx);
        let width = u16::try_from(layout.size.width).unwrap_or(u16::MAX);
        let height = u16::try_from(layout.size.height).unwrap_or(u16::MAX);
        if width > 0 && height > 0 {
            cx.blend(LocalRect::new(0, 0, width, height), self.blend);
        }
    }

    fn event(&self, event: &Event, layout: &LayoutNode, cx: &mut EventCx<'_>) -> EventOutcome {
        self.child.event(event, layout, cx)
    }

    fn revision(&self) -> ComponentRevision {
        let bits = self.blend.fade.to_bits();
        self.child
            .revision()
            .combine(ComponentRevision::new(bits, bits))
    }
}

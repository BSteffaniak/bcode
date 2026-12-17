//! Small layout components the live band composes from BMUX primitives.

use std::cell::RefCell;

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
    key: &'a str,
    child: Element<'a>,
    pressed: &'a RefCell<Vec<String>>,
}

impl<'a> Toggle<'a> {
    /// A toggle for item `key` around `child`, queueing presses into `pressed`.
    #[must_use]
    pub fn new(
        key: &'a str,
        child: impl Component + 'a,
        pressed: &'a RefCell<Vec<String>>,
    ) -> Self {
        Self {
            id: LayoutId::new(format!("atlas.toggle.{key}")),
            key,
            child: Element::new(child),
            pressed,
        }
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
        let Event::Mouse(mouse) = event else {
            return EventOutcome::Ignored;
        };
        if mouse.kind != MouseEventKind::Down(MouseButton::Left) {
            return EventOutcome::Ignored;
        }
        let Some(visible) = cx.find_visible_rect(&layout.id) else {
            return EventOutcome::Ignored;
        };
        if !visible.contains(mouse.position) {
            return EventOutcome::Ignored;
        }
        self.pressed.borrow_mut().push(self.key.to_owned());
        EventOutcome::Redraw
    }

    fn revision(&self) -> ComponentRevision {
        self.child.revision()
    }
}

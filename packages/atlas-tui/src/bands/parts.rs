//! Layout pieces the bands compose: single truncated rows and bounded vertical stacks.
//!
//! Text measurement, wrapping and truncation are BMUX's ([`Line::truncate`],
//! [`TextBlock`](bmux_tui::composition::TextBlock)). These pieces only decide which rows go
//! where, and every child is constrained to the rows that remain, so nothing a band lays out
//! extends past its area.

use bmux_tui::component::{
    ChildLayout, Component, ComponentRevision, Constraints, Element, LayoutCx, LayoutId,
    LayoutNode, LogicalSize,
};
use bmux_tui::paint::{LocalRect, PaintCx};
use bmux_tui::text::{Line, TrailingAlign, TrailingPlacement};

/// One row of styled text, truncated with an ellipsis to the width it gets.
///
/// An optional trailing segment (a badge, a status word) stays visible: the line gives up its
/// cells first, through BMUX's [`Line::with_trailing`].
pub struct LineRow {
    line: Line,
    trailing: Option<Line>,
}

impl LineRow {
    /// A row showing `line`, truncated from its end.
    #[must_use]
    pub const fn new(line: Line) -> Self {
        Self {
            line,
            trailing: None,
        }
    }

    /// A row showing `line` followed by `trailing`, which is kept visible while the line is
    /// truncated.
    #[must_use]
    pub fn with_trailing(line: Line, trailing: Line) -> Self {
        Self {
            line,
            trailing: (!trailing.spans.is_empty()).then_some(trailing),
        }
    }

    /// The line as drawn in `width` cells.
    #[must_use]
    pub fn fitted(&self, width: usize) -> Line {
        let placement = TrailingPlacement {
            align: TrailingAlign::AfterContent,
            keep_visible: true,
            gap: 1,
        };
        self.trailing.as_ref().map_or_else(
            || self.line.truncate(width),
            |trailing| {
                self.line
                    .with_trailing(trailing, width, placement)
                    .truncate(width)
            },
        )
    }

    /// Paint the row into row 0 of `cx`, `width` cells wide.
    pub fn paint_into(&self, cx: &mut PaintCx<'_, '_>, width: u16) {
        if width == 0 {
            return;
        }
        cx.write_line(
            LocalRect::new(0, 0, width, 1),
            &self.fitted(usize::from(width)),
        );
    }
}

impl Component for LineRow {
    fn layout(&self, constraints: Constraints, cx: &mut LayoutCx) -> LayoutNode {
        cx.record_measurement();
        let width = constraints.max_width();
        let height = u64::from(width > 0);
        LayoutNode::leaf(
            LayoutId::new("atlas.band.row"),
            constraints.constrain(LogicalSize::new(width, height)),
        )
    }

    fn paint(&self, layout: &LayoutNode, cx: &mut PaintCx<'_, '_>) {
        if layout.size.height == 0 {
            return;
        }
        self.paint_into(cx, u16::try_from(layout.size.width).unwrap_or(u16::MAX));
    }
}

/// Children stacked top to bottom, each limited to the rows the ones above it left.
///
/// Children that get no rows are laid out empty and not painted: the most
/// important rows go first and the rest degrade away.
#[derive(Default)]
pub struct Rows<'a> {
    id: &'static str,
    children: Vec<Element<'a>>,
}

impl<'a> Rows<'a> {
    /// An empty stack with layout identity `id`.
    #[must_use]
    pub const fn new(id: &'static str) -> Self {
        Self {
            id,
            children: Vec::new(),
        }
    }

    /// Append `child`.
    pub fn push(&mut self, child: impl Component + 'a) {
        self.children.push(Element::new(child));
    }

    /// Whether the stack has no children.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.children.is_empty()
    }
}

impl Component for Rows<'_> {
    fn layout(&self, constraints: Constraints, cx: &mut LayoutCx) -> LayoutNode {
        let width = constraints.max_width();
        let mut remaining = constraints.max_height();
        let mut y = 0u64;
        let mut placed = Vec::with_capacity(self.children.len());
        for child in &self.children {
            let node = child.layout(Constraints::new(width, width, 0, remaining), cx);
            let height = remaining.map_or(node.size.height, |rows| node.size.height.min(rows));
            placed.push(ChildLayout::new(0, y, node));
            y = y.saturating_add(height);
            remaining = remaining.map(|rows| rows.saturating_sub(height));
        }
        LayoutNode::with_children(
            LayoutId::new(self.id),
            constraints.constrain(LogicalSize::new(width, y)),
            placed,
        )
    }

    fn paint(&self, layout: &LayoutNode, cx: &mut PaintCx<'_, '_>) {
        for (child, placement) in self.children.iter().zip(&layout.children) {
            if placement.node.size.height > 0 && placement.y < layout.size.height {
                cx.paint_retained(child, placement);
            }
        }
    }

    fn revision(&self) -> ComponentRevision {
        self.children
            .iter()
            .fold(ComponentRevision::new(0, 0), |revision, child| {
                revision.combine(child.revision())
            })
    }
}

/// The tail of a list: children laid out from the last upward until the rows run out.
///
/// The kept children are stacked top to bottom. Each is offered the rows left, so the topmost
/// may be cut short. One that comes out taller than that is left out, except the last, which is
/// clipped to the area so a tall final item still shows its beginning.
pub struct TailRows<'a> {
    id: &'static str,
    children: Vec<(Option<LayoutId>, Element<'a>)>,
}

impl<'a> TailRows<'a> {
    /// An empty tail with layout identity `id`.
    #[must_use]
    pub const fn new(id: &'static str) -> Self {
        Self {
            id,
            children: Vec::new(),
        }
    }

    /// Append `child`.
    pub fn push(&mut self, child: impl Component + 'a) {
        self.children.push((None, Element::new(child)));
    }

    /// Append `child`, findable in the layout by `id` (see [`find_child`]).
    pub fn push_keyed(&mut self, id: LayoutId, child: impl Component + 'a) {
        self.children.push((Some(id), Element::new(child)));
    }

    /// Whether the tail has no children.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.children.is_empty()
    }
}

impl Component for TailRows<'_> {
    fn layout(&self, constraints: Constraints, cx: &mut LayoutCx) -> LayoutNode {
        let width = constraints.max_width();
        let budget = constraints.max_height();
        let mut used = 0u64;
        let mut nodes: Vec<Option<LayoutNode>> = vec![None; self.children.len()];
        for (index, (_, child)) in self.children.iter().enumerate().rev() {
            if budget.is_some_and(|rows| used >= rows) {
                break;
            }
            let left = budget.map(|rows| rows - used);
            let node = child.layout(Constraints::new(width, width, 0, left), cx);
            let fits = left.is_none_or(|rows| node.size.height <= rows);
            if !fits && used > 0 {
                break;
            }
            used = used.saturating_add(node.size.height);
            nodes[index] = Some(node);
        }
        // One placement per child, in order; children left out are empty and not painted.
        let mut y = 0u64;
        let mut placed = Vec::with_capacity(self.children.len());
        for ((id, _), node) in self.children.iter().zip(nodes) {
            let Some(node) = node else {
                placed.push(ChildLayout::new(
                    0,
                    y,
                    LayoutNode::leaf(LayoutId::new("atlas.band.omitted"), LogicalSize::new(0, 0)),
                ));
                continue;
            };
            let height = node.size.height;
            let node = match id {
                Some(id) => LayoutNode::with_children(
                    id.clone(),
                    node.size,
                    vec![ChildLayout::new(0, 0, node)],
                ),
                None => node,
            };
            placed.push(ChildLayout::new(0, y, node));
            y = y.saturating_add(height);
        }
        LayoutNode::with_children(
            LayoutId::new(self.id),
            constraints.constrain(LogicalSize::new(width, y)),
            placed,
        )
    }

    fn paint(&self, layout: &LayoutNode, cx: &mut PaintCx<'_, '_>) {
        for ((id, child), placement) in self.children.iter().zip(&layout.children) {
            if placement.node.size.height == 0 || placement.y >= layout.size.height {
                continue;
            }
            if id.is_some() {
                // A keyed wrapper: the child's own layout is inside it.
                if let Some(inner) = placement.node.children.first() {
                    cx.paint_retained_at(
                        child,
                        i32::try_from(placement.x).unwrap_or(i32::MAX),
                        i64::try_from(placement.y).unwrap_or(i64::MAX),
                        &inner.node,
                    );
                }
            } else {
                cx.paint_retained(child, placement);
            }
        }
    }

    fn revision(&self) -> ComponentRevision {
        self.children
            .iter()
            .fold(ComponentRevision::new(0, 0), |revision, (_, child)| {
                revision.combine(child.revision())
            })
    }
}

/// The rectangle (x, y, width, height in the layout's cells) of the descendant of `layout`
/// whose identity is `id`, offset by its ancestors' placements.
#[must_use]
pub fn find_child(layout: &LayoutNode, id: &LayoutId) -> Option<(u64, u64, u64, u64)> {
    if &layout.id == id {
        return Some((0, 0, layout.size.width, layout.size.height));
    }
    layout.children.iter().find_map(|child| {
        find_child(&child.node, id).map(|(x, y, width, height)| {
            (
                x.saturating_add(child.x),
                y.saturating_add(child.y),
                width,
                height,
            )
        })
    })
}

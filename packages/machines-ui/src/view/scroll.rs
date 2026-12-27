//! Something that scrolls, with a scrollbar beside it where it has to.
use std::cell::{Cell, RefCell};

use bmux_tui::{
    component::{
        ChildLayout, Component, ComponentRevision, Constraints, Element, EventCx, LayoutCx,
        LayoutId, LayoutNode, LogicalRect, LogicalSize,
    },
    event::{Event, EventOutcome, MouseEventKind},
    paint::PaintCx,
};
use bmux_tui_components::{
    scroll_view::{
        ScrollAnchor, ScrollExtent, ScrollView, ScrollViewComponent, ScrollViewOutcome,
        ScrollViewState, TrackScrollbar,
    },
    scrollbar::ScrollbarStyles,
};

/// Rows that the wheel moves.
const WHEEL: i64 = 3;

/// Where the reader is, to stay there when something is added or the width changes.
#[derive(Debug)]
pub struct Place {
    offset: u64,
    anchor: ScrollAnchor,
}

/// How something long stays at what is being read.
pub struct Reading<'a> {
    pub place: &'a RefCell<Option<Place>>,
    /// What the place can be bound to, in order.
    pub parts: &'a [LayoutId],
}

/// A viewport as high as its content where there is room, and otherwise as high as it can be.
pub struct ScrollArea<'a> {
    id: LayoutId,
    child: Element<'a>,
    state: &'a Cell<ScrollViewState>,
    styles: ScrollbarStyles,
    reveal: Option<LayoutId>,
    reading: Option<Reading<'a>>,
    rest: Option<Rest<'a>>,
}

/// Tells in a line below the viewport how much more there is.
struct Rest<'a> {
    extent: &'a Cell<ScrollExtent>,
    /// The line for so many rows.
    line: Box<dyn Fn(u64) -> Element<'a> + 'a>,
}

impl<'a> ScrollArea<'a> {
    pub fn new(
        id: &'static str,
        state: &'a Cell<ScrollViewState>,
        styles: ScrollbarStyles,
        child: Element<'a>,
    ) -> Self {
        Self {
            id: LayoutId::new(id),
            child,
            state,
            styles,
            reveal: None,
            reading: None,
            rest: None,
        }
    }

    /// Keep this part visible.
    pub fn reveal(mut self, id: Option<LayoutId>) -> Self {
        self.reveal = id;
        self
    }

    /// Follow the end, or stay at what is being read.
    pub const fn reading(mut self, reading: Reading<'a>) -> Self {
        self.reading = Some(reading);
        self
    }

    /// Where not all of it fits, end with a line that tells how many rows are below. How much there
    /// is and is shown stays in `extent`.
    pub fn rest(
        mut self,
        extent: &'a Cell<ScrollExtent>,
        line: impl Fn(u64) -> Element<'a> + 'a,
    ) -> Self {
        self.rest = Some(Rest {
            extent,
            line: Box::new(line),
        });
        self
    }

    /// The line below this viewport.
    fn rest_line(&self, extent: ScrollExtent) -> Option<Element<'a>> {
        let last = extent.max_offset();
        let rows = last - self.state.get().vertical_offset().min(last);
        self.rest.as_ref().map(|rest| (rest.line)(rows))
    }

    fn view(&self) -> ScrollViewComponent<'_> {
        let view = ScrollViewComponent::new(
            format!("{}.viewport", self.id.as_str()),
            LogicalSize::new(0, 0),
            self.state.get(),
            Borrowed(&self.child),
        )
        .fill()
        .retain_state(self.state);
        match &self.reveal {
            Some(id) => view.reveal(id.clone()),
            None => view,
        }
    }

    /// Go back to what was read when what is before it changed.
    fn stay(&self, viewport: &LayoutNode) {
        let Some(reading) = &self.reading else {
            return;
        };
        let mut state = self.state.get();
        if let Some(place) = &*reading.place.borrow()
            && !state.follows_bottom()
            && state.vertical_offset() == place.offset
        {
            ScrollView::new().restore_anchor(viewport, &mut state, &place.anchor);
            self.state.set(state);
        }
    }

    /// Remember what is read now. At the end that is whatever comes next.
    fn remember(&self, viewport: &LayoutNode) {
        let Some(reading) = &self.reading else {
            return;
        };
        let mut state = self.state.get();
        let offset = state.vertical_offset();
        if offset >= ScrollExtent::of(viewport).max_offset() {
            state.set_follow_bottom(true);
            self.state.set(state);
        }
        let first = reading.parts.iter().find(|id| {
            viewport
                .find_logical_rect(id)
                .is_some_and(|rect| rect.y + rect.height > offset)
        });
        *reading.place.borrow_mut() = first
            .and_then(|id| ScrollView::capture_anchor(viewport, &state, id))
            .map(|anchor| Place { offset, anchor });
    }
}

impl Component for ScrollArea<'_> {
    fn revision(&self) -> ComponentRevision {
        ComponentRevision::default()
    }

    fn layout(&self, constraints: Constraints, cx: &mut LayoutCx) -> LayoutNode {
        let width = constraints.max_width();
        // The last column is the scrollbar's, whether there is one or not, so that text does not
        // wrap differently when it gets long.
        let inner = width.saturating_sub(1);
        let mut viewport = self.view().layout(
            Constraints::new(inner, inner, 0, constraints.max_height()),
            cx,
        );
        if self.rest.is_some()
            && let Some(rows) = constraints.max_height().filter(|rows| *rows > 1)
            && ScrollExtent::of(&viewport).content > rows
        {
            let above = Constraints::new(inner, inner, rows - 1, Some(rows - 1));
            viewport = self.view().layout(above, cx);
            viewport.size.height = rows - 1;
            let line = self.rest_line(ScrollExtent::of(&viewport));
            let line = line.map(|line| {
                let line = line.layout(Constraints::new(inner, inner, 1, Some(1)), cx);
                ChildLayout::new(0, rows - 1, line)
            });
            return LayoutNode::with_children(
                self.id.clone(),
                LogicalSize::new(width, rows),
                std::iter::once(ChildLayout::new(0, 0, viewport))
                    .chain(line)
                    .collect(),
            );
        }
        let height = constraints
            .constrain(LogicalSize::new(width, ScrollExtent::of(&viewport).content))
            .height;
        viewport.size.height = height;
        LayoutNode::with_children(
            self.id.clone(),
            LogicalSize::new(width, height),
            vec![ChildLayout::new(0, 0, viewport)],
        )
    }

    fn paint(&self, layout: &LayoutNode, cx: &mut PaintCx<'_, '_>) {
        let Some(viewport) = layout.children.first() else {
            return;
        };
        self.stay(&viewport.node);
        cx.paint_retained(&self.view(), viewport);
        self.remember(&viewport.node);
        let extent = ScrollExtent::of(&viewport.node);
        if let Some(rest) = &self.rest {
            rest.extent.set(extent);
        }
        if let (Some(line), Some(placed)) = (self.rest_line(extent), layout.children.get(1)) {
            cx.paint_retained(&Borrowed(&line), placed);
        }
        let area = cx.area();
        if let Some(x) = area.width.checked_sub(1) {
            let height = u16::try_from(extent.viewport).unwrap_or(u16::MAX);
            let track = bmux_tui::geometry::Rect::new(x, 0, 1, area.height.min(height));
            TrackScrollbar::new()
                .styles(self.styles)
                .paint(track, extent, &self.state.get(), cx);
        }
    }

    fn event(&self, event: &Event, layout: &LayoutNode, cx: &mut EventCx<'_>) -> EventOutcome {
        let Some(viewport) = layout.children.first() else {
            return EventOutcome::Ignored;
        };
        let inner = cx.with_child(viewport, |cx| self.view().event(event, &viewport.node, cx));
        if inner.is_handled() {
            return inner;
        }
        let extent = ScrollExtent::of(&viewport.node);
        let mut state = self.state.get();
        let size = layout.size;
        let track = cx.visible_rect(LogicalRect::new(
            size.width.saturating_sub(1),
            0,
            1.min(size.width),
            extent.viewport,
        ));
        let bar = TrackScrollbar::new().handle_event(track, extent, &mut state, event);
        let wheel = match event {
            Event::Mouse(mouse)
                if cx
                    .visible_rect(LogicalRect::new(0, 0, size.width, size.height))
                    .contains(mouse.position) =>
            {
                match mouse.kind {
                    MouseEventKind::ScrollUp => extent.scroll_by(&mut state, -WHEEL),
                    MouseEventKind::ScrollDown => extent.scroll_by(&mut state, WHEEL),
                    _ => ScrollViewOutcome::Ignored,
                }
            }
            _ => ScrollViewOutcome::Ignored,
        };
        self.state.set(state);
        if (bar, wheel) == (ScrollViewOutcome::Ignored, ScrollViewOutcome::Ignored) {
            EventOutcome::Ignored
        } else {
            EventOutcome::Redraw
        }
    }
}

/// An element that somebody else has.
struct Borrowed<'a, 'b>(&'b Element<'a>);

impl Component for Borrowed<'_, '_> {
    fn revision(&self) -> ComponentRevision {
        self.0.revision()
    }

    fn layout(&self, constraints: Constraints, cx: &mut LayoutCx) -> LayoutNode {
        self.0.layout(constraints, cx)
    }

    fn paint(&self, layout: &LayoutNode, cx: &mut PaintCx<'_, '_>) {
        self.0.paint(layout, cx);
    }

    fn event(&self, event: &Event, layout: &LayoutNode, cx: &mut EventCx<'_>) -> EventOutcome {
        self.0.event(event, layout, cx)
    }
}

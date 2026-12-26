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
        let area = cx.area();
        if let Some(x) = area.width.checked_sub(1) {
            let track = bmux_tui::geometry::Rect::new(x, 0, 1, area.height);
            TrackScrollbar::new().styles(self.styles).paint(
                track,
                ScrollExtent::of(&viewport.node),
                &self.state.get(),
                cx,
            );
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
            size.height,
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

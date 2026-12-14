//! Leaf components the tree places for the UI: the plane's slot and revealing lists.

use bmux_tui::component::{
    Component, ComponentRevision, Constraints, EventCx, LayoutCx, LayoutId, LayoutNode, LogicalSize,
};
use bmux_tui::event::{Event, EventOutcome};
use bmux_tui::paint::PaintCx;
use bmux_tui_components::selectable_list::SelectableListComponent;

/// A place in the tree that takes every cell it is given and paints nothing; the UI paints
/// into the rectangle the layout resolved for it.
#[derive(Debug, Clone, Copy)]
pub struct Slot(pub &'static str);

impl Component for Slot {
    fn layout(&self, constraints: Constraints, _cx: &mut LayoutCx) -> LayoutNode {
        LayoutNode::leaf(
            LayoutId::new(self.0),
            LogicalSize::new(
                constraints.max_width(),
                constraints.max_height().unwrap_or(0),
            ),
        )
    }

    fn paint(&self, _layout: &LayoutNode, _cx: &mut PaintCx<'_, '_>) {}
}

/// A list that scrolls its focused row into the measured viewport before painting, when the
/// selection moved since the last frame. Otherwise the list keeps its own scroll position.
pub struct Revealed<'a, 'state>(pub SelectableListComponent<'a, 'state>, pub bool);

impl Component for Revealed<'_, '_> {
    fn layout(&self, constraints: Constraints, cx: &mut LayoutCx) -> LayoutNode {
        self.0.layout(constraints, cx)
    }

    fn paint(&self, layout: &LayoutNode, cx: &mut PaintCx<'_, '_>) {
        if self.1 {
            self.0.reveal_focus(layout);
        }
        self.0.paint(layout, cx);
    }

    fn event(&self, event: &Event, layout: &LayoutNode, cx: &mut EventCx<'_>) -> EventOutcome {
        self.0.event(event, layout, cx)
    }

    fn revision(&self) -> ComponentRevision {
        self.0.revision()
    }
}

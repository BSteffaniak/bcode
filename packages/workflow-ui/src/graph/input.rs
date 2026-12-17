//! Pointer and camera input on a plane, over the geometry it last drew.

use std::time::Instant;

use bcode_workflow_models::StepKey;
use bmux_tui::event::MouseEvent;
use bmux_tui_components::plane::{
    EditOutcome, EditResponse, ItemId, PlaneEditor, PlaneInputContext, PlaneOutcome,
};

use super::{GraphView, Selection};

/// What a pointer event on a plane meant to the application.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlaneEvent {
    /// Not for the plane.
    Ignored,
    /// Consumed; redraw (camera, hover or a gesture in progress).
    Redraw,
    /// Consumed; nothing visible changed.
    Handled,
    /// The selection changed to this.
    Selected(Selection),
    /// The selection was opened (a click on the selected item).
    Activated(Selection),
    /// A click on empty plane cleared the selection.
    Cleared,
    /// The editor dropped a node with its top-left corner at world `(x, y)`; it is pinned.
    Moved {
        /// The node.
        key: StepKey,
        /// World x.
        x: i64,
        /// World y.
        y: i64,
    },
    /// The editor connected two nodes: `to` should need `from`.
    Connected {
        /// Upstream.
        from: StepKey,
        /// Downstream.
        to: StepKey,
    },
}

impl PlaneEvent {
    /// Whether the plane consumed the event.
    #[must_use]
    pub const fn consumed(&self) -> bool {
        !matches!(self, Self::Ignored)
    }
}

impl GraphView {
    fn node_key(&self, item: ItemId) -> Option<StepKey> {
        match self.selection_of(item)? {
            Selection::Node(key) => Some(key),
            Selection::Cluster(_) => None,
        }
    }

    fn controller_outcome(&mut self, outcome: &PlaneOutcome, now: Instant) -> PlaneEvent {
        match *outcome {
            PlaneOutcome::Ignored => PlaneEvent::Ignored,
            PlaneOutcome::Handled | PlaneOutcome::Pressed { .. } => PlaneEvent::Handled,
            PlaneOutcome::Click { item, .. } => {
                self.select_item(item, now);
                self.selection()
                    .cloned()
                    .map_or(PlaneEvent::Redraw, PlaneEvent::Selected)
            }
            PlaneOutcome::Activate(item) => self
                .selection_of(item)
                .map_or(PlaneEvent::Redraw, PlaneEvent::Activated),
            PlaneOutcome::EmptyClick => {
                self.select(None);
                PlaneEvent::Cleared
            }
            PlaneOutcome::Redraw
            | PlaneOutcome::CameraMoved
            | PlaneOutcome::Hover(_)
            | PlaneOutcome::BoxSelecting { .. }
            | PlaneOutcome::BoxSelect { .. }
            | PlaneOutcome::ContextAt { .. }
            | PlaneOutcome::OverviewJump
            | PlaneOutcome::DragEnded => PlaneEvent::Redraw,
        }
    }

    /// Handle a pointer event at `now`, through `editor` first when editing.
    pub fn handle_mouse(
        &mut self,
        mouse: &MouseEvent,
        editor: Option<&mut PlaneEditor>,
        now: Instant,
    ) -> PlaneEvent {
        let selected = self.selected_item();
        let context = PlaneInputContext::new(&self.drawn)
            .overview(self.overview.as_ref())
            .selected(selected)
            .expanded(&self.expanded);
        let response = match editor {
            Some(editor) => {
                editor.handle_mouse(mouse, &mut self.state, &mut self.controller, &context, now)
            }
            None => EditResponse::Plane(self.controller.handle_mouse(
                mouse,
                &mut self.state,
                &context,
                now,
            )),
        };
        match response {
            EditResponse::Plane(response) => self.controller_outcome(&response.outcome, now),
            EditResponse::Edit(EditOutcome::Moved { item, x, y }) => {
                self.node_key(item).map_or(PlaneEvent::Redraw, |key| {
                    self.pin(key.clone(), x.round(), y.round(), now);
                    // World positions of a terminal plane are far inside i64.
                    #[allow(clippy::cast_possible_truncation)]
                    let (x, y) = (x.round() as i64, y.round() as i64);
                    PlaneEvent::Moved { key, x, y }
                })
            }
            EditResponse::Edit(EditOutcome::Connected { from, to }) => {
                match (self.node_key(from), self.node_key(to)) {
                    (Some(from), Some(to)) => PlaneEvent::Connected { from, to },
                    _ => PlaneEvent::Redraw,
                }
            }
            EditResponse::Edit(
                EditOutcome::Moving { .. }
                | EditOutcome::Connecting { .. }
                | EditOutcome::Resizing { .. }
                | EditOutcome::Resized { .. }
                | EditOutcome::Cancelled,
            ) => PlaneEvent::Redraw,
        }
    }

    /// Zoom in (or out) around the selection.
    pub fn zoom(&mut self, zoom_in: bool, now: Instant) {
        let selected = self.selected_item();
        if zoom_in {
            let _ = self
                .controller
                .zoom_in(&mut self.state, &self.drawn, selected, now);
        } else {
            let _ = self
                .controller
                .zoom_out(&mut self.state, &self.drawn, selected, now);
        }
    }

    /// Fit the whole graph.
    pub fn fit(&mut self, now: Instant) {
        let _ = self.controller.fit(&mut self.state, &self.drawn, now);
    }

    /// Center the selection at reading zoom (again for detail zoom).
    pub fn focus(&mut self, now: Instant) {
        let selected = self.selected_item();
        let _ = self
            .controller
            .focus(&mut self.state, &self.drawn, selected, [], now);
    }
}

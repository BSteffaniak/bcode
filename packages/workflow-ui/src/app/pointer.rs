//! Pointer input, routed through the geometry the last paint retained: the plane first (over
//! its drawn index), then the component tree (lists, tabs, dividers and text fields over the
//! retained layout).

use std::time::Instant;

use bmux_tui::component::EventCx;
use bmux_tui::event::{Event, MouseButton, MouseEvent, MouseEventKind};

use super::{Response, WorkflowUi};
use crate::graph::PlaneEvent;
use crate::state::{Area, Pane};
use crate::view::{self, Frame};

/// The selections the tree's components may change, to compare before and after an event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Selections {
    area: Option<usize>,
    page: Option<usize>,
    tab: Option<usize>,
    list: Option<usize>,
    row: Option<usize>,
}

impl WorkflowUi {
    fn selections(&self) -> Selections {
        let list = match self.area {
            Area::Discover => self.catalog.cursor.selected(),
            Area::Runs => self.runs.cursor.selected(),
            Area::Author => self.author.cursor.selected(),
        };
        Selections {
            area: self.area_tabs.borrow().selected(),
            page: self.page_tabs.borrow().selected(),
            tab: self.inspector.tab_bar.borrow().selected(),
            list,
            row: self.inspector.cursor.selected(),
        }
    }

    fn plane_gesture(&self) -> bool {
        self.graph()
            .is_some_and(|graph| graph.controller.is_pressed())
            || (self.area == Area::Author && self.author.editor.is_editing())
    }

    pub(super) fn mouse(&mut self, mouse: MouseEvent, event: &Event, now: Instant) -> Response {
        let pressed = matches!(mouse.kind, MouseEventKind::Down(MouseButton::Left));
        if self.leaving.is_some() {
            // The question has the pointer too: a press keeps the changes, as any other key.
            if pressed {
                self.leaving = None;
                return Response::REDRAW;
            }
            return Response::HANDLED;
        }
        // While a pane's title or a divider is dragged, the panel layout has the pointer.
        let gesture = {
            let layout = self.panels.layout.borrow();
            layout.dragging().is_some() || layout.divider_dragging().is_some()
        };
        let over_plane = !gesture
            && self
                .retained
                .plane
                .is_some_and(|rect| rect.contains(mouse.position));
        // A press on the plane may never reach the panel layout (the plane takes it first).
        if pressed && over_plane {
            self.focus = Pane::Plane;
        }
        if over_plane || self.plane_gesture() {
            let response = self.plane_mouse(&mouse, now);
            if response.handled {
                return response;
            }
        }
        if pressed
            && let Some(index) = self
                .retained
                .fields
                .iter()
                .position(|rect| rect.contains(mouse.position))
            && let Some(modal) = self.modal.as_mut()
        {
            modal.form_mut().state.set_focused(Some(index));
        }
        self.tree_event(event, now)
    }

    fn plane_mouse(&mut self, mouse: &MouseEvent, now: Instant) -> Response {
        let outcome = match self.area {
            Area::Discover => self.catalog.preview.handle_mouse(mouse, None, now),
            Area::Runs => match self.runs.open.as_mut() {
                Some(open) => open.graph.handle_mouse(mouse, None, now),
                None => PlaneEvent::Ignored,
            },
            Area::Author => {
                let author = &mut self.author;
                let editor = (!author.read_only).then_some(&mut author.editor);
                author.graph.handle_mouse(mouse, editor, now)
            }
        };
        match outcome {
            PlaneEvent::Ignored => Response::IGNORED,
            PlaneEvent::Handled => Response::HANDLED,
            PlaneEvent::Redraw => Response::REDRAW,
            PlaneEvent::Selected(_) | PlaneEvent::Cleared => {
                self.focus = Pane::Plane;
                self.plane_selection_changed();
                Response::REDRAW
            }
            PlaneEvent::Activated(selection) => {
                if let crate::graph::Selection::Cluster(key) = &selection
                    && let Some(graph) = self.graph_mut()
                {
                    graph.toggle_fold(key, now);
                } else {
                    self.focus = Pane::Inspector;
                }
                self.plane_selection_changed();
                Response::REDRAW
            }
            PlaneEvent::Moved { key, .. } => {
                if self.area == Area::Author {
                    self.author.edited();
                }
                self.say(format!("Pinned {key}"), false);
                Response::REDRAW
            }
            PlaneEvent::Connected { from, to } => {
                self.connect_steps(&from, &to, now);
                Response::REDRAW
            }
        }
    }

    fn tree_event(&mut self, event: &Event, now: Instant) -> Response {
        let Some(layout) = self.retained.layout.take() else {
            return Response::IGNORED;
        };
        let before = self.selections();
        self.sync_panels();
        let size = self.retained.size;
        let outcome = {
            let frame = Frame::new(self, size.width, size.height);
            let root = view::tree(self, &frame);
            root.event(event, &layout, &mut EventCx::new(&layout))
        };
        self.retained.layout = Some(layout);
        let panels_changed = self.panel_events();
        let after = self.selections();
        if after.area != before.area
            && let Some(area) = after.area.and_then(|i| Area::ALL.get(i))
        {
            self.set_area(*area, now);
        }
        if after.page != before.page
            && let Some(pane) = after.page.and_then(|i| Pane::ALL.get(i))
        {
            self.focus = *pane;
        }
        if after.tab != before.tab
            && let Some(tab) = after.tab
        {
            self.inspector.tabs[self.area.index()] = tab;
            self.inspector.cursor.select(Some(0), 1);
        }
        if after.list != before.list {
            self.list_selection_changed(now);
        }
        // A press on the row that was already selected runs its action; the first press on a
        // row only selects it.
        if let Event::Mouse(mouse) = event
            && mouse.kind == MouseEventKind::Down(MouseButton::Left)
            && self.modal.is_none()
            && self
                .retained
                .rows
                .is_some_and(|rows| rows.contains(mouse.position))
            && after.row.is_some()
            && after.row == before.row
        {
            self.activate_row(now);
        }
        let changed = after != before || panels_changed;
        Response {
            handled: changed || outcome.is_handled(),
            redraw: changed || outcome == bmux_tui::event::EventOutcome::Redraw,
            exit: false,
        }
    }
}

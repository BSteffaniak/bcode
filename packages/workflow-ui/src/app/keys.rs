//! Keyboard input: the question about unsaved changes and text entry first, then panel
//! commands, then the focused pane's scope, the area's and global.

use std::time::Instant;

use bmux_keyboard::KeyStroke;
use bmux_tui_components::plane::Heading;
use bmux_tui_components::text_input::{TextInputControl, TextInputOutcome};

use super::{Response, WorkflowUi};
use crate::form::FormModel;
use crate::graph::Selection;
use crate::inspector;
use crate::keymap::{Action, Resolution, Scope};
use crate::state::{Area, Leaving, Pane};

impl WorkflowUi {
    const fn scopes(&self) -> [Scope; 3] {
        let pane = match self.focus {
            Pane::List => Scope::List,
            Pane::Plane => Scope::Plane,
            Pane::Inspector => Scope::Inspector,
        };
        let area = match self.area {
            Area::Discover => Scope::Discover,
            Area::Runs => Scope::Run,
            Area::Author => Scope::Author,
        };
        [pane, area, Scope::Global]
    }

    pub(super) fn key(&mut self, stroke: KeyStroke, now: Instant) -> Response {
        if self.leaving.is_some() {
            return self.leave_key(stroke, now);
        }
        if self.modal.is_some() {
            return self.form_key(stroke, now);
        }
        if self.catalog.searching {
            return self.search_key(stroke, now);
        }
        if self.pending.is_empty()
            && let Some(response) = self.panel_key(stroke)
        {
            return response;
        }
        self.pending.push(stroke);
        match self.keymap.resolve(&self.scopes(), &self.pending) {
            Resolution::Pending => Response::HANDLED,
            Resolution::Unmatched => {
                self.pending.clear();
                Response::IGNORED
            }
            Resolution::Action(action) => {
                self.pending.clear();
                self.act(action, now)
            }
        }
    }

    /// Leave the UI, or ask first when changes would be lost.
    fn quit(&mut self) -> Response {
        if self.author.dirty {
            self.leaving = Some(Leaving::Quit);
        }
        Response {
            exit: !self.author.dirty,
            ..Response::REDRAW
        }
    }

    /// Answer the question about unsaved changes: only the discard key loses them.
    fn leave_key(&mut self, stroke: KeyStroke, now: Instant) -> Response {
        let discard = matches!(
            self.keymap.resolve(&[Scope::Leave], &[stroke]),
            Resolution::Action(Action::Discard)
        );
        match self.leaving.take() {
            Some(Leaving::Quit) if discard => {
                return Response {
                    exit: true,
                    ..Response::REDRAW
                };
            }
            Some(Leaving::Open(document)) if discard => self.open_document(*document, now),
            _ => {}
        }
        Response::REDRAW
    }

    pub(super) fn paste(&mut self, text: &str, now: Instant) -> Response {
        if self.leaving.is_some() {
            return Response::HANDLED;
        }
        let policy = FormModel::policy();
        let control = TextInputControl::new(&policy);
        if let Some(field) = self.modal.as_ref().and_then(|m| m.form().focused()) {
            control.handle_paste(&mut field.input.borrow_mut(), text);
            return Response::REDRAW;
        }
        if self.catalog.searching {
            control.handle_paste(&mut self.catalog.search.borrow_mut(), text);
            self.search_changed(now);
            return Response::REDRAW;
        }
        Response::IGNORED
    }

    fn form_key(&mut self, stroke: KeyStroke, now: Instant) -> Response {
        let Some(modal) = self.modal.as_mut() else {
            return Response::IGNORED;
        };
        match self.keymap.resolve(&[Scope::Form], &[stroke]) {
            Resolution::Action(Action::Submit) => {
                self.submit_form(now);
                Response::REDRAW
            }
            Resolution::Action(Action::Cancel) => {
                self.modal = None;
                Response::REDRAW
            }
            Resolution::Action(Action::NextField) => {
                modal.form_mut().move_focus(true);
                Response::REDRAW
            }
            Resolution::Action(Action::PreviousField) => {
                modal.form_mut().move_focus(false);
                Response::REDRAW
            }
            _ => {
                let policy = FormModel::policy();
                let Some(field) = modal.form().focused() else {
                    return Response::IGNORED;
                };
                let outcome = TextInputControl::new(&policy)
                    .handle_key(&mut field.input.borrow_mut(), stroke);
                match outcome {
                    TextInputOutcome::Ignored => Response::HANDLED,
                    _ => Response::REDRAW,
                }
            }
        }
    }

    fn search_key(&mut self, stroke: KeyStroke, now: Instant) -> Response {
        match self.keymap.resolve(&[Scope::Form], &[stroke]) {
            Resolution::Action(Action::Submit) => self.catalog.searching = false,
            Resolution::Action(Action::Cancel) => {
                self.catalog.searching = false;
                self.catalog.search.borrow_mut().buffer_mut().clear();
                self.search_changed(now);
            }
            _ => {
                let policy = FormModel::policy();
                let outcome = TextInputControl::new(&policy)
                    .handle_key(&mut self.catalog.search.borrow_mut(), stroke);
                if outcome == TextInputOutcome::Edited {
                    self.search_changed(now);
                }
            }
        }
        Response::REDRAW
    }

    fn search_changed(&mut self, now: Instant) {
        let len = self.catalog.visible().len();
        self.catalog.cursor.select(Some(0), len);
        self.sync_preview(now);
    }

    fn list_len(&self) -> usize {
        match self.area {
            Area::Discover => self.catalog.visible().len(),
            Area::Runs => self.runs.runs().len(),
            Area::Author => self.author.step_keys().len(),
        }
    }

    fn move_list(&mut self, to: ListMove, now: Instant) {
        let len = self.list_len();
        let cursor = match self.area {
            Area::Discover => &self.catalog.cursor,
            Area::Runs => &self.runs.cursor,
            Area::Author => &self.author.cursor,
        };
        match to {
            ListMove::By(delta) => cursor.step(delta, len),
            ListMove::Top => cursor.select(Some(0), len),
            ListMove::Bottom => cursor.select(Some(len.saturating_sub(1)), len),
        }
        self.list_selection_changed(now);
    }

    /// React to a new list selection: preview it, open the run, or select the step.
    pub(crate) fn list_selection_changed(&mut self, now: Instant) {
        self.inspector.cursor.select(Some(0), 1);
        match self.area {
            Area::Discover => self.sync_preview(now),
            Area::Runs => {
                if let Some(run) = self.runs.selected().map(|r| r.run_id.clone()) {
                    self.open_run(run);
                }
            }
            Area::Author => {
                let keys = self.author.step_keys();
                if let Some(key) = self.author.cursor.selected().and_then(|i| keys.get(i)) {
                    let selection = Selection::Node(bcode_workflow_models::StepKey::new(key));
                    self.author.graph.select(Some(selection));
                    if let Some(item) = self.author.graph.selected_item() {
                        self.author.graph.select_item(item, now);
                    }
                }
            }
        }
    }

    /// React to a new plane selection: show it in the inspector and, in the editor, the list.
    pub(crate) fn plane_selection_changed(&self) {
        self.inspector.cursor.select(Some(0), 1);
        if self.area == Area::Author
            && let Some(key) = self.author.selected_step()
        {
            let keys = self.author.step_keys();
            let index = keys.iter().position(|k| *k == key);
            self.author.cursor.select(index, keys.len());
        }
    }

    /// Focus the next (or previous) open pane.
    fn cycle_focus(&mut self, forward: bool) {
        let count = Pane::ALL.len();
        let mut index = Pane::ALL.iter().position(|p| *p == self.focus).unwrap_or(0);
        for _ in 0..count {
            index = (if forward {
                index + 1
            } else {
                index + count - 1
            }) % count;
            if self.panels.is_open(Pane::ALL[index]) {
                break;
            }
        }
        self.focus = Pane::ALL[index];
    }

    fn cycle_area(&mut self, forward: bool, now: Instant) {
        let index = self.area.index();
        let next = (if forward { index + 1 } else { index + 2 }) % Area::ALL.len();
        self.set_area(Area::ALL[next], now);
    }

    fn cycle_tab(&mut self, forward: bool) {
        let count = inspector::tabs(self.area).len();
        let tab = &mut self.inspector.tabs[self.area.index()];
        *tab = if forward {
            (*tab + 1) % count
        } else {
            (*tab + count - 1) % count
        };
        self.inspector.cursor.select(Some(0), 1);
    }

    fn plane_key(&mut self, action: Action, now: Instant) -> Response {
        let Some(graph) = self.graph_mut() else {
            return Response::IGNORED;
        };
        let heading = match action {
            Action::SelectLeft => Some(Heading::Left),
            Action::SelectRight => Some(Heading::Right),
            Action::SelectUp => Some(Heading::Up),
            Action::SelectDown => Some(Heading::Down),
            _ => None,
        };
        if let Some(heading) = heading {
            if graph.move_selection(heading, now) {
                self.plane_selection_changed();
            }
            return Response::REDRAW;
        }
        match action {
            Action::ZoomIn => graph.zoom(true, now),
            Action::ZoomOut => graph.zoom(false, now),
            Action::Overview => graph.fit(now),
            Action::FocusNode => graph.focus(now),
            Action::Lineage => graph.trace = !graph.trace,
            Action::Fold => {
                if let Some(target) = graph.fold_target() {
                    graph.toggle_fold(&target, now);
                    self.plane_selection_changed();
                }
            }
            Action::Inspect => self.focus = Pane::Inspector,
            _ => return Response::IGNORED,
        }
        Response::REDRAW
    }

    fn act(&mut self, action: Action, now: Instant) -> Response {
        match action {
            Action::Quit => return self.quit(),
            Action::Back => {
                if self.focus == Pane::List {
                    if self.catalog.query().is_empty() {
                        return Response::IGNORED;
                    }
                    self.catalog.search.borrow_mut().buffer_mut().clear();
                    self.search_changed(now);
                } else {
                    self.focus = Pane::List;
                }
            }
            Action::NextArea => self.cycle_area(true, now),
            Action::PreviousArea => self.cycle_area(false, now),
            Action::Discover => self.set_area(Area::Discover, now),
            Action::Runs => self.set_area(Area::Runs, now),
            Action::Author => self.set_area(Area::Author, now),
            Action::NextPane => self.cycle_focus(true),
            Action::PreviousPane => self.cycle_focus(false),
            Action::Copy => self.copy_selection(),
            Action::Up => self.move_list(ListMove::By(-1), now),
            Action::Down => self.move_list(ListMove::By(1), now),
            Action::Top => self.move_list(ListMove::Top, now),
            Action::Bottom => self.move_list(ListMove::Bottom, now),
            Action::Open => self.focus = Pane::Plane,
            Action::Search => {
                if self.area != Area::Discover {
                    return Response::IGNORED;
                }
                self.catalog.searching = true;
            }
            Action::FilterReadiness => {
                self.catalog.readiness = self.catalog.readiness.next();
                self.search_changed(now);
            }
            Action::FilterSource => {
                self.catalog.cycle_source();
                self.sync_preview(now);
            }
            Action::SelectLeft
            | Action::SelectRight
            | Action::SelectUp
            | Action::SelectDown
            | Action::ZoomIn
            | Action::ZoomOut
            | Action::Overview
            | Action::FocusNode
            | Action::Fold
            | Action::Inspect
            | Action::Lineage => return self.plane_key(action, now),
            Action::TabNext => self.cycle_tab(true),
            Action::TabPrevious => self.cycle_tab(false),
            Action::RowUp | Action::RowDown => {
                let len = self.inspector_rows().len();
                let delta = if action == Action::RowUp { -1 } else { 1 };
                self.inspector.cursor.step(delta, len);
            }
            Action::Activate => self.activate_row(now),
            Action::Launch => self.open_launch(),
            Action::Edit => self.edit_selected_entry(now),
            Action::Approve
            | Action::ApproveRemember
            | Action::OpenInbox
            | Action::Deny
            | Action::ProvideInput
            | Action::AbortTask
            | Action::AbortRun
            | Action::Retry
            | Action::Detach
            | Action::OpenSession => self.run_key(action),
            Action::AddStep => self.add_step(now),
            Action::RemoveStep => {
                if let Some(key) = self.author.selected_step() {
                    self.remove_step(&key, now);
                }
            }
            Action::EditStep => {
                if let Some(key) = self.author.selected_step() {
                    self.open_step_form(&key);
                }
            }
            Action::Unpin => {
                if let Some(selection) = self.author.graph.selection().cloned() {
                    self.author.graph.unpin(selection.key(), now);
                }
            }
            Action::Save => self.save(),
            Action::Submit
            | Action::Cancel
            | Action::NextField
            | Action::PreviousField
            | Action::Discard => {
                return Response::IGNORED;
            }
        }
        Response::REDRAW
    }
}

#[derive(Debug, Clone, Copy)]
enum ListMove {
    By(isize),
    Top,
    Bottom,
}

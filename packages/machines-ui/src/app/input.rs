//! Keys and the pointer.
use std::time::Instant;

use bcode_machines_ui_models::Standing;
use bmux_keyboard::{KeyCode, KeyStroke, Modifiers};
use bmux_tui::{
    component::EventCx,
    event::{Event, EventOutcome, MouseButton, MouseEvent, MouseEventKind},
};
use bmux_tui_components::{
    panel_layout::PanelEvent,
    text_input::{TextInputControl, TextInputOutcome},
};

use super::{Focus, MachinesUi, Pane, Response, Tab};
use crate::{
    form::{Control, TEXT, text_state, typed},
    keymap::{Action, Resolution, Scope},
    modal::{Deed, Modal, Palette},
    rows::{Row, Target},
    view::{self, Arrangement, Click, Frame},
};

/// Rows that the page keys move.
const PAGE: isize = 10;

impl MachinesUi {
    /// Take one terminal event.
    pub fn handle_event(&mut self, event: &Event, now: Instant) -> Response {
        match event {
            Event::Key(stroke) => self.key(*stroke, now),
            Event::Mouse(mouse) => self.mouse(*mouse, event, now),
            Event::Paste(text) => self.paste(text),
            Event::Resize(_) => {
                self.reveal.set(true);
                Response::REDRAW
            }
            Event::Focus(_) | Event::Tick | Event::User(_) => Response::IGNORED,
        }
    }

    fn key(&mut self, stroke: KeyStroke, now: Instant) -> Response {
        if self.modal.is_some() {
            return self.modal_key(stroke, now);
        }
        match self.focus {
            Focus::Composer => return self.composer_key(stroke, now),
            Focus::Filter => return self.filter_key(stroke),
            Focus::List | Focus::Detail => {}
        }
        if self.pending.is_empty()
            && let Some(response) = self.option_key(stroke, now)
        {
            return response;
        }
        self.pending.push(stroke);
        let pane = match self.focus {
            Focus::Detail | Focus::Composer => Scope::Detail,
            Focus::List | Focus::Filter => Scope::List,
        };
        let scopes = [Scope::Answer, pane, Scope::Machine, Scope::Global];
        // Without a request the keys of answers are free for the others.
        let scopes = if self.ask().is_some() {
            &scopes[..]
        } else {
            &scopes[1..]
        };
        match self.keymap.resolve(scopes, &self.pending) {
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

    /// Digits choose an option of a question, and enter sends the marked ones.
    fn option_key(&mut self, stroke: KeyStroke, now: Instant) -> Option<Response> {
        if stroke.modifiers != Modifiers::NONE {
            return None;
        }
        let options = self
            .ask()
            .and_then(|ask| self.draft.question(ask))?
            .options
            .len();
        match stroke.key {
            KeyCode::Char(digit) => {
                let option = usize::try_from(digit.to_digit(10)?).ok()?.checked_sub(1)?;
                (option < options).then(|| {
                    self.choose(option, now);
                    Response::REDRAW
                })
            }
            KeyCode::Enter if !self.draft.marked.is_empty() => {
                self.choose_marked(now);
                Some(Response::REDRAW)
            }
            _ => None,
        }
    }

    fn form_action(&self, stroke: KeyStroke) -> Option<Action> {
        match self.keymap.resolve(&[Scope::Form], &[stroke]) {
            Resolution::Action(action) => Some(action),
            _ => None,
        }
    }

    fn composer_key(&mut self, stroke: KeyStroke, now: Instant) -> Response {
        match self.form_action(stroke) {
            Some(Action::Submit) => self.send(now),
            Some(Action::Cancel) => self.focus = Focus::Detail,
            Some(Action::NextField | Action::PreviousField) => self.focus = Focus::List,
            _ => {
                TextInputControl::new(&TEXT).handle_key(&mut self.composer.borrow_mut(), stroke);
            }
        }
        Response::REDRAW
    }

    fn filter_key(&mut self, stroke: KeyStroke) -> Response {
        match (self.form_action(stroke), stroke.key) {
            (Some(Action::Submit | Action::NextField), _) | (_, KeyCode::Down) => {
                self.focus = Focus::List;
            }
            (Some(Action::Cancel), _) => {
                self.filter = text_state("");
                self.focus = Focus::List;
                self.arrange();
            }
            _ => {
                let outcome =
                    TextInputControl::new(&TEXT).handle_key(&mut self.filter.borrow_mut(), stroke);
                if outcome == TextInputOutcome::Edited {
                    self.arrange();
                }
            }
        }
        Response::REDRAW
    }

    #[allow(clippy::too_many_lines)] // One arm for each kind of dialog.
    fn modal_key(&mut self, stroke: KeyStroke, now: Instant) -> Response {
        let action = self.form_action(stroke);
        if action == Some(Action::Cancel) {
            self.modal = None;
            return Response::REDRAW;
        }
        match &mut self.modal {
            Some(Modal::Palette(palette)) => {
                let selected = palette.list.get().selected().unwrap_or(0);
                let step = match (action, stroke.key) {
                    (Some(Action::Submit), _) => return self.run_offer(selected, now),
                    (Some(Action::NextField), _) | (_, KeyCode::Down) => 1,
                    (Some(Action::PreviousField), _) | (_, KeyCode::Up) => -1,
                    (_, KeyCode::PageDown) => PAGE,
                    (_, KeyCode::PageUp) => -PAGE,
                    _ => {
                        let outcome = TextInputControl::new(&TEXT)
                            .handle_key(&mut palette.query.borrow_mut(), stroke);
                        if outcome == TextInputOutcome::Edited {
                            palette.select(Some(0));
                            palette.reveal.set(true);
                        }
                        return Response::REDRAW;
                    }
                };
                self.step_palette(step);
            }
            Some(Modal::Help(scroll)) => {
                let mut state = scroll.get();
                let offset = state.vertical_offset();
                let offset = match (action, stroke.key) {
                    (Some(Action::Submit), _) | (_, KeyCode::Char('?' | 'q')) => {
                        self.modal = None;
                        return Response::REDRAW;
                    }
                    (_, KeyCode::Down | KeyCode::Char('j')) => offset + 1,
                    (_, KeyCode::Up | KeyCode::Char('k')) => offset.saturating_sub(1),
                    (_, KeyCode::PageDown | KeyCode::Space | KeyCode::Char(' ')) => offset + 10,
                    (_, KeyCode::PageUp) => offset.saturating_sub(10),
                    _ => return Response::HANDLED,
                };
                state.set_vertical_offset(offset);
                scroll.set(state);
            }
            Some(Modal::Confirm(confirm)) => match (action, stroke.key) {
                (Some(Action::Submit), _) => {
                    if confirm.agreed {
                        self.agree(now);
                    } else {
                        self.modal = None;
                    }
                }
                (Some(Action::NextField | Action::PreviousField), _)
                | (_, KeyCode::Left | KeyCode::Right) => confirm.agreed = !confirm.agreed,
                _ => return Response::HANDLED,
            },
            Some(Modal::Form(form, _)) => {
                let text = matches!(
                    form.focused().map(|field| &field.control),
                    Some(Control::Text { .. })
                );
                match (action, stroke.key) {
                    (Some(Action::Submit), _) => self.submit(now),
                    (Some(Action::NextField), _) => form.move_focus(true),
                    (Some(Action::PreviousField), _) => form.move_focus(false),
                    (_, KeyCode::Up | KeyCode::Down) if !text => {
                        let forward = stroke.key == KeyCode::Down;
                        match form.focused() {
                            Some(field) if matches!(field.control, Control::Many { .. }) => {
                                field.step(forward);
                            }
                            _ => form.move_focus(forward),
                        }
                    }
                    (_, KeyCode::Left | KeyCode::Right) if !text => {
                        if let Some(field) = form.focused() {
                            field.step(stroke.key == KeyCode::Right);
                        }
                    }
                    (_, KeyCode::Space | KeyCode::Char(' ')) if !text => {
                        if let Some(field) = form.focused() {
                            field.toggle();
                        }
                    }
                    _ => {
                        if let Some(field) = form.focused()
                            && let Control::Text { input, .. } = &field.control
                        {
                            let outcome = TextInputControl::new(&TEXT)
                                .handle_key(&mut input.borrow_mut(), stroke);
                            match outcome {
                                TextInputOutcome::EdgeUp => form.move_focus(false),
                                TextInputOutcome::EdgeDown => form.move_focus(true),
                                _ => {}
                            }
                        }
                    }
                }
            }
            None => {}
        }
        Response::REDRAW
    }

    fn step_palette(&self, step: isize) {
        if let Some(Modal::Palette(palette)) = &self.modal {
            let last = self.offers(palette).len().saturating_sub(1);
            let from = palette.list.get().selected().unwrap_or(0);
            palette.select(Some(from.saturating_add_signed(step).min(last)));
            palette.reveal.set(true);
        }
    }

    fn run_offer(&mut self, index: usize, now: Instant) -> Response {
        let Some(Modal::Palette(palette)) = &self.modal else {
            return Response::HANDLED;
        };
        let Some(offer) = self.offers(palette).into_iter().nth(index) else {
            return Response::HANDLED;
        };
        self.modal = None;
        match offer.deed {
            Deed::Usual(action) => self.act(action, now),
            Deed::Own(own) => self.act_own(own, now),
        }
    }

    fn paste(&mut self, text: &str) -> Response {
        let control = TextInputControl::new(&TEXT);
        let paste = |input: &std::cell::RefCell<_>| {
            control.handle_paste(&mut input.borrow_mut(), text);
        };
        match (&self.modal, self.focus) {
            (Some(Modal::Palette(palette)), _) => {
                paste(&palette.query);
                palette.select(Some(0));
            }
            (Some(Modal::Form(form, _)), _) => {
                if let Some(Control::Text { input, .. }) = form.focused().map(|one| &one.control) {
                    paste(input);
                }
            }
            (Some(_), _) => return Response::HANDLED,
            (None, Focus::Composer) => paste(&self.composer),
            (None, Focus::Filter) => {
                paste(&self.filter);
                self.arrange();
            }
            (None, _) => return Response::IGNORED,
        }
        Response::REDRAW
    }

    /// Everything that only changes what is shown.
    pub(super) fn navigate(&mut self, action: Action) {
        match action {
            Action::Up => self.move_selection(-1),
            Action::Down => self.move_selection(1),
            Action::PageUp => self.move_selection(-PAGE),
            Action::PageDown => self.move_selection(PAGE),
            Action::Top => self.select_row(0, true),
            Action::Bottom => self.select_row(self.rows.len().saturating_sub(1), false),
            Action::Details => self.focus = Focus::Detail,
            Action::List => self.focus = Focus::List,
            Action::NextPane => {
                self.focus = match self.pane() {
                    Pane::List => Focus::Detail,
                    Pane::Detail => Focus::List,
                };
            }
            Action::Mark => {
                self.toggle_mark();
                self.move_selection(1);
            }
            Action::MarkAll => self.mark_all(),
            Action::ScrollUp => self.scroll_by(-1),
            Action::ScrollDown => self.scroll_by(1),
            Action::ScrollPageUp => self.scroll_by(-PAGE),
            Action::ScrollPageDown => self.scroll_by(PAGE),
            Action::ScrollEnd => {
                let scroll = &self.scroll[self.tab.index()];
                let mut state = scroll.get();
                state.set_follow_bottom(true);
                scroll.set(state);
            }
            Action::NextTab => self.step_tab(1),
            Action::PreviousTab => self.step_tab(Tab::ALL.len() - 1),
            Action::Filter => self.focus = Focus::Filter,
            Action::Group => {
                self.grouping = self.grouping.next();
                self.reveal.set(true);
                self.arrange();
            }
            Action::NextWaiting => self.next_waiting(),
            Action::Back => self.back(),
            _ => {}
        }
    }

    /// Undo the last thing that narrows the view.
    fn back(&mut self) {
        if self.focus == Focus::Detail {
            self.focus = Focus::List;
        } else if !self.marked.is_empty() {
            self.marked.clear();
        } else {
            self.filter = text_state("");
            self.only = None;
            self.arrange();
        }
    }

    fn step_tab(&mut self, by: usize) {
        self.tab = Tab::ALL[(self.tab.index() + by) % Tab::ALL.len()];
    }

    fn scroll_by(&self, rows: isize) {
        let scroll = &self.scroll[self.tab.index()];
        let mut state = scroll.get();
        let offset = state.vertical_offset();
        let amount = u64::try_from(rows.unsigned_abs()).unwrap_or(u64::MAX);
        state.set_vertical_offset(if rows < 0 {
            offset.saturating_sub(amount)
        } else {
            offset.saturating_add(amount)
        });
        scroll.set(state);
    }

    fn toggle_mark(&mut self) {
        if let Some(key) = self.selected_machine().map(|machine| machine.key.clone())
            && !self.marked.remove(&key)
        {
            self.marked.insert(key);
        }
    }

    /// Mark every machine that is shown, or none when all are.
    fn mark_all(&mut self) {
        let shown: Vec<_> = self
            .rows
            .iter()
            .filter_map(|row| match row {
                Row::Machine { machine } => self.fleet.machines.get(*machine),
                _ => None,
            })
            .map(|machine| machine.key.clone())
            .collect();
        if shown.iter().all(|key| self.marked.contains(key)) {
            self.marked.clear();
        } else {
            self.marked.extend(shown);
        }
    }

    fn select(&mut self, target: Target) {
        self.selected = Some(target);
        self.reveal.set(true);
        self.selection_changed();
    }

    /// Select this row, or the nearest after it (or before it) that can be.
    fn select_row(&mut self, row: usize, forward: bool) {
        let targets: Vec<_> = self
            .rows
            .iter()
            .map(|row| row.target(&self.fleet))
            .collect();
        let row = row.min(targets.len());
        let found = if forward {
            targets[row..].iter().flatten().next()
        } else {
            let end = (row + 1).min(targets.len());
            targets[..end].iter().flatten().next_back()
        };
        if let Some(target) = found.cloned() {
            self.select(target);
        }
    }

    fn move_selection(&mut self, by: isize) {
        let from = self.position().unwrap_or(0);
        let to = from
            .saturating_add_signed(by)
            .min(self.rows.len().saturating_sub(1));
        let forward = by > 0;
        let before = self.selected.clone();
        self.select_row(to, forward);
        if self.selected == before || self.selected.is_none() {
            // Nothing is further that way, so go as far as there is something.
            self.select_row(to, !forward);
        }
    }

    /// Go to the next machine or agent below the selection that needs somebody, or to the first.
    fn next_waiting(&mut self) {
        let from = self.position().map_or(0, |row| row + 1);
        let waiting = |row: &&Row| match row {
            Row::Machine { machine } => self
                .fleet
                .machines
                .get(*machine)
                .is_some_and(|machine| machine.standing().needs_somebody()),
            _ => false,
        };
        let (before, after) = self.rows.split_at(from.min(self.rows.len()));
        let next = after.iter().chain(before).find(waiting).cloned();
        if let Some(target) = next.and_then(|row| row.target(&self.fleet)) {
            self.select(target);
        }
    }

    fn mouse(&mut self, mouse: MouseEvent, event: &Event, now: Instant) -> Response {
        let press = match mouse.kind {
            MouseEventKind::Down(button) => Some(button),
            _ => None,
        };
        // Dragging a divider goes on wherever the pointer is.
        let dragging = self.panels.borrow().divider_dragging().is_some();
        if press == Some(MouseButton::Left) && !dragging {
            let click = self
                .retained
                .clicks
                .iter()
                .rev()
                .find(|(rect, _)| rect.contains(mouse.position))
                .map(|(_, click)| click.clone());
            if let Some(click) = click {
                let response = self.click(&click, now);
                // The field under the pointer also places its cursor.
                if !matches!(click, Click::Field(_) | Click::Composer | Click::Filter) {
                    return response;
                }
                self.tree_event(event, now);
                return Response::REDRAW;
            }
        }
        let before = self.selected.clone();
        if let (Some(button @ (MouseButton::Left | MouseButton::Right)), false) = (press, dragging)
        {
            let left = Event::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                ..mouse
            });
            if self.modal.is_some() {
                return self.press_in_modal(&left, now);
            }
            if self.retained.list.contains(mouse.position) {
                let Some(target) = self.pressed_row(&left, now) else {
                    return Response::REDRAW;
                };
                let again = before.as_ref() == Some(&target);
                self.focus = Focus::List;
                self.selected = Some(target);
                self.selection_changed();
                let on_mark = mouse.position.x < self.retained.list.x + view::MARK_WIDTH;
                if button == MouseButton::Right {
                    self.modal = Some(Modal::Palette(Box::new(Palette::new(true))));
                } else if on_mark || mouse.modifiers.ctrl {
                    self.toggle_mark();
                } else if again
                    && Arrangement::of(self.retained.size.width, self.retained.size.height)
                        == Arrangement::Single
                {
                    // Where the details are not beside the list, a second click shows them.
                    self.focus = Focus::Detail;
                }
                return Response::REDRAW;
            }
        }
        self.tree_event(event, now)
    }

    /// What the row under the pointer is about. The list itself tells, as it was drawn.
    fn pressed_row(&mut self, press: &Event, now: Instant) -> Option<Target> {
        self.table.borrow_mut().set_selected(None);
        let mut list = self.list.get();
        list.set_selected(None);
        self.list.set(list);
        self.press(press, now);
        let row = self.table.borrow().selected();
        let row = row.or_else(|| self.list.get().selected())?;
        self.rows.get(row)?.target(&self.fleet)
    }

    /// A press in the palette runs the action under the pointer. Beside a dialog it does nothing.
    fn press_in_modal(&mut self, press: &Event, now: Instant) -> Response {
        let Some(Modal::Palette(palette)) = &self.modal else {
            return self.tree_event(press, now);
        };
        let before = palette.list.get().selected();
        palette.select(None);
        self.press(press, now);
        if let Some(Modal::Palette(palette)) = &self.modal {
            let pressed = palette.list.get().selected();
            if let Some(index) = pressed {
                return self.run_offer(index, now);
            }
            palette.select(before);
        }
        Response::REDRAW
    }

    /// Press and release where the press is: some lists select with the first, some with the second.
    fn press(&mut self, press: &Event, now: Instant) {
        self.route(press, now);
        if let Event::Mouse(mouse) = press {
            let release = MouseEvent {
                kind: MouseEventKind::Up(MouseButton::Left),
                ..*mouse
            };
            self.route(&Event::Mouse(release), now);
        }
    }

    /// Send an event through the components as they were drawn.
    fn route(&mut self, event: &Event, now: Instant) -> EventOutcome {
        let Some(layout) = self.retained.layout.take() else {
            return EventOutcome::Ignored;
        };
        let outcome = {
            let frame = Frame::new(self, self.retained.size, now);
            let root = view::tree(self, &frame);
            root.event(event, &layout, &mut EventCx::new(&layout))
        };
        self.retained.layout = Some(layout);
        outcome
    }

    /// As [`Self::route`], and take over what the components changed.
    fn tree_event(&mut self, event: &Event, now: Instant) -> Response {
        let before = self.tabs.borrow().selected();
        let outcome = self.route(event, now);
        let after = self.tabs.borrow().selected();
        let mut changed = after != before;
        if after != before
            && let Some(tab) = after.and_then(|index| Tab::ALL.get(index))
        {
            self.tab = *tab;
            self.focus = Focus::Detail;
        }
        let events = self.panels.borrow_mut().drain_events();
        for event in events {
            changed = true;
            if let PanelEvent::Focused(Some(pane)) = event
                && pane != self.pane()
            {
                self.focus = match pane {
                    Pane::List => Focus::List,
                    Pane::Detail => Focus::Detail,
                };
            }
        }
        Response {
            handled: changed || outcome.is_handled(),
            redraw: changed || outcome == EventOutcome::Redraw,
            exit: false,
        }
    }

    fn click(&mut self, click: &Click, now: Instant) -> Response {
        match click {
            Click::Only(standing) => self.show_only(*standing),
            Click::Filter => self.focus = Focus::Filter,
            Click::Composer => self.focus = Focus::Composer,
            Click::Act(action) => return self.act(*action, now),
            Click::Option(option) => self.choose(*option, now),
            Click::SendMarked => self.choose_marked(now),
            Click::End(operation) => self.end_operation(*operation, now),
            Click::Field(index) => {
                if let Some(Modal::Form(form, _)) = &mut self.modal {
                    form.focus = *index;
                }
            }
            Click::Toggle(field, option) => {
                if let Some(Modal::Form(form, _)) = &mut self.modal {
                    form.focus = *field;
                    if let Some(field) = form.fields.get(*field) {
                        if let Control::Many { cursor, .. } = &field.control {
                            cursor.borrow_mut().set_selected(Some(*option));
                        }
                        field.toggle();
                    }
                }
            }
            Click::Submit => self.submit(now),
            Click::Agree => self.agree(now),
            Click::Close => self.modal = None,
        }
        Response::REDRAW
    }

    fn show_only(&mut self, standing: Standing) {
        self.only = (self.only != Some(standing)).then_some(standing);
        self.reveal.set(true);
        self.arrange();
    }

    /// What is typed into the filter.
    #[must_use]
    pub fn filter_text(&self) -> String {
        typed(&self.filter)
    }
}

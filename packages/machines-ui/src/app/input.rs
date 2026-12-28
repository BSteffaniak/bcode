//! Keys and the pointer.
use std::{
    cell::{Cell, RefMut},
    time::Instant,
};

use bcode_machines_ui_models::{AgentStatus, MachineStatus};
use bmux_keyboard::{KeyCode, KeyStroke, Modifiers};
use bmux_tui::{
    component::EventCx,
    event::{Event, EventOutcome, MouseButton, MouseEvent, MouseEventKind},
};
use bmux_tui_components::{
    scroll_view::{ScrollViewOutcome, ScrollViewState},
    text_input::{TextInputControl, TextInputOutcome},
};

use super::{Focus, MachinesUi, Pointer, Response, Tone, care::suit_deeds};
use crate::{
    form::{Control, Field, TEXT, text_state, typed},
    host::Transcript,
    keymap::{Action, Resolution, Scope},
    modal::{Deed, Menu, Modal, NotesView, Offer, Told},
    panels::Pane,
    rows::{Only, Row, Target},
    section::Section,
    view::{self, Click, Frame},
};

/// Rows that the page keys move.
const PAGE: isize = 10;

/// Scroll the text of a dialog. Returns whether this key does that.
fn scroll_with(scroll: &Cell<ScrollViewState>, key: KeyCode) -> bool {
    let mut state = scroll.get();
    let offset = state.vertical_offset();
    let page = PAGE.unsigned_abs() as u64;
    state.set_vertical_offset(match key {
        KeyCode::Down | KeyCode::Char('j') => offset + 1,
        KeyCode::Up | KeyCode::Char('k') => offset.saturating_sub(1),
        KeyCode::PageDown | KeyCode::Space | KeyCode::Char(' ') => offset + page,
        KeyCode::PageUp => offset.saturating_sub(page),
        _ => return false,
    });
    scroll.set(state);
    true
}

impl MachinesUi {
    /// Take one terminal event.
    pub fn handle_event(&mut self, event: &Event, now: Instant) -> Response {
        if self.too_small() && !matches!(event, Event::Resize(_)) {
            return self.unseen_event(event);
        }
        let mut response = self.seen_event(event, now);
        // Whatever was done, the text and the request are those of the panel that is used now.
        self.follow_subject();
        response.redraw |= self.follow_panels(now);
        self.unpainted |= response.redraw;
        self.alone = matches!(&self.modal, Some(Modal::Palette(palette)) if palette.alone);
        response
    }

    /// While nothing of the panel can be seen, it can only be left. What still runs then goes on.
    fn unseen_event(&self, event: &Event) -> Response {
        let Event::Key(stroke) = event else {
            return Response::IGNORED;
        };
        let writes = self.modal.is_some() || matches!(self.focus, Focus::Composer | Focus::Filter);
        // Letters are text there.
        let typed = writes && !(stroke.modifiers.ctrl || stroke.modifiers.alt);
        match self.keymap.resolve(&[Scope::Global], &[*stroke]) {
            Resolution::Action(Action::Quit) if !typed => Response::EXIT,
            _ => Response::IGNORED,
        }
    }

    fn seen_event(&mut self, event: &Event, now: Instant) -> Response {
        match event {
            Event::Key(stroke) => self.key(*stroke, now),
            Event::Mouse(mouse) => self.mouse(*mouse, event, now),
            Event::Paste(text) => self.paste(text, now),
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
        match self.section {
            Section::Machines => self.machines_key(stroke, now),
        }
    }

    /// A key while the machines are shown.
    fn machines_key(&mut self, stroke: KeyStroke, now: Instant) -> Response {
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
        let pane = match self.focus {
            Focus::Detail | Focus::Composer => Scope::Detail,
            Focus::List | Focus::Filter => Scope::List,
        };
        let scopes = [
            Scope::Answer,
            pane,
            Scope::Machine,
            Scope::View,
            Scope::Panels,
            Scope::Global,
        ];
        // Without a request the keys of answers are free for the others, and tell what is missing.
        let mut scopes = scopes;
        if self.ask().is_none() {
            scopes.rotate_left(1);
        }
        let key = Event::Key(stroke);
        let goes_on = !self.pending.is_empty();
        if !goes_on
            && self.is_in_transcript()
            && let Some(response) = self.transcript_event(&self.page, &key, now)
        {
            return response;
        }
        let response = self.action_key(&scopes, stroke, now);
        if response.handled || goes_on || self.focus != Focus::Detail {
            return response;
        }
        // What the panel does not use works as in a session.
        self.transcript_event(&self.page, &key, now)
            .unwrap_or(response)
    }

    /// Whether the user is inside of the conversation, which then hears of keys first.
    fn is_in_transcript(&self) -> bool {
        self.focus == Focus::Detail && self.shown_transcript().is_some_and(|one| one.has_focus())
    }

    /// Give this to the conversation of a panel where it can be seen. Returns nothing when it does
    /// not use it.
    fn transcript_event(&self, pane: &Pane, event: &Event, now: Instant) -> Option<Response> {
        self.retained.transcripts.get(pane)?;
        let outcome = self.talks.transcript(pane)?.borrow_mut().event(event, now);
        outcome.is_handled().then(|| Response {
            handled: true,
            redraw: outcome == EventOutcome::Redraw,
            exit: false,
        })
    }

    /// Give the pointer to the conversation that it is over, and to the one where a button was
    /// pressed until it is released. The right button is for the panel.
    fn transcript_mouse(&mut self, mouse: MouseEvent, now: Instant) -> Option<Response> {
        let kind = mouse.kind;
        if matches!(
            kind,
            MouseEventKind::Down(MouseButton::Right)
                | MouseEventKind::Drag(MouseButton::Right)
                | MouseEventKind::Up(MouseButton::Right)
        ) {
            return None;
        }
        let mut shown = self.retained.transcripts.iter();
        let under = shown.find(|(_, area)| area.contains(mouse.position));
        let under = under.map(|(pane, _)| pane.clone());
        // It keeps to the coordinates of the terminal, as its selection does.
        let on_terminal = |at: i64| u16::try_from(at.max(0)).unwrap_or(u16::MAX);
        let (left, top) = self.origin;
        let mut there = mouse;
        there.position.x = on_terminal(i64::from(mouse.position.x) + i64::from(left));
        there.position.y = on_terminal(i64::from(mouse.position.y) + top);
        let event = Event::Mouse(there);
        if matches!(kind, MouseEventKind::Down(_)) {
            let Some(pane) = under else {
                self.pointer = Pointer::Away;
                return None;
            };
            self.pointer = Pointer::Held(pane.clone());
            self.go_to(pane.clone());
            let _ = self.transcript_event(&pane, &event, now);
            return Some(Response::REDRAW);
        }
        let over = under.clone().map_or(Pointer::Away, Pointer::Over);
        match std::mem::replace(&mut self.pointer, over) {
            Pointer::Held(pane) => {
                if !matches!(kind, MouseEventKind::Up(_)) {
                    self.pointer = Pointer::Held(pane.clone());
                }
                return self.transcript_event(&pane, &event, now);
            }
            // It also hears that the pointer left.
            Pointer::Over(pane) if under.as_ref() != Some(&pane) => {
                let left = self.transcript_event(&pane, &event, now);
                let Some(under) = under else {
                    return left;
                };
                let entered = self.transcript_event(&under, &event, now);
                return entered.map_or(left, |entered| {
                    let redraw = entered.redraw || left.is_some_and(|left| left.redraw);
                    Some(Response { redraw, ..entered })
                });
            }
            Pointer::Over(_) | Pointer::Away => {}
        }
        self.transcript_event(&under?, &event, now)
    }

    /// Do what this key is bound to in the first of these scopes, also as the last of several.
    fn action_key(&mut self, scopes: &[Scope], stroke: KeyStroke, now: Instant) -> Response {
        self.pending.push(stroke);
        match self.keymap.resolve(scopes, &self.pending) {
            Resolution::Pending => Response::HANDLED,
            Resolution::Unmatched => {
                // What began with a key of the panel is not for somebody else.
                let began = self.pending.len() > 1;
                self.pending.clear();
                if began {
                    Response::HANDLED
                } else {
                    Response::IGNORED
                }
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
                    self.choose_option(option, now);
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
            Some(Action::NextField | Action::PreviousField) => self.go_to(Pane::Machines),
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
        let seen = self.is_seen(now);
        if action == Some(Action::Cancel) {
            self.leave_work();
            self.modal = None;
            return Response::REDRAW;
        }
        match &mut self.modal {
            Some(Modal::Palette(palette)) => {
                let step = match (action, stroke.key) {
                    (Some(Action::Submit), _) => {
                        let offer = self.chosen_offer().map(|(_, offer)| offer);
                        let response = self.run_offer(offer, now);
                        self.by_enter =
                            matches!(self.modal, Some(Modal::Form(..) | Modal::Confirm(_)));
                        return response;
                    }
                    (Some(Action::NextField), _) | (_, KeyCode::Down) => 1,
                    (Some(Action::PreviousField), _) | (_, KeyCode::Up) => -1,
                    (_, KeyCode::PageDown) => PAGE,
                    (_, KeyCode::PageUp) => -PAGE,
                    _ => {
                        let outcome = TextInputControl::new(&TEXT)
                            .handle_key(&mut palette.query.borrow_mut(), stroke);
                        if outcome == TextInputOutcome::Edited {
                            self.choose_first();
                        }
                        return Response::REDRAW;
                    }
                };
                self.step_palette(step);
            }
            Some(
                Modal::Help(scroll)
                | Modal::Notes(NotesView { scroll, .. })
                | Modal::Told(Told { scroll, .. }),
            ) => {
                if action == Some(Action::Submit) || matches!(stroke.key, KeyCode::Char('?' | 'q'))
                {
                    self.modal = None;
                } else if !scroll_with(scroll, stroke.key) {
                    return Response::HANDLED;
                }
            }
            // The key that sent a form may be held, and would leave with everything that was typed.
            Some(Modal::Confirm(_)) if action == Some(Action::Submit) && self.by_enter && !seen => {
                return Response::HANDLED;
            }
            Some(Modal::Confirm(confirm)) => match (action, stroke.key) {
                (Some(Action::Submit), _) => {
                    if confirm.agreed {
                        return self.agree(now);
                    }
                    self.modal = None;
                }
                (Some(Action::NextField | Action::PreviousField), _)
                | (_, KeyCode::Left | KeyCode::Right) => {
                    confirm.agreed = confirm.is_known() && !confirm.agreed;
                    // Another key was pressed, so that none is held.
                    self.by_enter = false;
                }
                (_, key) if scroll_with(&confirm.scroll, key) => {}
                _ => return Response::HANDLED,
            },
            Some(Modal::Form(form, _)) => {
                let text = matches!(
                    form.focused().map(|field| &field.control),
                    Some(Control::Text { .. })
                );
                // The key that chose the action may be held, or have been pressed twice.
                let held = self.by_enter && !seen;
                match (action, stroke.key) {
                    (Some(Action::Submit), _) if held => return Response::HANDLED,
                    (Some(Action::Submit), _) if form.focused().is_some_and(Field::is_closed) => {
                        if let Some(field) = form.focused() {
                            field.toggle();
                        }
                        // The key may be held, and would start at once.
                        self.by_enter = true;
                        self.opened = None;
                    }
                    (Some(Action::Submit), _) => {
                        self.submit(now);
                        self.by_enter = matches!(self.modal, Some(Modal::Confirm(_)));
                    }
                    (Some(Action::NextField), _) => form.move_focus(true),
                    (Some(Action::PreviousField), _) => form.move_focus(false),
                    (_, KeyCode::Up | KeyCode::Down) if !text => {
                        let forward = stroke.key == KeyCode::Down;
                        match form.focused() {
                            // At the ends of a list of places the choice stays: whoever goes on to
                            // the next field did not mean the last machine.
                            Some(field)
                                if matches!(
                                    field.control,
                                    Control::Many { .. } | Control::Places { .. }
                                ) =>
                            {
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
        if let Some(Modal::Form(form, _)) = &mut self.modal {
            suit_deeds(form);
        }
        Response::REDRAW
    }

    /// The chosen action with its row, as long as it is there.
    fn chosen_offer(&self) -> Option<(usize, Offer)> {
        let Some(Modal::Palette(palette)) = &self.modal else {
            return None;
        };
        let mut offers = self.offers(palette).into_iter().enumerate();
        offers.find(|(_, offer)| Some(&offer.id) == palette.chosen.as_ref())
    }

    fn choose(&mut self, offer: Option<Offer>) {
        if let Some(Modal::Palette(palette)) = &mut self.modal {
            palette.chosen = offer.map(|offer| offer.id);
            palette.reveal.set(true);
        }
    }

    pub(super) fn choose_first(&mut self) {
        if let Some(Modal::Palette(palette)) = &self.modal {
            let first = self.offers(palette).into_iter().next();
            self.choose(first);
        }
    }

    fn step_palette(&mut self, step: isize) {
        let from = self.chosen_offer().map_or(0, |(index, _)| index);
        if let Some(Modal::Palette(palette)) = &self.modal {
            let mut offers = self.offers(palette);
            let last = offers.len().saturating_sub(1);
            let to = from.saturating_add_signed(step).min(last);
            let offer = (to < offers.len()).then(|| offers.swap_remove(to));
            self.choose(offer);
        }
    }

    /// Mark the row of the chosen action, wherever that is now.
    pub(super) fn show_chosen(&self) {
        if let Some(Modal::Palette(palette)) = &self.modal {
            let row = self.chosen_offer().map(|(index, _)| index);
            if palette.list.get().selected() != row {
                palette.select(row);
                palette.reveal.set(true);
            }
        }
    }

    /// Do what was chosen in the palette, with the machines that it was opened for.
    fn run_offer(&mut self, offer: Option<Offer>, now: Instant) -> Response {
        let (Some(Modal::Palette(palette)), Some(offer)) = (&self.modal, offer) else {
            return Response::HANDLED;
        };
        let aimed = match &offer.deed {
            Deed::Usual(action) => Self::is_aimed(*action),
            Deed::Own(own) => !own.machines.is_empty(),
            Deed::Account(..) => false,
        };
        let same = !aimed || self.those(|_| true) == palette.aimed;
        self.modal = None;
        if !same {
            let text = "A machine that this was for is gone. Look what is left, and choose again";
            self.say(text, Tone::Refused, now);
            return Response::REDRAW;
        }
        match offer.deed {
            Deed::Usual(action) => self.act(action, now),
            Deed::Own(own) => self.act_own(own, now),
            Deed::Account(ability, provider) => self.act_account(ability, provider, now),
        }
    }

    fn paste(&mut self, text: &str, now: Instant) -> Response {
        let control = TextInputControl::new(&TEXT);
        let paste = |input: &std::cell::RefCell<_>| {
            control.handle_paste(&mut input.borrow_mut(), text);
        };
        match (&self.modal, self.focus) {
            (Some(Modal::Palette(palette)), _) => {
                paste(&palette.query);
                self.choose_first();
            }
            (Some(Modal::Form(form, _)), _) => {
                if let Some(Control::Text { input, .. }) = form.focused().map(|one| &one.control) {
                    paste(input);
                }
                if let Some(Modal::Form(form, _)) = &mut self.modal {
                    suit_deeds(form);
                }
            }
            (Some(_), _) => return Response::HANDLED,
            (None, Focus::Composer) => paste(&self.composer),
            (None, Focus::Filter) => {
                paste(&self.filter);
                self.arrange();
            }
            (None, _) => {
                let response = (self.is_in_transcript()).then(|| {
                    self.transcript_event(&self.page, &Event::Paste(text.to_owned()), now)
                });
                return response.flatten().unwrap_or(Response::IGNORED);
            }
        }
        Response::REDRAW
    }

    /// Everything that only changes what is shown.
    pub(super) fn navigate(&mut self, action: Action, now: Instant) {
        match action {
            Action::Up => self.move_selection(-1),
            Action::Down => self.move_selection(1),
            Action::PageUp => self.move_selection(-PAGE),
            Action::PageDown => self.move_selection(PAGE),
            Action::Top => self.select_row(0, true),
            Action::Bottom => self.select_row(self.rows.len().saturating_sub(1), false),
            Action::Details => self.go_to(self.page.clone()),
            Action::List => self.go_to(Pane::Machines),
            Action::NextPane => self.step_panel(true),
            Action::PreviousPane => self.step_panel(false),
            Action::Mark => {
                self.toggle_mark();
                self.move_selection(1);
            }
            Action::MarkAll => self.mark_all(),
            Action::ScrollUp => self.scroll_by(-1, now),
            Action::ScrollDown => self.scroll_by(1, now),
            Action::ScrollPageUp => self.scroll_by(-self.page_rows(), now),
            Action::ScrollPageDown => self.scroll_by(self.page_rows(), now),
            Action::ScrollTop => {
                if self.scroll_request(-i64::MAX) {
                } else if let Some(mut transcript) = self.shown_transcript() {
                    transcript.scroll_to_start(now);
                } else {
                    self.scroll_by(-isize::MAX, now);
                }
            }
            Action::ScrollEnd => {
                if self.scroll_request(i64::MAX) {
                } else if let Some(mut transcript) = self.shown_transcript() {
                    transcript.scroll_to_end(now);
                } else if let Some(page) = self.pages.get(&self.page) {
                    let mut state = page.scroll.get();
                    state.set_follow_bottom(true);
                    page.scroll.set(state);
                }
            }
            Action::NextTab => self.step_tab(true),
            Action::PreviousTab => self.step_tab(false),
            Action::Filter => self.focus = Focus::Filter,
            Action::Group => {
                self.grouping = self.grouping.next();
                self.reveal.set(true);
                self.arrange();
            }
            Action::NextWaiting => self.next_waiting(),
            Action::BackFromSearch => {
                if let Some((from, _)) = self.search.take() {
                    self.select(from);
                }
            }
            Action::Back => self.back(),
            _ => {}
        }
    }

    /// Undo the last thing that narrows the view.
    fn back(&mut self) {
        if self.panels.layout.borrow_mut().restore_maximized() {
            // One step at a time.
        } else if self.focus == Focus::Detail {
            self.go_to(Pane::Machines);
        } else if !self.marked.is_empty() {
            self.marked.clear();
        } else {
            self.filter = text_state("");
            self.only = None;
            self.arrange();
        }
    }

    /// Rows of a page of what the keys scroll, with one that stays to go on reading from.
    fn page_rows(&self) -> isize {
        let request = self.ask_extent.get();
        if request.max_offset() > 0 && self.request_panel() == self.page {
            let rows = request.viewport.saturating_sub(1);
            return isize::try_from(rows).unwrap_or(PAGE).max(1);
        }
        let placed = self.placed.as_ref();
        let place = placed.and_then(|placed| placed.panel(&self.page));
        let rows = place.map_or(0, |place| place.rect.height.saturating_sub(4));
        isize::try_from(rows).unwrap_or(PAGE).max(1)
    }

    /// Scroll what is asked, as far as there is more of it that way.
    fn scroll_request(&self, rows: i64) -> bool {
        if self.request_panel() != self.page {
            return false;
        }
        let mut state = self.ask_scroll.get();
        let extent = self.ask_extent.get();
        let moved = extent.scroll_by(&mut state, rows) != ScrollViewOutcome::Ignored;
        if moved {
            // It is read from the beginning, and never follows its end.
            state.set_follow_bottom(false);
            self.ask_scroll.set(state);
        }
        moved
    }

    /// The conversation of the panel that is used, where it can be seen.
    fn shown_transcript(&self) -> Option<RefMut<'_, Box<dyn Transcript>>> {
        self.retained.transcripts.get(&self.page)?;
        Some(self.talks.transcript(&self.page)?.borrow_mut())
    }

    fn scroll_by(&self, rows: isize, now: Instant) {
        let lines = i64::try_from(rows).unwrap_or(i64::MIN);
        if self.scroll_request(lines) {
            return;
        }
        if let Some(mut transcript) = self.shown_transcript() {
            transcript.scroll(lines, now);
            return;
        }
        let Some(page) = self.pages.get(&self.page) else {
            return;
        };
        let mut state = page.scroll.get();
        let offset = state.vertical_offset();
        let amount = u64::try_from(rows.unsigned_abs()).unwrap_or(u64::MAX);
        state.set_vertical_offset(if rows < 0 {
            offset.saturating_sub(amount)
        } else {
            offset.saturating_add(amount)
        });
        page.scroll.set(state);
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
        self.turn_to_selection();
        self.selected = Some(target);
        self.reveal.set(true);
        // The rows of older agents are there only while one of them is selected.
        self.arrange();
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
        let agent_waits = |index: usize| match self.rows.get(index) {
            Some(Row::Agent { machine, agent } | Row::Older { machine, agent, .. }) => {
                (self.fleet.machines.get(*machine))
                    .and_then(|machine| machine.agents.get(*agent))
                    .is_some_and(AgentStatus::needs_somebody)
            }
            _ => false,
        };
        // Where the agent that needs somebody has a row of its own, that is the one to go to.
        let waiting = |index: usize| match &self.rows[index] {
            Row::Machine { machine } => {
                let agents = (index + 1..self.rows.len()).take_while(|below| {
                    matches!(self.rows[*below], Row::Agent { .. } | Row::Older { .. })
                });
                !agents.into_iter().any(agent_waits)
                    && (self.fleet.machines.get(*machine))
                        .is_some_and(MachineStatus::needs_somebody)
            }
            _ => agent_waits(index),
        };
        let mut rows = (from..self.rows.len()).chain(0..from);
        let next = rows.find(|index| waiting(*index));
        let Some(target) = next.and_then(|index| self.rows[index].target(&self.fleet)) else {
            return;
        };
        // One way back for all of the search, however far it went.
        let began = (self.search.take())
            .filter(|(_, at)| self.selected.as_ref() == Some(at))
            .map(|(from, _)| from)
            .or_else(|| self.selected.clone());
        if let Some(began) = began {
            self.search = Some((began, target.clone()));
        }
        self.select(target);
    }

    fn mouse(&mut self, mouse: MouseEvent, event: &Event, now: Instant) -> Response {
        let press = match mouse.kind {
            MouseEventKind::Down(button) => Some(button),
            _ => None,
        };
        if press.is_some() && self.unpainted {
            // What was under the pointer may be elsewhere now.
            return Response::REDRAW;
        }
        // Dragging a side or a panel goes on wherever the pointer is.
        let dragging = self.panels.layout.borrow().gesture_active();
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
        if self.modal.is_none()
            && !dragging
            && let Some(response) = self.transcript_mouse(mouse, now)
        {
            return response;
        }
        let before = self.selected.clone();
        if let (Some(button @ (MouseButton::Left | MouseButton::Right)), false) = (press, dragging)
        {
            let left = Event::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                ..mouse
            });
            if self.modal.is_some() {
                // The other button only opens it, also when it is pressed twice.
                return if button == MouseButton::Left {
                    self.press_in_modal(&left, now)
                } else {
                    Response::HANDLED
                };
            }
            if self.retained.list.contains(mouse.position) {
                let Some(target) = self.pressed_row(&left, now) else {
                    return Response::REDRAW;
                };
                let again = before.as_ref() == Some(&target);
                self.selected = Some(target);
                self.go_to(Pane::Machines);
                self.arrange();
                let on_mark = mouse.position.x < self.retained.list.x + view::MARK_WIDTH;
                if button == MouseButton::Right {
                    // Marks are for this only when it is on one of them.
                    let marked = (self.selected_machine())
                        .is_some_and(|machine| self.marked.contains(&machine.key));
                    self.open_palette(Menu::Possible, !marked);
                } else if on_mark || mouse.modifiers.ctrl {
                    self.toggle_mark();
                } else if again && self.was_single() {
                    // Where nothing is beside the list, a second click shows the conversation.
                    self.go_to(self.page.clone());
                }
                return Response::REDRAW;
            }
            if button == MouseButton::Right {
                // Beside the machines it is about the panel there.
                self.go_to_point(mouse.position, now);
                self.open_palette(Menu::Panels, false);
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
            palette.select(before);
            let offer = pressed.and_then(|index| self.offers(palette).into_iter().nth(index));
            if offer.is_some() {
                return self.run_offer(offer, now);
            }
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
            && let Some(tab) =
                after.and_then(|index| self.panels.open().into_iter().nth(self.first_tab + index))
        {
            self.go_to(tab);
        }
        changed |= self.follow_panels(now);
        let refusal = self.panels.layout.borrow_mut().take_refusal();
        if let Some(refusal) = refusal {
            self.say(refusal.message(), Tone::Refused, now);
            changed = true;
        }
        Response {
            handled: changed || outcome.is_handled(),
            redraw: changed || outcome == EventOutcome::Redraw,
            exit: false,
        }
    }

    fn click(&mut self, click: &Click, now: Instant) -> Response {
        // The second press of a double click was meant for what the dialog covers now.
        if self.modal.is_some() && !self.is_seen(now) {
            return Response::HANDLED;
        }
        match click {
            Click::Only(only) => self.show_only(*only),
            Click::Filter => self.focus = Focus::Filter,
            Click::Composer if self.focus == Focus::Composer => {}
            Click::Composer => {
                if !self.uses_own() {
                    self.use_page(Pane::Conversation);
                }
                self.begin_text();
            }
            Click::Go(pane) => self.go_to(pane.clone()),
            Click::Write(pane) => {
                self.go_to(pane.clone());
                self.begin_text();
            }
            Click::Act(action) => return self.act(*action, now),
            Click::Option(option) => self.choose_option(*option, now),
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
                        field.choose(*option);
                        field.toggle();
                    }
                    suit_deeds(form);
                }
            }
            Click::Submit => {
                self.submit(now);
                if let Some(Modal::Form(form, _)) = &mut self.modal {
                    suit_deeds(form);
                }
            }
            Click::Agree => return self.agree_by_click(now),
            Click::Close => {
                self.leave_work();
                self.modal = None;
            }
        }
        Response::REDRAW
    }

    fn show_only(&mut self, only: Only) {
        self.only = (self.only != Some(only)).then_some(only);
        self.reveal.set(true);
        self.arrange();
    }

    /// What is typed into the filter.
    #[must_use]
    pub fn filter_text(&self) -> String {
        typed(&self.filter)
    }
}

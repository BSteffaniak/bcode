//! Going to panels, and moving, closing and remembering them.
use std::{cell::RefCell, time::Instant};

use bcode_machines_ui_models::{ProviderState, Reach, SessionKey};
use bmux_tui::{
    component::{EventCx, LayoutId},
    event::{Event, MouseButton, MouseEvent, MouseEventKind, MouseModifiers},
    geometry::{Point, Rect},
};
use bmux_tui_components::panel_layout::PanelEvent;

use super::{Focus, MachinesUi, Tone};
use crate::{
    keymap::Action,
    panels::{FULL, OWN_CONVERSATIONS, Pane, command, moves},
    view,
};

/// Whether an action needs several panels on the screen.
const fn needs_room(action: Action) -> bool {
    matches!(
        action,
        Action::MoveLeft
            | Action::MoveDown
            | Action::MoveUp
            | Action::MoveRight
            | Action::Wider
            | Action::Narrower
            | Action::Taller
            | Action::Shorter
            | Action::UsualSize
            | Action::Maximize
            | Action::Minimize
    )
}

impl MachinesUi {
    /// Let this panel have the keyboard.
    pub(super) fn go_to(&mut self, pane: Pane) {
        if pane == Pane::Machines {
            self.focus = Focus::List;
        } else {
            self.use_page(pane);
            self.focus = Focus::Detail;
        }
        self.follow_subject();
    }

    /// Note which panel about a machine or an agent is used.
    pub(super) fn use_page(&mut self, pane: Pane) {
        if !matches!(pane, Pane::Own(_)) {
            self.selection_page = pane.clone();
        }
        self.page = pane;
    }

    /// Let the keys be about the selection again, and no more about the agent of a panel of its own.
    pub(super) fn turn_to_selection(&mut self) {
        if matches!(self.page, Pane::Own(_)) {
            self.page = self.selection_page.clone();
            self.mend_page();
        }
    }

    /// Bring this panel back, however it is hidden, and go there.
    pub(super) fn reveal(&mut self, pane: Pane) {
        self.panels.reveal(&pane);
        self.go_to(pane);
    }

    /// Take over the text and the request of whom the keys are for now.
    pub(super) fn follow_subject(&mut self) {
        if matches!(self.focus, Focus::List | Focus::Filter) {
            self.turn_to_selection();
        }
        if self.session() != self.followed {
            self.selection_changed();
        }
    }

    /// The panel that belongs to what the keys are for, and shows its request.
    pub(super) fn request_panel(&self) -> Pane {
        if self.uses_own() {
            return self.page.clone();
        }
        self.bearer().cloned().unwrap_or_else(|| {
            // None is on the screen now. The one that was used last tells it as well.
            let open = self.panels.open().contains(&self.page);
            if open && !matches!(self.page, Pane::Own(_)) {
                self.page.clone()
            } else {
                Pane::Conversation
            }
        })
    }

    /// Why nothing can be done with the panels, for an action about them.
    pub(super) fn panel_refusal(&self, action: Action) -> Option<&'static str> {
        if action == Action::OwnPanel {
            let own = self.panels.own();
            return match self.session() {
                None => Some("no agent"),
                Some(session) if own.contains(&session) => None,
                Some(_) => (own.len() >= OWN_CONVERSATIONS)
                    .then_some("four conversations have a panel already. Close one first"),
            };
        }
        (needs_room(action) && self.was_single()).then_some("only one panel has room here")
    }

    /// Do something with the panels.
    pub(super) fn arrange_panels(&mut self, action: Action, now: Instant) {
        if let Some(pane) = Pane::shown_by(action) {
            return self.reveal(pane);
        }
        match action {
            Action::UsualLayout => return self.arrange_as_at_first(now),
            Action::FocusNext => return self.step_panel(true),
            Action::FocusPrevious => return self.step_panel(false),
            _ => {}
        }
        if self.was_single() {
            match action {
                Action::NextStacked => return self.step_tab(true),
                Action::PreviousStacked => return self.step_tab(false),
                Action::FocusLeft | Action::FocusUp => return self.go_to(Pane::Machines),
                Action::FocusRight | Action::FocusDown => return self.go_to(self.page.clone()),
                _ => {}
            }
        }
        let done = if let Some(direction) = moves(action) {
            self.panels.move_out(&self.pane(), direction)
        } else if let Some(command) = command(action) {
            self.panels.layout.borrow_mut().command(command)
        } else {
            return;
        };
        if let Err(refusal) = done {
            self.say(refusal.message(), Tone::Refused, now);
        }
        self.follow_panels(now);
    }

    fn arrange_as_at_first(&mut self, now: Instant) {
        self.panels.reset();
        self.remembered.clear();
        self.keep_pages();
        self.use_page(Pane::Conversation);
        if self.focus == Focus::Composer {
            self.focus = Focus::Detail;
        }
        self.follow_subject();
        self.say("The panels are as at first", Tone::Done, now);
    }

    /// Go to the next panel on the screen, or to the other side where there is only one.
    pub(super) fn step_panel(&mut self, forward: bool) {
        if self.was_single() {
            let other = match self.focus {
                Focus::List | Focus::Filter => self.beside_list(),
                Focus::Detail | Focus::Composer => Pane::Machines,
            };
            return self.go_to(other);
        }
        // One that fills the screen hands that on.
        let maximized = self.panels.layout.borrow_mut().restore_maximized();
        let shown = self.shown_panels();
        let of_one = |pane: &Pane| matches!(pane, Pane::Own(_));
        // First the machines and what is about the selected one, then the panels of one agent. The
        // list leads only to the former, as long as one of them is on the screen.
        let (own, about): (Vec<_>, Vec<_>) = shown.into_iter().partition(of_one);
        let from = self.pane();
        let lists = from == Pane::Machines;
        let mut ring = about;
        let leaves_own = lists && ring.iter().any(|pane| *pane != from);
        ring.extend(own.into_iter().filter(|_| !leaves_own));
        let at = ring.iter().position(|pane| *pane == from);
        let next = match (at, forward) {
            (Some(at), true) => (at + 1) % ring.len(),
            (Some(at), false) => (at + ring.len() - 1) % ring.len(),
            (None, _) => 0,
        };
        let next = ring.into_iter().nth(next).filter(|next| *next != from);
        let next = next.unwrap_or_else(|| {
            // Nothing else is on the screen, so the other side comes back.
            if lists {
                self.page.clone()
            } else {
                Pane::Machines
            }
        });
        self.reveal(next.clone());
        if maximized {
            let _ = self.panels.layout.borrow_mut().set_maximized(Some(&next));
        }
    }

    /// Where the list leads when only one panel has room: to one about the selection, or to that of
    /// one agent when there is no other.
    fn beside_list(&self) -> Pane {
        let layout = self.panels.layout.borrow();
        let open = self.panels.open();
        let can_be_seen = |pane: &Pane| open.contains(pane) && !layout.is_minimized(pane);
        let own = || {
            open.iter()
                .find(|pane| matches!(pane, Pane::Own(_)) && can_be_seen(pane))
        };
        let page = Some(&self.page).filter(|pane| can_be_seen(pane));
        page.or_else(own).unwrap_or(&self.page).clone()
    }

    /// The panels that are on the screen as more than a title, in the order of the layout.
    fn shown_panels(&self) -> Vec<Pane> {
        let area = self.placed.as_ref().map_or(FULL, |placed| placed.area);
        let placed = self.panels.layout.borrow().arrange(area);
        let shown = placed.panels.into_iter();
        let shown = shown.filter(|one| !one.shape.minimized());
        shown.map(|one| one.key).collect()
    }

    /// Give the keys to a panel that can be seen, when the one that has them is minimized.
    pub(super) fn leave_minimized(&mut self) {
        let from = self.pane();
        if !self.panels.layout.borrow().is_minimized(&from) {
            return;
        }
        let shown = self.shown_panels();
        let list = shown.iter().find(|pane| **pane == Pane::Machines);
        let about = shown.iter().find(|pane| !matches!(pane, Pane::Own(_)));
        if let Some(next) = list.or(about).or_else(|| shown.first()).cloned() {
            let _ = self.panels.layout.borrow_mut().focus(&next);
            self.go_to(next);
        }
    }

    /// Show the next tab: of the stack that is used, or of all panels where only one has room or
    /// that one stands alone.
    pub(super) fn step_tab(&mut self, forward: bool) {
        let mut open = self.panels.open();
        let single = self.was_single();
        let lists = self.focus == Focus::List;
        if lists {
            // What is stepped through from there is about the selection.
            open.retain(|pane| !matches!(pane, Pane::Own(_)));
        }
        let stack = self.panels.layout.borrow().stack_of(&self.page);
        let mut tabs = open.clone();
        tabs.retain(|pane| stack.contains(pane));
        if single || tabs.len() < 2 {
            tabs = open;
        }
        if tabs.is_empty() {
            return;
        }
        let at = tabs.iter().position(|pane| *pane == self.page);
        let to = match (at, forward) {
            (Some(at), true) => (at + 1) % tabs.len(),
            (Some(at), false) => (at + tabs.len() - 1) % tabs.len(),
            (None, _) => 0,
        };
        let next = tabs.swap_remove(to);
        if lists && !single {
            // The list keeps the keys, so that the same thing can be compared for each machine.
            let mut layout = self.panels.layout.borrow_mut();
            let _ = layout.reveal(&next);
            let _ = layout.focus(&Pane::Machines);
            drop(layout);
            self.use_page(next);
        } else {
            self.reveal(next);
        }
    }

    /// Keep the conversation that is used in a panel of its own.
    pub(super) fn open_own_panel(&mut self, now: Instant) {
        let Some(session) = self.session() else {
            return;
        };
        let pane = Pane::Own(session.clone());
        if self.panels.own().contains(&session) {
            return self.reveal(pane);
        }
        let title = self.selected_agent().map(|agent| agent.title.clone());
        self.panels.add(session);
        self.keep_pages();
        let title = title.unwrap_or_default();
        self.say(
            format!("\"{title}\" stays in a panel of its own. Now choose another agent"),
            Tone::Done,
            now,
        );
    }

    fn close_own_panel(&mut self, session: &SessionKey) {
        let used = self.page == Pane::Own(session.clone());
        self.panels.remove(session);
        if used {
            self.turn_to_selection();
            // Without a panel about the selection there is only the list.
            let open = self.panels.open().contains(&self.page);
            self.focus = if open { Focus::Detail } else { Focus::List };
        }
        self.keep_pages();
    }

    /// Use a panel that is there when the one that was used is closed, and at the start the one in
    /// front.
    pub(super) fn mend_page(&mut self) {
        let open = self.panels.open();
        let shown = self.panels.in_front();
        let is_there = |pane: &Pane| open.contains(pane);
        if !is_there(&self.selection_page) || !self.is_begun() {
            let mut about = shown.iter().chain(&open);
            let about = about.find(|pane| !matches!(pane, Pane::Own(_)));
            self.selection_page = about.cloned().unwrap_or(Pane::Conversation);
        }
        if !is_there(&self.page) || !self.is_begun() {
            self.page = self.selection_page.clone();
        }
    }

    /// Whether anything was drawn already.
    const fn is_begun(&self) -> bool {
        self.placed.is_some()
    }

    /// Take over which panel BMUX gave the keyboard to.
    fn follow_focus(&mut self) {
        let focused = self.panels.layout.borrow().focused().cloned();
        let focused = focused.unwrap_or(Pane::Machines);
        if focused != self.pane() {
            self.go_to(focused);
        }
    }

    /// Take over what was done with the panels, and remember it. Returns whether anything was.
    pub(super) fn follow_panels(&mut self, now: Instant) -> bool {
        let events = self.panels.layout.borrow_mut().drain_events();
        for event in &events {
            if event.changes_layout() {
                self.panels.note_change();
            }
            match event {
                PanelEvent::CloseRequested(Pane::Own(session)) => self.close_own_panel(session),
                PanelEvent::Closed(pane) => {
                    let key = pane.action().and_then(|action| self.keys.get(&action));
                    let again = key.map_or_else(String::new, |key| format!(". {key} shows it"));
                    let text = format!("{} is closed{again}", pane.label());
                    self.say(text, Tone::Note, now);
                }
                _ => {}
            }
        }
        if !events.is_empty() {
            self.follow_focus();
            self.mend_page();
            let hides = |event| {
                matches!(
                    event,
                    &PanelEvent::Minimized(_, true) | &PanelEvent::Closed(_)
                )
            };
            if events.iter().any(hides) {
                self.leave_minimized();
            }
        }
        if let Err(why) = self.panels.save() {
            let text = format!("The panels are not remembered: {why}");
            self.say(text, Tone::Failed, now);
        }
        !events.is_empty()
    }

    /// Give the panel under the pointer the keyboard, or that of the tab there.
    pub(super) fn go_to_point(&mut self, point: Point, now: Instant) {
        if let Some(pane) = self.tab_at(point, now) {
            return self.reveal(pane);
        }
        let under = self.placed.as_ref().and_then(|placed| {
            let mut panels = placed.panels.iter();
            panels.find(|one| one.rect.contains(point))
        });
        if let Some(pane) = under.map(|one| one.key.clone()) {
            self.go_to(pane);
        }
    }

    /// The panel whose tab is under the pointer.
    fn tab_at(&self, point: Point, now: Instant) -> Option<Pane> {
        let placed = self.placed.as_ref()?;
        if placed.bare {
            let layout = self.retained.layout.as_ref()?;
            let id = LayoutId::new(view::TABS);
            let bar = EventCx::new(layout).find_visible_rect(&id)?;
            let tab = view::tab_at(self, bar, point)?;
            return self.panels.open().into_iter().nth(tab);
        }
        let stack = placed.panels.iter().find(|one| {
            let title = Rect::new(one.rect.x, one.rect.y, one.rect.width, 1);
            one.tabs.len() > 1 && !one.shape.minimized() && title.contains(point)
        })?;
        // BMUX tells where a tab is only by what a press on it does, so a copy is pressed.
        let copy = RefCell::new(self.panels.layout.borrow().clone());
        let _ = copy.borrow_mut().drain_events();
        let press = Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            position: point,
            modifiers: MouseModifiers::default(),
        });
        let frame = view::Frame::new(self, self.retained.size, now);
        let _ = view::panels(self, &frame, &copy).event_at(&press, self.body);
        let mut copy = copy.into_inner();
        let events = copy.drain_events();
        // On a button of the title it is about the panel in front.
        let chose = events
            .iter()
            .all(|event| matches!(event, PanelEvent::Focused(_) | PanelEvent::Activated(_)));
        let pressed = copy.focused().filter(|_| chose).unwrap_or(&stack.key);
        Some(pressed.clone())
    }

    /// Drop remembered conversations of agents that are certainly gone. One that was seen since the
    /// start stays, as somebody may be reading it.
    pub(super) fn drop_gone_panels(&mut self) {
        for session in std::mem::take(&mut self.remembered) {
            let provider = self.fleet.provider(&session.machine.provider);
            let gone = match self.fleet.machine(&session.machine) {
                Some(machine) if machine.agent(&session.session).is_some() => continue,
                Some(machine) => machine.reach == Reach::Reached,
                None => provider.is_none_or(|one| one.state == ProviderState::Ready),
            };
            if gone {
                self.close_own_panel(&session);
            } else {
                self.remembered.insert(session);
            }
        }
    }
}

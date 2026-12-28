//! Going to panels, and moving, closing and remembering them.
use std::time::Instant;

use bcode_machines_ui_models::{ProviderState, Reach, SessionKey};
use bmux_tui::geometry::Point;
use bmux_tui_components::panel_layout::PanelEvent;

use super::{Focus, MachinesUi, Tone};
use crate::{
    keymap::Action,
    panels::{OWN_CONVERSATIONS, Pane, command},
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
            self.page = pane;
            self.focus = Focus::Detail;
        }
        self.follow_subject();
    }

    /// Bring this panel back, however it is hidden, and go there.
    pub(super) fn reveal(&mut self, pane: Pane) {
        self.panels.reveal(&pane);
        self.go_to(pane);
    }

    /// Take over the text and the request of whom the keys are for now.
    pub(super) fn follow_subject(&mut self) {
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
        let Some(command) = command(action) else {
            return;
        };
        let done = self.panels.layout.borrow_mut().command(command);
        if let Err(refusal) = done {
            self.say(refusal.message(), Tone::Refused, now);
        }
        self.follow_panels(now);
    }

    fn arrange_as_at_first(&mut self, now: Instant) {
        self.panels.reset();
        self.remembered.clear();
        self.keep_pages();
        self.page = Pane::Conversation;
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
                Focus::List | Focus::Filter => self.page.clone(),
                Focus::Detail | Focus::Composer => Pane::Machines,
            };
            return self.go_to(other);
        }
        let _ = self.panels.layout.borrow_mut().focus_next(forward);
        self.follow_focus();
    }

    /// Show the next tab: of the stack that is used, or of all panels where only one has room or
    /// that one stands alone.
    pub(super) fn step_tab(&mut self, forward: bool) {
        let open = self.panels.open();
        let single = self.was_single();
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
        if self.focus == Focus::List && !single {
            // The list keeps the keys, so that the same thing can be compared for each machine.
            let mut layout = self.panels.layout.borrow_mut();
            let _ = layout.reveal(&next);
            let _ = layout.focus(&Pane::Machines);
            drop(layout);
            self.page = next;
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
            self.mend_page();
            if self.focus == Focus::Composer {
                self.focus = Focus::Detail;
            }
        }
        self.keep_pages();
    }

    /// Use a panel that is there when the one that was used is closed.
    fn mend_page(&mut self) {
        let open = self.panels.open();
        if !open.contains(&self.page) {
            let shown = self.panels.in_front().into_iter();
            let mut shown = shown.chain(open);
            self.page = shown.next().unwrap_or(Pane::Conversation);
        }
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
        }
        if let Err(why) = self.panels.save() {
            let text = format!("The panels are not remembered: {why}");
            self.say(text, Tone::Failed, now);
        }
        !events.is_empty()
    }

    /// Give the panel under the pointer the keyboard.
    pub(super) fn go_to_point(&mut self, point: Point) {
        let under = self.placed.as_ref().and_then(|placed| {
            let mut panels = placed.panels.iter();
            panels.find(|one| one.rect.contains(point))
        });
        if let Some(pane) = under.map(|one| one.key.clone()) {
            self.go_to(pane);
        }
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

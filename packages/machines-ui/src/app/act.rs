//! Doing things: which are possible, asking for what they need, and following them.
use std::{
    cell::Cell,
    collections::BTreeSet,
    sync::Arc,
    time::{Duration, Instant},
};

use super::{Asked, Completion, Focus, MachinesUi, Response, Tone};
use crate::{
    form::typed,
    host::{Cancel, HostFuture, Outcome},
    keymap::{Action, Scope},
    live::Phase,
    modal::{Confirm, Deed, Menu, Modal, Offer, Own, PAUSE, Palette, Told},
    operation::{Operation, Sent},
    panels::Pane,
    rows::Target,
    section::Section,
};
use bcode_machines_ui_models::{
    Ability, Answer, AskKind, Command, Doing, Ending, Life, MachineKey, MachineStatus,
    ProviderState, ProviderStatus, QuestionAnswer, SessionKey,
};

/// How long something that was made is waited for in the list.
const LISTED: Duration = Duration::from_secs(60);

impl MachinesUi {
    /// Why an action cannot be done now.
    pub(crate) fn refusal(&self, action: Action) -> Option<String> {
        let machine = self.selected_machine();
        let agent = self.selected_agent();
        let reached = machine.is_some_and(Self::can_reach);
        let needs_running =
            || (self.those(Self::can_use).is_empty()).then_some("no running machine");
        let refusal = match action {
            Action::Allow | Action::Deny | Action::AllowAlways => {
                match self.ask().map(|ask| &ask.kind) {
                    Some(AskKind::Permission { can_remember, .. }) => {
                        (action == Action::AllowAlways && !can_remember).then_some("only this once")
                    }
                    Some(_) => Some("it asks a question"),
                    None => return Some(self.nothing_asked()),
                }
            }
            Action::WholeRequest => self.ask().is_none().then_some("nothing is asked"),
            Action::Message | Action::Write | Action::Open => {
                (!reached || agent.is_none()).then_some("no agent to reach")
            }
            Action::Interrupt => (!reached || agent.is_none_or(|agent| !agent.doing.is_busy()))
                .then_some("no agent works"),
            Action::Shell => (!machine.is_some_and(Self::can_use)).then_some("no running machine"),
            Action::GoOn => (self.those(Self::can_go_on).is_empty())
                .then_some("no machine that runs or is off for a usage limit"),
            Action::Task | Action::Sync | Action::Files => needs_running(),
            Action::Apply => needs_running().or_else(|| {
                matches!(&self.choices, Some(Ok(choices)) if choices.layers.is_empty())
                    .then_some("no layers are configured")
            }),
            Action::Create => return self.no_creation(),
            Action::Extend => return self.unable(Ability::Extend, "no running machine"),
            Action::Stop => return self.unable(Ability::Stop, "no running machine"),
            Action::Start => return self.unable(Ability::Start, "no stopped machine"),
            Action::Recover => return self.unable(Ability::Recover, "no machine that is on"),
            Action::Rename => return self.not_one(&[Ability::Rename]),
            Action::SaveSnapshot => return self.not_one(&[Ability::Snapshots]),
            Action::Notes => return self.not_one(&[Ability::Usage, Ability::Logs]),
            Action::DeleteSnapshot => (self.snapshots().is_empty()).then_some("no snapshots"),
            Action::Delete => self.aimed().is_empty().then_some("no machine"),
            Action::CancelOperation => self
                .operation_here()
                .map_or(Some("nothing is being done"), |operation| {
                    operation.ends().then_some("it is ending already")
                }),
            Action::Mark | Action::Details => self.selected.is_none().then_some("no machine"),
            Action::MarkAll | Action::NextWaiting => {
                self.fleet.machines.is_empty().then_some("no machine")
            }
            Action::BackFromSearch => match &self.search {
                Some((from, _)) if self.has_row(from) => None,
                Some(_) => Some("where it began is not shown now"),
                None => Some("nothing was searched for"),
            },
            Action::OwnPanel => self.panel_refusal(action),
            _ if action.scope() == Scope::Panels => self.panel_refusal(action),
            _ => None,
        };
        refusal.map(str::to_owned)
    }

    /// Why nothing can be answered, and where something is asked instead.
    fn nothing_asked(&self) -> String {
        let machine = self.selected_machine().filter(|one| Self::can_reach(one));
        let asks = machine.and_then(|one| one.agents.iter().find(|agent| !agent.asks.is_empty()));
        match (asks, self.keys.get(&Action::NextWaiting)) {
            (Some(agent), Some(key)) => {
                format!(
                    "this agent asks nothing, but \"{}\" does: {key}",
                    agent.title
                )
            }
            _ => "nothing is asked".to_owned(),
        }
    }

    /// Why none of these can be done with exactly the one machine that an action is for.
    fn not_one(&self, abilities: &[Ability]) -> Option<String> {
        let [machine] = self.aimed()[..] else {
            let several = !self.aimed().is_empty();
            let why = if several {
                "one machine at a time"
            } else {
                "no machine"
            };
            return Some(why.to_owned());
        };
        let refusals = abilities
            .iter()
            .map(|ability| self.fleet.refusal(&machine.key, *ability));
        let refusals: Option<Vec<_>> = refusals.collect();
        refusals?.last().map(|reason| (*reason).to_owned())
    }

    /// Why no machine can be made now, if none can.
    fn no_creation(&self) -> Option<String> {
        if matches!(self.live.phase(), Phase::Loading) {
            // Nothing is known of the providers yet.
            let what = self.live.state().waits_for();
            return Some(what.map_or_else(
                || "your machines are still being looked for".to_owned(),
                |what| format!("{what} does not answer yet"),
            ));
        }
        if let Some(why) = self.no_choices() {
            return Some(why);
        }
        let making = |one: &&ProviderStatus| one.abilities.refusal(Ability::Create).is_none();
        if (self.fleet.providers.iter().filter(making))
            .any(|provider| provider.state == ProviderState::Ready || provider.lacks_sign_in)
        {
            return None;
        }
        let only = match &self.fleet.providers[..] {
            [only] => only.abilities.refusal(Ability::Create),
            _ => None,
        };
        Some(only.unwrap_or("no provider is ready").to_owned())
    }

    /// Whether the state of a machine allows this at all.
    const fn fits(ability: Ability, machine: &MachineStatus) -> bool {
        match ability {
            Ability::Start => machine.life.is_off(),
            Ability::Stop => matches!(machine.life, Life::Running | Life::Starting),
            Ability::Extend => matches!(machine.life, Life::Running),
            Ability::Recover => !machine.life.is_off(),
            _ => false,
        }
    }

    /// Those of the machines an action is for with which it can be done now.
    pub(super) fn able(&self, ability: Ability) -> Vec<MachineKey> {
        self.those(|machine| {
            Self::fits(ability, machine) && self.fleet.refusal(&machine.key, ability).is_none()
        })
    }

    /// Why this can be done with none of the machines it is for. What a provider says comes before
    /// the state of the machine, since that will not change.
    fn unable(&self, ability: Ability, unfit: &str) -> Option<String> {
        if !self.able(ability).is_empty() {
            return None;
        }
        let aimed = self.aimed();
        let declared = aimed
            .iter()
            .find_map(|machine| self.fleet.refusal(&machine.key, ability));
        Some(declared.unwrap_or(unfit).to_owned())
    }

    /// The limit that the providers of these machines set, for a form.
    pub(super) fn limits(&self, keys: &[MachineKey], ability: Ability) -> Option<String> {
        let limits: BTreeSet<_> = keys
            .iter()
            .filter_map(|key| self.fleet.provider(&key.provider))
            .filter_map(|provider| provider.abilities.limits.get(&ability))
            .map(String::as_str)
            .collect();
        (!limits.is_empty()).then(|| limits.into_iter().collect::<Vec<_>>().join("; "))
    }

    /// The actions for the palette.
    pub(crate) fn offers(&self, palette: &Palette) -> Vec<Offer> {
        let query = typed(&palette.query).to_lowercase();
        let usual = Action::ALL
            .iter()
            .copied()
            .filter(|action| {
                // Moving around needs no menu.
                let moves = matches!(action.scope(), Scope::List | Scope::Detail | Scope::Form);
                self.section.has(action.scope())
                    && (!moves || matches!(action, Action::Mark | Action::MarkAll))
                    && self.belongs_in(palette.menu, *action)
            })
            .filter(|action| !matches!(action, Action::Palette | Action::Back))
            .map(|action| Offer {
                id: action.id(),
                title: action.description().to_owned(),
                refusal: self.refusal(action),
                deed: Deed::Usual(action),
            });
        let mut offers: Vec<_> = usual
            .chain(
                (palette.menu != Menu::Panels)
                    .then(|| self.own_offers(palette.menu == Menu::Possible))
                    .into_iter()
                    .flatten(),
            )
            .chain(
                (palette.menu == Menu::All)
                    .then(|| self.account_offers())
                    .into_iter()
                    .flatten(),
            )
            .filter(|offer| {
                let title = offer.title.to_lowercase();
                query.split_whitespace().all(|word| title.contains(word))
            })
            .filter(|offer| palette.menu == Menu::All || offer.refusal.is_none())
            .collect();
        // The very words that were typed come before titles that only have them somewhere.
        let phrase = query.trim();
        offers.sort_by_key(|offer| {
            let literal = offer.title.to_lowercase().contains(phrase);
            (offer.refusal.is_some(), !literal)
        });
        offers
    }

    /// Whether an action is to be found in this list. Going from panel to panel needs none.
    fn belongs_in(&self, menu: Menu, action: Action) -> bool {
        let goes = matches!(
            action,
            Action::NextTab
                | Action::PreviousTab
                | Action::NextPane
                | Action::PreviousPane
                | Action::FocusLeft
                | Action::FocusDown
                | Action::FocusUp
                | Action::FocusRight
                | Action::FocusNext
                | Action::FocusPrevious
                | Action::NextStacked
                | Action::PreviousStacked
        );
        let about_panels = action.scope() == Scope::Panels || action == Action::OwnPanel;
        match menu {
            Menu::All => !goes,
            Menu::Possible => !goes && action.scope() != Scope::Panels,
            Menu::Panels => {
                let shown = Pane::shown_by(action).is_some_and(|pane| {
                    let placed = self.placed.as_ref();
                    placed.is_some_and(|placed| placed.shows(&pane))
                });
                about_panels && !goes && !shown
            }
        }
    }

    /// What the providers declare themselves: for the machines an action is for, and in the
    /// palette of everything also what is about a provider as a whole.
    fn own_offers(&self, of_machines_only: bool) -> Vec<Offer> {
        let aimed = match self.section {
            Section::Machines => self.aimed(),
        };
        let mut offers = Vec::new();
        for provider in &self.fleet.providers {
            let machines: Vec<_> = aimed
                .iter()
                .filter(|machine| machine.key.provider == provider.id)
                .map(|machine| machine.key.clone())
                .collect();
            for action in &provider.abilities.actions {
                let fits = if action.of_machine {
                    !machines.is_empty()
                } else {
                    !of_machines_only
                };
                if !fits {
                    continue;
                }
                let more = if action.parameters.is_empty() {
                    ""
                } else {
                    "…"
                };
                offers.push(Offer {
                    id: format!("own.{}.{}", provider.id, action.id),
                    title: if action.of_machine {
                        format!("{}{more}", action.title)
                    } else {
                        format!("{}: {}{more}", provider.name, action.title)
                    },
                    refusal: match &provider.state {
                        ProviderState::Failing(_) => Some("its provider fails".to_owned()),
                        _ => None,
                    },
                    deed: Deed::Own(Own {
                        provider: provider.id.clone(),
                        action: action.clone(),
                        machines: if action.of_machine {
                            machines.clone()
                        } else {
                            Vec::new()
                        },
                    }),
                });
            }
        }
        offers
    }

    /// Whether an action is for what is selected or marked.
    pub(super) const fn is_aimed(action: Action) -> bool {
        match action {
            Action::Create
            | Action::OwnPanel
            | Action::DeleteSnapshot
            | Action::Credentials
            | Action::WholeRequest => false,
            Action::Write => true,
            _ => matches!(action.scope(), Scope::Machine | Scope::Answer),
        }
    }

    pub(super) fn refuse(&mut self, why: &str, now: Instant) {
        self.say(format!("Not possible: {why}"), Tone::Refused, now);
    }

    pub(crate) fn act(&mut self, action: Action, now: Instant) -> Response {
        // The key was meant for what was selected before. Where it is now was told.
        if Self::is_aimed(action) && self.was_moved(now) {
            return Response::REDRAW;
        }
        if let Some(refusal) = self.refusal(action) {
            // A key that is held still answers what was just answered, which is what to read now.
            if action.scope() == Scope::Answer
                && self.ask().is_none()
                && (self.toast.as_ref()).is_some_and(|toast| toast.tone == Tone::Done)
            {
                return Response::HANDLED;
            }
            // Moving around is no request that needs an answer.
            if !matches!(action, Action::Mark | Action::Details) {
                self.refuse(&refusal, now);
            }
            return Response::REDRAW;
        }
        match action {
            Action::Allow => self.answer(&Answer::Allow { remember: false }, now),
            Action::AllowAlways => self.answer(&Answer::Allow { remember: true }, now),
            Action::Deny => self.answer(&Answer::Deny, now),
            Action::Message | Action::Write => {
                if !self.uses_own() {
                    self.use_page(Pane::Conversation);
                }
                self.begin_text();
            }
            Action::OwnPanel => self.open_own_panel(now),
            Action::WholeRequest => self.show_whole(),
            Action::Open => {
                if let Some(session) = self.session() {
                    let opened = self.host.open_session(session);
                    self.leave_for(opened);
                }
            }
            Action::Shell => {
                if let Some(machine) = self.selected_machine() {
                    let opened = self.host.open_shell(machine.key.clone());
                    self.leave_for(opened);
                }
            }
            Action::Interrupt => {
                if let Some(session) = self.session() {
                    self.give(Command::Interrupt { session }, now);
                }
            }
            Action::GoOn => {
                for machine in self.those(Self::can_go_on) {
                    self.give(Command::GoOn { machine }, now);
                }
            }
            Action::Sync => {
                let keys = self.those(Self::can_use);
                let title = format!("Send your settings to {}?", self.names(&keys));
                let commands = (keys.into_iter())
                    .map(|machine| Command::Sync { machine })
                    .collect();
                self.give_or_replace(title, commands, now);
            }
            Action::Create
            | Action::Task
            | Action::Extend
            | Action::Start
            | Action::Apply
            | Action::Rename
            | Action::Files
            | Action::SaveSnapshot
            | Action::DeleteSnapshot => self.open_form(action),
            Action::Recover => self.end(Ending::Recover, &self.able(Ability::Recover), now),
            Action::Notes => self.look_up_notes(),
            Action::Credentials => self.look_up_credentials(now),
            Action::Stop => self.end(Ending::Stop, &self.able(Ability::Stop), now),
            Action::Delete => self.end(Ending::Delete, &self.those(|_| true), now),
            Action::CancelOperation => {
                if let Some(id) = self.operation_here().map(|operation| operation.id) {
                    self.end_operation(id, now);
                }
            }
            Action::Refresh => {
                self.host.refresh(true);
                self.look_up_choices();
                self.say("Looking again…", Tone::Note, now);
            }
            Action::Palette => self.open_palette(Menu::All, false),
            Action::Help => self.show(Modal::Help(Cell::default())),
            Action::Quit => return self.quit(now),
            _ if action.scope() == Scope::Panels => self.arrange_panels(action, now),
            _ => self.navigate(action, now),
        }
        Response::REDRAW
    }

    /// Show these actions. They are for the selected machine `alone`, or for the marked ones where
    /// there are any.
    pub(super) fn open_palette(&mut self, menu: Menu, alone: bool) {
        self.alone = alone;
        let palette = Palette::new(self.those(|_| true), menu, alone);
        self.show(Modal::Palette(Box::new(palette)));
        self.choose_first();
    }

    /// Leave, once the user knows what is still being done.
    fn quit(&mut self, now: Instant) -> Response {
        if !self.operations.iter().any(Operation::is_under_way) {
            return Response::EXIT;
        }
        let mut confirm = Confirm::new(
            0,
            "Close the panel?".to_owned(),
            "This is still being done. It goes on without the panel until it is finished.",
            Vec::new(),
            "Finish in background",
            Vec::new(),
        );
        confirm.leaves = true;
        confirm.note_known(now);
        self.show(Modal::Confirm(confirm));
        Response::REDRAW
    }

    /// Give what is asked the place of everything below it, or no longer.
    fn show_whole(&mut self) {
        self.whole = match self.ask().map(|ask| ask.id.clone()) {
            Some(ask) if self.whole.as_ref() != Some(&ask) => Some(ask),
            _ => None,
        };
        // There the keys scroll it.
        self.go_to(self.request_panel());
    }

    /// Keys of the machines that an action is for and that it can be done with.
    pub(super) fn those(&self, possible: impl Fn(&MachineStatus) -> bool) -> Vec<MachineKey> {
        self.aimed()
            .into_iter()
            .filter(|machine| possible(machine))
            .map(|machine| machine.key.clone())
            .collect()
    }

    pub(super) fn name_of(&self, command: &Command) -> String {
        if let Command::Create(new) = command {
            return new.name.clone();
        }
        if let Command::Revoke { name, .. } = command {
            return name.clone();
        }
        if let Some(provider) = command.provider() {
            let name = self.fleet.provider(provider).map(|one| one.name.clone());
            return name.unwrap_or_else(|| provider.to_owned());
        }
        command
            .machine()
            .and_then(|key| self.fleet.machine(key))
            .map_or_else(String::new, |machine| machine.name.clone())
    }

    /// Have the host carry out a command, and follow it on its row.
    pub(crate) fn give(&mut self, given: Command, now: Instant) {
        let (command, _) = given.clone().plain();
        // A new attempt takes the place of one that failed.
        let is_followed = |before: &Operation| {
            !before.runs()
                && before.machine() == command.machine()
                && std::mem::discriminant(&before.command) == std::mem::discriminant(&command)
        };
        let (failed, others): (Vec<_>, _) =
            (self.operations.drain(..)).partition(|before| is_followed(before));
        self.operations = others;
        let again = self.work.as_ref().and_then(|work| work.operation);
        for before in failed.iter().filter(|before| Some(before.id) != again) {
            // This one is for something else.
            self.keep_task(before);
        }
        let id = self.next_operation;
        self.next_operation += 1;
        let (cancel, cancelled) = Cancel::channel();
        let sender = self.completions.0.clone();
        let progress = {
            let sender = sender.clone();
            let host = Arc::downgrade(&self.host);
            Arc::new(move |step| {
                let _ = sender.send(Completion::Step(id, step));
                if let Some(host) = host.upgrade() {
                    host.request_redraw();
                }
            })
        };
        let work = self.host.carry_out(given, progress, cancelled);
        let host = Arc::clone(&self.host);
        self.host.spawn(Box::pin(async move {
            let _ = sender.send(Completion::Done(id, work.await));
            host.request_redraw();
        }));
        self.operations.push(Operation {
            id,
            name: self.name_of(&command),
            command,
            step: None,
            started: now,
            failure: None,
            cancel: Some(cancel),
            enters: false,
            outcome: None,
        });
        self.arrange();
    }

    /// The newest operation of the selected row.
    pub(crate) fn operation_here(&self) -> Option<&Operation> {
        let selected = &self.subject()?;
        self.operations.iter().rev().find(|operation| {
            matches!(selected, Target::New(id) if *id == operation.id)
                || self
                    .selected_machine()
                    .is_some_and(|machine| operation.is_about(machine))
        })
    }

    /// Cancel an operation, or forget one that failed.
    pub(crate) fn end_operation(&mut self, id: u64, now: Instant) {
        let Some(at) = self.operations.iter().position(|one| one.id == id) else {
            return;
        };
        if self.operations[at].is_under_way() {
            let Some(cancel) = self.operations[at].cancel.take() else {
                return;
            };
            let _ = cancel.send(());
            self.operations[at].step = Some("cancelling".to_owned());
            let text = format!("Cancelling at {}…", self.operations[at].name);
            self.say(text, Tone::Note, now);
        } else {
            let operation = self.operations.remove(at);
            if operation.failure.is_some() {
                self.keep_task(&operation);
            }
            self.arrange();
        }
    }

    /// Wait until the user comes back from something that has the terminal.
    pub(super) fn leave_for(&self, opened: HostFuture<Option<String>>) {
        let sender = self.completions.0.clone();
        let host = Arc::clone(&self.host);
        self.host.spawn(Box::pin(async move {
            let _ = sender.send(Completion::Returned(opened.await));
            host.refresh(false);
            host.request_redraw();
        }));
    }

    /// Follow what can be chosen from now on. What is known stays until something comes.
    pub(super) fn look_up_choices(&mut self) {
        self.choices_feed.subscribe(self.host.subscribe_choices());
    }

    pub(super) fn complete(&mut self, completion: Completion, now: Instant) {
        match completion {
            Completion::Step(id, step) => {
                if let Some(operation) = self.operations.iter_mut().find(|one| one.id == id)
                    && operation.cancel.is_some()
                {
                    operation.step = Some(step);
                }
            }
            Completion::Done(id, result) => self.finish(id, result, now),
            Completion::Returned(Ok(None)) => {}
            Completion::Returned(Ok(Some(text))) => self.say(text, Tone::Done, now),
            Completion::Returned(Err(error)) => self.say(error.message, Tone::Failed, now),
            Completion::Notes(key, result) => {
                if let Some(Modal::Notes(view)) = &mut self.modal
                    && view.machine == key
                {
                    view.notes = Some(result.map_err(|error| error.message));
                }
            }
            Completion::Credentials(result) => self.show_credentials(result, now),
            Completion::Losses(question, key, result) => {
                self.take_losses(question, &key, result, now);
            }
        }
    }

    /// Show the result of ending a credential, which names machines and pages, and does not fit in
    /// one line. Whoever does something else by now keeps that.
    fn show_ended(&mut self, command: &Command, text: &str, failed: bool) {
        let Command::Revoke { name, .. } = command else {
            return;
        };
        if self.modal.is_none() && !matches!(self.focus, Focus::Composer | Focus::Filter) {
            self.show(Modal::Told(Told {
                title: name.clone(),
                text: text.to_owned(),
                failed,
                scroll: Cell::default(),
            }));
        }
    }

    /// Whether the list shows what this made, so that the user can be led there: its machine, and
    /// its session, unless that opens at once and outside the panel.
    fn is_listed(&self, operation: &Operation, outcome: &Outcome) -> bool {
        let opens = self.host.can_open() && self.looks_at(operation);
        let shows = |made: &MachineStatus| {
            (outcome.session.as_ref()).is_none_or(|session| opens || made.agent(session).is_some())
        };
        let mut machines = self.fleet.machines.iter();
        machines.any(|made| operation.is_about(made) && shows(made))
    }

    /// Go on with what was only waiting to be listed, or stop waiting for that.
    pub(super) fn finish_listed(&mut self, now: Instant) {
        let ready: Vec<_> = (self.operations.iter())
            .filter_map(|one| {
                let (outcome, since) = one.outcome.as_ref()?;
                let listed = self.is_listed(one, outcome);
                let over = now.saturating_duration_since(*since) >= LISTED;
                (listed || over).then(|| (one.id, outcome.clone(), listed))
            })
            .collect();
        for (id, outcome, listed) in ready {
            if listed {
                self.finish(id, Ok(outcome), now);
                continue;
            }
            let Some(at) = self.operations.iter().position(|one| one.id == id) else {
                continue;
            };
            let name = self.operations.remove(at).name;
            let look = self.keys.get(&Action::Refresh);
            let look = look.map_or_else(String::new, |key| format!(". {key} looks again"));
            let text = format!("{name}: it is ready, but the list does not show it yet{look}");
            self.say(text, Tone::Note, now);
            self.arrange();
        }
    }

    fn finish(&mut self, id: u64, result: Result<Outcome, crate::HostError>, now: Instant) {
        let Some(at) = self.operations.iter().position(|one| one.id == id) else {
            return;
        };
        if result.is_err() {
            // It is offered again where it was written.
            self.sent.retain(|one| one.operation != id);
        } else if let Some(sent) = self.sent.iter_mut().find(|one| one.operation == id) {
            sent.arrived = Some(now);
        }
        match result {
            Ok(outcome)
                if self.operations[at].enters
                    && !self.is_listed(&self.operations[at], &outcome) =>
            {
                // It goes on once that is listed.
                self.operations[at].step = Some("it is ready".to_owned());
                self.operations[at].outcome = Some((outcome, now));
            }
            Ok(outcome) => {
                let waits = self.looks_at(&self.operations[at]);
                let operation = self.operations.remove(at);
                if let Command::Create(new) = &operation.command
                    && self.selected == Some(Target::New(id))
                    && let Some(machine) =
                        self.fleet.machines.iter().find(|one| one.name == new.name)
                {
                    self.selected = Some(Target::Machine(machine.key.clone()));
                }
                if matches!(
                    operation.command,
                    Command::SaveSnapshot { .. } | Command::DeleteSnapshot { .. }
                ) {
                    self.look_up_choices();
                }
                if operation.enters {
                    self.enter(&operation, &outcome, waits, now);
                    self.host.refresh(false);
                    return self.arrange();
                }
                let done = outcome
                    .text
                    .unwrap_or_else(|| operation.command.done().to_owned());
                let next = match &operation.command {
                    Command::Answer { session, .. } => self.next_request(session),
                    _ => "",
                };
                self.show_ended(&operation.command, &done, false);
                self.say(format!("{}: {done}{next}", operation.name), Tone::Done, now);
            }
            // Whoever does it may have done it before it was told.
            Err(_) if self.operations[at].ends() => {
                let operation = self.operations.remove(at);
                self.take_back(&operation.command, id);
                self.keep_task(&operation);
                let rest = if matches!(operation.command, Command::Create(_)) {
                    ". What was made so far is still there"
                } else {
                    ""
                };
                self.say(
                    format!(
                        "{}: stopped waiting. It may still happen{rest}",
                        operation.name
                    ),
                    Tone::Note,
                    now,
                );
            }
            Err(error) => {
                let operation = &mut self.operations[at];
                operation.failure = Some(error.message.clone());
                operation.cancel = None;
                let mut text = format!("{}: {}", operation.name, operation.text());
                let command = operation.command.clone();
                self.take_back(&command, id);
                if let Command::Message { session, .. } = &command {
                    text.push_str(if self.waits_returned(session) {
                        ". What you wrote is there again after your answer"
                    } else {
                        ". What you wrote is still there"
                    });
                }
                self.show_ended(&command, &error.message, true);
                self.say(text, Tone::Failed, now);
            }
        }
        self.host.refresh(false);
        self.arrange();
    }

    /// Forget messages that their conversation has now, or could have by now: one that arrived may wait
    /// for as long as its agent is busy with something else.
    pub(super) fn leave_out_said(&mut self, now: Instant) {
        let (talks, fleet) = (&self.talks, &self.fleet);
        let waits = |session: &SessionKey| {
            let machine = fleet.machine(&session.machine);
            let agent = machine.and_then(|machine| machine.agent(&session.session));
            agent.is_some_and(|agent| {
                agent.doing.is_busy() || matches!(agent.doing, Doing::Limited | Doing::Unknown)
            })
        };
        self.sent.retain_mut(|one| {
            if one.arrived.is_some() && waits(&one.session) {
                one.arrived = Some(now);
            }
            let over = (one.arrived).is_some_and(|at| now.saturating_duration_since(at) >= LISTED);
            let said = talks.said(&one.session, &one.text);
            !over && !said.is_some_and(|said| one.is(said))
        });
    }

    /// Ask again, and offer again what was written, when it did not arrive.
    fn take_back(&mut self, command: &Command, id: u64) {
        match command {
            Command::Answer { ask, .. } => {
                self.answered.remove(ask);
                if let Some(snapshot) = self.live.snapshot() {
                    self.fleet = snapshot.clone();
                    self.leave_out_answered();
                }
            }
            Command::Message { session, text } => {
                let answers = self.may_answer(session);
                let returned = self.returned.entry(session.clone()).or_default();
                returned.waiting.insert(id, text.clone());
                if answers {
                    return;
                }
                if self.followed.as_ref() == Some(session) {
                    let text = returned.offer(&typed(&self.composer));
                    self.composer = crate::form::text_state(&text);
                } else {
                    let since = self.drafts.get(session).map_or("", |text| text);
                    let text = returned.offer(since);
                    self.drafts.insert(session.clone(), text);
                    self.lay_out_texts();
                }
            }
            _ => {}
        }
    }

    /// Whether what is written for this session may be the answer to a question.
    fn may_answer(&self, session: &SessionKey) -> bool {
        if self.followed.as_ref() == Some(session) {
            let writes = self.focus == Focus::Composer && self.writes.is_some();
            return writes || self.answered_by_text().is_some();
        }
        let machine = self.fleet.machine(&session.machine);
        let agent = machine.and_then(|machine| machine.agent(&session.session));
        agent.is_some_and(|agent| !agent.asks.is_empty())
    }

    /// Whether a message to this session did not arrive and is kept apart from an answer.
    fn waits_returned(&self, session: &SessionKey) -> bool {
        (self.returned.get(session)).is_some_and(|returned| !returned.waiting.is_empty())
    }

    /// Offer the messages again that were kept apart from an answer, once that is given.
    pub(super) fn offer_returned(&mut self) {
        let Some(session) = self.followed.clone() else {
            return;
        };
        if self.waits_returned(&session)
            && !self.may_answer(&session)
            && typed(&self.composer).trim().is_empty()
            && let Some(returned) = self.returned.get_mut(&session)
        {
            self.composer = crate::form::text_state(&returned.offer(""));
        }
    }

    /// Whether an answer would now go to something that nobody can have read. Where the request is
    /// not on the screen, this shows it.
    fn answers_too_soon(&mut self, now: Instant) -> bool {
        let Some(asking) = self.asking() else {
            return true;
        };
        if self.is_read(now) {
            return false;
        }
        // Otherwise it is about to be shown or read, which its buttons tell.
        let shown = self.asked.as_ref().map(|(asked, _)| asked);
        if !self.unpainted && shown != Some(&asking) {
            if !self.uses_own() && self.bearer().is_none() {
                self.reveal(self.request_panel());
                self.say("Read it before you answer", Tone::Note, now);
            } else {
                self.refuse("the request is not on the screen yet", now);
            }
        }
        true
    }

    /// What to say after an answer when the agent asks for something else too.
    fn next_request(&self, session: &SessionKey) -> &'static str {
        let machine = self.fleet.machine(&session.machine);
        let agent = machine.and_then(|machine| machine.agent(&session.session));
        if agent.is_some_and(|agent| !agent.asks.is_empty())
            || machine.is_some_and(|machine| !machine.asks.is_empty())
        {
            ". Next request"
        } else {
            ""
        }
    }

    /// Answer what the selected agent asks.
    pub(crate) fn answer(&mut self, answer: &Answer, now: Instant) {
        if self.answers_too_soon(now) {
            return;
        }
        self.give_answer(answer, now);
    }

    fn give_answer(&mut self, answer: &Answer, now: Instant) {
        let (Some(session), Some(ask)) = (self.asker(), self.ask().map(|ask| ask.id.clone()))
        else {
            return;
        };
        self.answered.insert(ask.clone());
        self.leave_out_answered();
        let next = self.next_request(&session);
        self.give(
            Command::Answer {
                session,
                ask,
                answer: answer.clone(),
            },
            now,
        );
        let done = match answer {
            Answer::Allow { remember: false } => "Allowed",
            Answer::Allow { remember: true } => "Allowed from now on",
            Answer::Deny => "Denied",
            Answer::Questions { .. } => "Answered",
        };
        self.say(format!("{done}{next}"), Tone::Done, now);
    }

    fn answer_all(&mut self, answers: Option<Vec<QuestionAnswer>>, now: Instant) {
        if let Some(answers) = answers {
            self.give_answer(&Answer::Questions { answers }, now);
        }
    }

    /// Choose an option of the question that is asked.
    pub(crate) fn choose_option(&mut self, option: usize, now: Instant) {
        if !self.answers_too_soon(now)
            && let Some(ask) = self.ask().cloned()
        {
            let answers = self.draft.choose(&ask, option);
            self.answer_all(answers, now);
        }
    }

    /// Answer with the options that are marked.
    pub(crate) fn choose_marked(&mut self, now: Instant) {
        if !self.answers_too_soon(now)
            && let Some(ask) = self.ask().cloned()
        {
            let answers = self.draft.choose_marked(&ask);
            self.answer_all(answers, now);
        }
    }

    /// Whether what is written answers a question instead of being a message.
    pub(crate) fn writes_answer(&self) -> bool {
        self.ask()
            .and_then(|ask| self.draft.question(ask))
            .is_some_and(|question| question.free)
    }

    /// The question that a text would answer now.
    fn answered_by_text(&self) -> Option<Asked> {
        self.asking().filter(|_| self.writes_answer())
    }

    /// Write to the agent that is shown, which stays the same until the text is left.
    pub(super) fn begin_text(&mut self) {
        let _ = self.panels.layout.borrow_mut().reveal(&self.page);
        self.focus = Focus::Composer;
        self.follow_subject();
        self.writes = self.answered_by_text();
        self.told = None;
    }

    /// Send what was written, to what it was written for.
    pub(crate) fn send(&mut self, now: Instant) {
        let text = typed(&self.composer).trim().to_owned();
        if text.is_empty() {
            return;
        }
        let refusal = self.refusal(Action::Message);
        if let Some(session) = self.session().filter(|_| refusal.is_none()) {
            let answers = self.answered_by_text();
            if answers != self.writes {
                let text = match (&answers, &self.writes) {
                    (None, _) => "That is not asked any more. Again, and it goes as a message",
                    (_, None) => "It asks something now. Again, and this answers it",
                    _ => "It asks something else now. Again, and this answers that",
                };
                self.writes = answers;
                self.told = Some(now);
                self.say(text, Tone::Refused, now);
                return;
            }
            // The key may have been pressed before that could be read.
            if (self.told).is_some_and(|told| now.saturating_duration_since(told) < PAUSE) {
                return;
            }
            if answers.is_some() {
                if self.answers_too_soon(now) {
                    return;
                }
                self.composer = crate::form::text_state("");
                if let Some(ask) = self.ask().cloned() {
                    let answers = self.draft.write(&ask, text);
                    self.answer_all(answers, now);
                }
                self.writes = self.answered_by_text();
            } else {
                self.composer = crate::form::text_state("");
                let sent = Sent {
                    session: session.clone(),
                    text: text.clone(),
                    before: self.talks.said(&session, &text),
                    at: self.host.now(),
                    operation: self.next_operation,
                    arrived: None,
                };
                self.sent.push(sent);
                self.give(Command::Message { session, text }, now);
            }
            if let Some(page) = self.pages.get(&self.page) {
                page.begin(&self.page);
            }
        } else {
            let why = "the agent cannot be reached now. What you wrote stays here";
            self.refuse(why, now);
        }
    }

    pub(super) fn give_all(&mut self, commands: Vec<Command>, now: Instant) {
        // Marks end with an action on them, and stay when one was for something else.
        let marked =
            |command: &Command| (command.machine()).is_some_and(|key| self.marked.contains(key));
        if commands.iter().any(marked) {
            self.marked.clear();
        }
        let alone = commands.len() == 1;
        for command in commands {
            let plain = command.clone().plain().0;
            // It has a row of its own.
            let is_new = matches!(plain, Command::Create(_));
            self.give(command, now);
            if let Some(given) = self.operations.last_mut().filter(|_| alone) {
                given.enters = is_new || matches!(plain, Command::Task { .. });
                let enters = given.enters;
                if enters && let Some(begun) = self.work.take() {
                    // The one that failed is done again by this.
                    self.operations
                        .retain(|one| Some(one.id) != begun.operation);
                }
                if let Command::Task { machine, .. } = plain {
                    // Its details show how far that is.
                    self.turn_to_selection();
                    self.selected = Some(Target::Machine(machine));
                    self.reveal.set(true);
                    self.arrange();
                }
            }
            if is_new {
                self.selected = Some(Target::New(self.next_operation - 1));
                self.focus = Focus::List;
                self.reveal.set(true);
                self.arrange();
            }
        }
    }

    /// Which machines an action would be for now, with how many of them the list does not show.
    pub(crate) fn aim(&self) -> String {
        if self.marked.is_empty() || self.alone {
            let aimed = self.those(|_| true);
            return if aimed.is_empty() {
                String::new()
            } else {
                self.names(&aimed)
            };
        }
        let text = format!(
            "{} marked {}",
            self.marked.len(),
            if self.marked.len() == 1 {
                "machine"
            } else {
                "machines"
            }
        );
        match self.hidden_marks() {
            0 => text,
            hidden => format!("{text}, {hidden} not shown"),
        }
    }

    /// How many marked machines have no row now.
    pub(crate) fn hidden_marks(&self) -> usize {
        let shown = |key: &&MachineKey| self.has_row(&Target::Machine((*key).clone()));
        self.marked.len() - self.marked.iter().filter(shown).count()
    }

    /// Whether this is in the list now.
    pub(super) fn has_row(&self, target: &Target) -> bool {
        let mut rows = self.rows.iter();
        rows.any(|row| row.target(&self.fleet).as_ref() == Some(target))
    }
}

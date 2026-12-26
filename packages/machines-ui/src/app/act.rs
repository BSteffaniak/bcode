//! Doing things: which are possible, asking for what they need, and following them.
use std::{cell::Cell, collections::BTreeSet, sync::Arc, time::Instant};

use bcode_machines_ui_models::{
    Ability, Answer, AskKind, Command, Life, MachineKey, MachineStatus, ProviderState,
    ProviderStatus, QuestionAnswer,
};
use tokio::sync::oneshot;

use super::{Completion, Focus, MachinesUi, Response, Tab};
use crate::{
    form::typed,
    host::HostFuture,
    keymap::Action,
    modal::{Confirm, ConfirmItem, Deed, Losses, Modal, Offer, Own, Palette},
    operation::Operation,
    rows::Target,
    text,
};

impl MachinesUi {
    /// Why an action cannot be done now.
    pub(crate) fn refusal(&self, action: Action) -> Option<String> {
        let machine = self.selected_machine();
        let agent = self.selected_agent();
        let reached = machine.is_some_and(Self::can_reach);
        let needs_running =
            || (self.those(Self::can_reach).is_empty()).then_some("no running machine");
        let refusal = match action {
            Action::Allow | Action::Deny | Action::AllowAlways => {
                match self.ask().map(|ask| &ask.kind) {
                    Some(AskKind::Permission { can_remember, .. }) => {
                        (action == Action::AllowAlways && !can_remember).then_some("only this once")
                    }
                    Some(_) => Some("it asks a question"),
                    None => Some("nothing is asked"),
                }
            }
            Action::Message | Action::Write | Action::Open => {
                (!reached || agent.is_none()).then_some("no agent to reach")
            }
            Action::Interrupt => (!reached || agent.is_none_or(|agent| !agent.doing.is_busy()))
                .then_some("no agent works"),
            Action::Shell => (!reached).then_some("no running machine"),
            Action::Task | Action::Sync => needs_running(),
            Action::Apply => needs_running().or_else(|| {
                matches!(&self.choices, Some(Ok(choices)) if choices.layers.is_empty())
                    .then_some("no layers are configured")
            }),
            Action::Create => return self.no_creation(),
            Action::Extend => return self.unable(Ability::Extend, "no running machine"),
            Action::Stop => return self.unable(Ability::Stop, "no running machine"),
            Action::Start => return self.unable(Ability::Start, "no stopped machine"),
            Action::Delete => self.aimed().is_empty().then_some("no machine"),
            Action::CancelOperation => self
                .operation_here()
                .is_none()
                .then_some("nothing is being done"),
            Action::Mark | Action::Details => self.selected.is_none().then_some("no machine"),
            Action::MarkAll | Action::NextWaiting => {
                self.fleet.machines.is_empty().then_some("no machine")
            }
            _ => None,
        };
        refusal.map(str::to_owned)
    }

    /// Why no machine can be made now, if none can.
    fn no_creation(&self) -> Option<String> {
        let making = |one: &&ProviderStatus| one.abilities.refusal(Ability::Create).is_none();
        if (self.fleet.providers.iter().filter(making))
            .any(|provider| provider.state == ProviderState::Ready)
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
            Ability::Create => false,
            Ability::Start => matches!(machine.life, Life::Stopped),
            Ability::Stop => matches!(machine.life, Life::Running | Life::Starting),
            Ability::Extend => matches!(machine.life, Life::Running),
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
                use crate::keymap::Scope;
                matches!(
                    action.scope(),
                    Scope::Answer | Scope::Machine | Scope::Global
                ) || matches!(action, Action::Mark | Action::MarkAll)
            })
            .filter(|action| !matches!(action, Action::Palette | Action::Back))
            .map(|action| Offer {
                id: action.id(),
                title: action.description().to_owned(),
                refusal: self.refusal(action),
                deed: Deed::Usual(action),
            });
        let mut offers: Vec<_> = usual
            .chain(self.own_offers(palette.possible_only))
            .filter(|offer| {
                let title = offer.title.to_lowercase();
                query.split_whitespace().all(|word| title.contains(word))
            })
            .filter(|offer| !palette.possible_only || offer.refusal.is_none())
            .collect();
        offers.sort_by_key(|offer| offer.refusal.is_some());
        offers
    }

    /// What the providers declare themselves: for the machines an action is for, and in the
    /// palette of everything also what is about a provider as a whole.
    fn own_offers(&self, of_machines_only: bool) -> Vec<Offer> {
        let aimed = self.aimed();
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

    pub(crate) fn act(&mut self, action: Action, now: Instant) -> Response {
        if let Some(refusal) = self.refusal(action) {
            // Moving around is no request that needs an answer.
            if !matches!(action, Action::Mark | Action::Details) {
                self.say(format!("Not possible: {refusal}"), false, now);
            }
            return Response::REDRAW;
        }
        match action {
            Action::Allow => self.answer(&Answer::Allow { remember: false }, now),
            Action::AllowAlways => self.answer(&Answer::Allow { remember: true }, now),
            Action::Deny => self.answer(&Answer::Deny, now),
            Action::Message | Action::Write => {
                self.tab = Tab::Conversation;
                self.focus = Focus::Composer;
            }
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
            Action::Sync => {
                let commands = self
                    .those(Self::can_reach)
                    .into_iter()
                    .map(|machine| Command::Sync { machine })
                    .collect();
                self.give_all(commands, now);
            }
            Action::Create | Action::Task | Action::Extend | Action::Start | Action::Apply => {
                self.open_form(action);
            }
            Action::Stop => self.confirm_stop(now),
            Action::Delete => self.confirm_delete(),
            Action::CancelOperation => {
                if let Some(id) = self.operation_here().map(|operation| operation.id) {
                    self.end_operation(id, now);
                }
            }
            Action::Refresh => {
                self.host.refresh();
                self.look_up_choices();
                self.say("Looking again…", false, now);
            }
            Action::Palette => self.modal = Some(Modal::Palette(Box::new(Palette::new(false)))),
            Action::Help => self.modal = Some(Modal::Help(Cell::default())),
            Action::Quit => {
                return Response {
                    exit: true,
                    ..Response::HANDLED
                };
            }
            _ => self.navigate(action),
        }
        Response::REDRAW
    }

    /// Keys of the machines that an action is for and that it can be done with.
    pub(super) fn those(&self, possible: impl Fn(&MachineStatus) -> bool) -> Vec<MachineKey> {
        self.aimed()
            .into_iter()
            .filter(|machine| possible(machine))
            .map(|machine| machine.key.clone())
            .collect()
    }

    fn name_of(&self, command: &Command) -> String {
        if let Command::Create(new) = command {
            return new.name.clone();
        }
        command
            .machine()
            .and_then(|key| self.fleet.machine(key))
            .map_or_else(String::new, |machine| machine.name.clone())
    }

    /// Have the host carry out a command, and follow it on its row.
    pub(crate) fn give(&mut self, command: Command, now: Instant) {
        // A new attempt takes the place of one that failed.
        self.operations.retain(|before| {
            before.runs()
                || before.machine() != command.machine()
                || std::mem::discriminant(&before.command) != std::mem::discriminant(&command)
        });
        let id = self.next_operation;
        self.next_operation += 1;
        let (cancel, cancelled) = oneshot::channel::<()>();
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
        let work = self.host.carry_out(command.clone(), progress);
        let host = Arc::clone(&self.host);
        self.host.spawn(Box::pin(async move {
            let completion = tokio::select! {
                result = work => Completion::Done(id, result),
                _ = cancelled => Completion::Cancelled(id),
            };
            let _ = sender.send(completion);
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
        });
        self.arrange();
    }

    /// The newest operation of the selected row.
    pub(crate) fn operation_here(&self) -> Option<&Operation> {
        let selected = self.selected.as_ref()?;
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
        if self.operations[at].runs() {
            if let Some(cancel) = self.operations[at].cancel.take() {
                let _ = cancel.send(());
            }
            self.operations[at].step = Some("cancelling".to_owned());
            self.say(
                format!("Cancelling at {}…", self.operations[at].name),
                false,
                now,
            );
        } else {
            self.operations.remove(at);
            self.arrange();
        }
    }

    /// Wait until the user comes back from something that has the terminal.
    fn leave_for(&self, opened: HostFuture<Option<String>>) {
        let sender = self.completions.0.clone();
        let host = Arc::clone(&self.host);
        self.host.spawn(Box::pin(async move {
            let _ = sender.send(Completion::Returned(opened.await));
            host.refresh();
            host.request_redraw();
        }));
    }

    pub(super) fn look_up_choices(&self) {
        let choices = self.host.choices();
        let sender = self.completions.0.clone();
        let host = Arc::clone(&self.host);
        self.host.spawn(Box::pin(async move {
            let _ = sender.send(Completion::Choices(choices.await));
            host.request_redraw();
        }));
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
            Completion::Cancelled(id) => {
                if let Some(at) = self.operations.iter().position(|one| one.id == id) {
                    let operation = self.operations.remove(at);
                    self.take_back(&operation);
                    let half = matches!(operation.command, Command::Create(_));
                    self.say(
                        if half {
                            format!(
                                "{}: cancelled. What was made so far is still there",
                                operation.name
                            )
                        } else {
                            format!("{}: cancelled", operation.name)
                        },
                        false,
                        now,
                    );
                    self.host.refresh();
                    self.arrange();
                }
            }
            Completion::Returned(Ok(None)) => {}
            Completion::Returned(Ok(Some(text))) => self.say(text, false, now),
            Completion::Returned(Err(error)) => self.say(error.message, true, now),
            Completion::Choices(choices) => {
                self.choices = Some(choices.map_err(|error| error.message));
            }
            Completion::Losses(key, result) => {
                if let Some(Modal::Confirm(confirm)) = &mut self.modal
                    && let Some(item) = confirm.items.iter_mut().find(|item| item.machine == key)
                {
                    item.losses = match result {
                        Ok(lines) => Losses::Known(lines),
                        Err(error) => Losses::Unknown(error.message),
                    };
                }
            }
        }
    }

    fn finish(&mut self, id: u64, result: Result<Option<String>, crate::HostError>, now: Instant) {
        let Some(at) = self.operations.iter().position(|one| one.id == id) else {
            return;
        };
        match result {
            Ok(text) => {
                let operation = self.operations.remove(at);
                if let Command::Create(new) = &operation.command
                    && self.selected == Some(Target::New(id))
                    && let Some(machine) =
                        self.fleet.machines.iter().find(|one| one.name == new.name)
                {
                    self.selected = Some(Target::Machine(machine.key.clone()));
                }
                let done = text.unwrap_or_else(|| operation.command.done().to_owned());
                self.say(format!("{}: {done}", operation.name), false, now);
            }
            Err(error) => {
                let operation = &mut self.operations[at];
                operation.failure = Some(error.message);
                operation.cancel = None;
                let text = format!("{}: {}", operation.name, operation.text());
                let command = operation.command.clone();
                self.take_back_command(&command);
                self.say(text, true, now);
            }
        }
        self.host.refresh();
        self.arrange();
    }

    fn take_back(&mut self, operation: &Operation) {
        self.take_back_command(&operation.command);
    }

    /// Ask again, and offer again what was written, when it did not arrive.
    fn take_back_command(&mut self, command: &Command) {
        match command {
            Command::Answer { ask, .. } => {
                self.answered.remove(ask);
                self.take_fleet();
            }
            Command::Message { session, text } => {
                if self.followed.as_ref() == Some(session) {
                    if typed(&self.composer).trim().is_empty() {
                        self.composer = crate::form::text_state(text);
                    }
                } else {
                    self.drafts
                        .entry(session.clone())
                        .or_insert_with(|| text.clone());
                }
            }
            _ => {}
        }
    }

    /// Answer what the selected agent asks.
    pub(crate) fn answer(&mut self, answer: &Answer, now: Instant) {
        let (Some(session), Some(ask)) = (self.session(), self.ask().map(|ask| ask.id.clone()))
        else {
            return;
        };
        self.answered.insert(ask.clone());
        self.give(
            Command::Answer {
                session,
                ask,
                answer: answer.clone(),
            },
            now,
        );
        self.take_fleet();
    }

    fn answer_all(&mut self, answers: Option<Vec<QuestionAnswer>>, now: Instant) {
        if let Some(answers) = answers {
            self.answer(&Answer::Questions { answers }, now);
        }
    }

    /// Choose an option of the question that is asked.
    pub(crate) fn choose(&mut self, option: usize, now: Instant) {
        if let Some(ask) = self.ask().cloned() {
            let answers = self.draft.choose(&ask, option);
            self.answer_all(answers, now);
        }
    }

    /// Answer with the options that are marked.
    pub(crate) fn choose_marked(&mut self, now: Instant) {
        if let Some(ask) = self.ask().cloned() {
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

    /// Send what was written.
    pub(crate) fn send(&mut self, now: Instant) {
        let text = typed(&self.composer).trim().to_owned();
        let Some(session) = self.session().filter(|_| !text.is_empty()) else {
            return;
        };
        self.composer = crate::form::text_state("");
        if self.writes_answer() {
            if let Some(ask) = self.ask().cloned() {
                let answers = self.draft.write(&ask, text);
                self.answer_all(answers, now);
            }
        } else {
            self.give(Command::Message { session, text }, now);
        }
        self.scroll[Tab::Conversation.index()].set({
            let mut state = bmux_tui_components::scroll_view::ScrollViewState::default();
            state.set_follow_bottom(true);
            state
        });
    }

    pub(super) fn give_all(&mut self, commands: Vec<Command>, now: Instant) {
        self.marked.clear();
        for command in commands {
            let creates = matches!(command, Command::Create(_));
            self.give(command, now);
            if creates {
                self.selected = Some(Target::New(self.next_operation - 1));
                self.focus = Focus::List;
                self.reveal.set(true);
                self.arrange();
            }
        }
    }

    /// Stop at once what is idle, and ask first where an agent works.
    fn confirm_stop(&mut self, now: Instant) {
        let keys = self.able(Ability::Stop);
        let busy: Vec<_> = keys
            .iter()
            .filter_map(|key| self.fleet.machine(key))
            .filter_map(|machine| {
                let lines: Vec<_> = machine
                    .agents
                    .iter()
                    .filter(|agent| agent.doing.is_busy())
                    .map(|agent| format!("“{}” is not done", agent.title))
                    .collect();
                (!lines.is_empty()).then(|| ConfirmItem {
                    machine: machine.key.clone(),
                    name: machine.name.clone(),
                    losses: Losses::Known(lines),
                })
            })
            .collect();
        let count = keys.len();
        let commands = keys
            .into_iter()
            .map(|machine| Command::Stop { machine })
            .collect();
        if busy.is_empty() {
            return self.give_all(commands, now);
        }
        self.modal = Some(Modal::Confirm(Confirm {
            title: format!("Stop {}?", text::count(count, "machine")),
            text: "Disks are kept, but agents are interrupted:".to_owned(),
            items: busy,
            button: "Stop".to_owned(),
            agreed: false,
            commands,
            scroll: Cell::default(),
        }));
    }

    fn confirm_delete(&mut self) {
        let machines: Vec<_> = self.aimed().into_iter().cloned().collect();
        let only_listed = machines.iter().all(|machine| machine.existing);
        let items = machines
            .iter()
            .map(|machine| ConfirmItem {
                machine: machine.key.clone(),
                name: machine.name.clone(),
                losses: if machine.existing {
                    Losses::Known(Vec::new())
                } else {
                    self.look_up_losses(machine.key.clone());
                    Losses::Looking
                },
            })
            .collect();
        let count = text::count(machines.len(), "machine");
        let (title, text, button) = if only_listed {
            (
                format!("Take {count} off the list?"),
                "The computer itself and everything on it stay as they are.".to_owned(),
                "Take off".to_owned(),
            )
        } else {
            (
                format!("Delete {count}?"),
                "Disks are deleted too. This cannot be undone.".to_owned(),
                format!("Delete {count}"),
            )
        };
        self.modal = Some(Modal::Confirm(Confirm {
            title,
            text,
            items,
            button,
            agreed: false,
            commands: machines
                .into_iter()
                .map(|machine| Command::Delete {
                    machine: machine.key,
                })
                .collect(),
            scroll: Cell::default(),
        }));
    }

    pub(super) fn look_up_losses(&self, machine: MachineKey) {
        let losses = self.host.losses(machine.clone());
        let sender = self.completions.0.clone();
        let host = Arc::clone(&self.host);
        self.host.spawn(Box::pin(async move {
            let _ = sender.send(Completion::Losses(machine, losses.await));
            host.request_redraw();
        }));
    }

    /// Do what the open question was about.
    pub(crate) fn agree(&mut self, now: Instant) {
        if let Some(Modal::Confirm(confirm)) = self.modal.take() {
            self.give_all(confirm.commands, now);
        }
    }
}

//! Asking before something that cannot be undone, or that ends running work.
//!
//! What a machine would lose is known by the host alone, which also decides it for the command
//! line. It is looked up each time, since what the list shows may be old. When nothing is lost,
//! it is done without a question.
use std::{sync::Arc, time::Instant};

use bcode_machines_ui_models::{
    Ability, Command, Direction, Disk, Ending, MachineKey, ProviderState, Replaced,
};

use super::{Completion, MachinesUi, Response};
use crate::{
    host::{HostError, HostFuture},
    modal::{Confirm, ConfirmItem, Losses, Modal},
};

impl MachinesUi {
    /// End these machines in this way, after a question where something is lost by it.
    pub(super) fn end(&mut self, ending: Ending, keys: &[MachineKey], now: Instant) {
        let machines: Vec<_> = keys
            .iter()
            .filter_map(|key| self.fleet.machine(key))
            .collect();
        if machines.is_empty() {
            return;
        }
        let names = self.names(keys);
        let only_listed = machines.iter().all(|machine| machine.existing);
        let (title, text, button) = match ending {
            Ending::Stop => (
                format!("Stop {names}?"),
                "Agents are interrupted, and what is not pushed is out of reach meanwhile.",
                "Stop",
            ),
            Ending::Recover => (
                format!("Bring back {names}?"),
                "It is restarted. Programs there end, and what they wrote last may be lost.",
                "Bring back",
            ),
            Ending::Delete if only_listed => (
                format!("Take {names} off the list?"),
                "The computer itself and everything on it stay as they are.",
                "Take off",
            ),
            Ending::Delete => (
                format!("Delete {names}?"),
                "Disks are deleted too. This cannot be undone.",
                "Delete",
            ),
        };
        let items = machines
            .iter()
            .map(|machine| ConfirmItem {
                machine: Some(machine.key.clone()),
                name: machine.name.clone(),
                losses: Losses::Looking,
                paths: Vec::new(),
            })
            .collect();
        let commands = machines
            .iter()
            .map(|machine| {
                let machine = machine.key.clone();
                match ending {
                    Ending::Stop => Command::Stop {
                        machine,
                        agreed: false,
                    },
                    Ending::Recover => Command::Recover { machine },
                    Ending::Delete => Command::Delete { machine },
                }
            })
            .collect();
        let question = self.ask_first(title, text, items, button, commands, now);
        for key in keys {
            self.look_up_losses(question, key.clone(), ending);
        }
    }

    /// What providers declare to be lost by this, besides by an [`Ending`] of a machine, which the
    /// host tells of.
    fn declared_losses(&self, command: &Command) -> Vec<String> {
        let (abilities, owner) = match command {
            Command::Create(new) => {
                let disk = new.disk.as_ref().map(|disk| match disk {
                    Disk::Machine(_) => Ability::Copy,
                    Disk::Snapshot(_) => Ability::Snapshots,
                });
                let abilities = disk.into_iter().chain([Ability::Create]).collect();
                (abilities, new.provider.as_deref())
            }
            Command::Extend { .. } => (vec![Ability::Extend], None),
            Command::Start { .. } => (vec![Ability::Start], None),
            Command::Rename { .. } => (vec![Ability::Rename], None),
            Command::SaveSnapshot { .. } => (vec![Ability::Snapshots], None),
            _ => return Vec::new(),
        };
        let owner = owner.or_else(|| Some(&command.machine()?.provider));
        let mut lines = Vec::new();
        for provider in &self.fleet.providers {
            // Without a choice, it may be any that can.
            if owner.map_or(provider.state != ProviderState::Ready, |id| {
                id != provider.id
            }) {
                continue;
            }
            for ability in &abilities {
                if let Some(loses) = provider.abilities.loses.get(ability)
                    && !lines.contains(loses)
                {
                    lines.push(loses.clone());
                }
            }
        }
        lines
    }

    /// Give these commands, which do the same with several machines, after a question where a
    /// provider declares that something is lost.
    pub(super) fn give_or_ask(&mut self, title: &str, commands: Vec<Command>, now: Instant) {
        let mut items = Vec::new();
        let commands: Vec<_> = commands
            .into_iter()
            .map(|command| {
                let lines = self.declared_losses(&command);
                let loses = !lines.is_empty();
                items.push(ConfirmItem {
                    machine: None,
                    name: self.name_of(&command),
                    losses: Losses::Known(lines),
                    paths: Vec::new(),
                });
                if loses { command.agreed() } else { command }
            })
            .collect();
        if items.iter().all(|item| item.losses.is_nothing()) {
            return self.give_all(commands, now);
        }
        let text = "Its provider says that something is lost by this.";
        self.ask_first(format!("{title}?"), text, items, title, commands, now);
    }

    /// Give these commands, each for another machine, after a question where something that exists
    /// is replaced.
    pub(super) fn give_or_replace(&mut self, title: String, commands: Vec<Command>, now: Instant) {
        if commands.is_empty() {
            return;
        }
        let items = commands
            .iter()
            .map(|command| ConfirmItem {
                machine: command.machine().cloned(),
                name: match command {
                    Command::Copy {
                        direction: Direction::Here,
                        ..
                    } => "This computer".to_owned(),
                    command => self.name_of(command),
                },
                losses: Losses::Looking,
                paths: Vec::new(),
            })
            .collect();
        let text = "What is there now is replaced. This cannot be undone.";
        let question = self.ask_first(title, text, items, "Replace", commands.clone(), now);
        if let Some(Modal::Confirm(confirm)) = &mut self.modal {
            confirm.replaces = true;
        }
        for command in commands {
            if let Some(machine) = command.machine().cloned() {
                let replaced = self.host.replaced(command);
                self.look_up(question, machine, replaced);
            }
        }
    }

    /// Ask before these commands are given. Returns the number of the question.
    pub(super) fn ask_first(
        &mut self,
        title: String,
        text: &str,
        items: Vec<ConfirmItem>,
        button: &str,
        commands: Vec<Command>,
        now: Instant,
    ) -> u64 {
        self.questions += 1;
        let mut confirm = Confirm::new(self.questions, title, text, items, button, commands);
        confirm.note_known(now);
        self.show(Modal::Confirm(confirm));
        self.questions
    }

    fn look_up_losses(&self, question: u64, machine: MachineKey, ending: Ending) {
        let losses = self.host.losses(machine.clone(), ending);
        let lines = |lines| Replaced {
            lines,
            paths: Vec::new(),
        };
        let losses = Box::pin(async move { losses.await.map(lines) });
        self.look_up(question, machine, losses);
    }

    fn look_up(&self, question: u64, machine: MachineKey, losses: HostFuture<Replaced>) {
        let sender = self.completions.0.clone();
        let host = Arc::clone(&self.host);
        self.host.spawn(Box::pin(async move {
            let _ = sender.send(Completion::Losses(question, machine, losses.await));
            host.request_redraw();
        }));
    }

    /// Show what a machine would lose, or go on when all is known and nothing is lost.
    pub(super) fn take_losses(
        &mut self,
        question: u64,
        key: &MachineKey,
        result: Result<Replaced, HostError>,
        now: Instant,
    ) {
        // One that was asked before may be about something else.
        let Some(Modal::Confirm(confirm)) = &mut self.modal else {
            return;
        };
        if confirm.id != question {
            return;
        }
        for item in &mut confirm.items {
            if item.machine.as_ref() == Some(key) {
                item.losses = match result {
                    Ok(told) => {
                        item.paths = told.paths;
                        Losses::Known(told.lines)
                    }
                    Err(error) => Losses::Unknown(error.message),
                };
                break;
            }
        }
        confirm.note_known(now);
        if confirm.items.iter().all(|item| item.losses.is_nothing()) {
            let commands = std::mem::take(&mut confirm.commands);
            self.modal = None;
            self.give_all(commands, now);
        }
    }

    /// Do what the open question was about, once it tells what is lost.
    pub(crate) fn agree(&mut self, now: Instant) -> Response {
        let known = |modal: &mut Modal| matches!(modal, Modal::Confirm(one) if one.is_known());
        if let Some(Modal::Confirm(confirm)) = self.modal.take_if(known) {
            if confirm.leaves {
                return Response::EXIT;
            }
            self.give_all(confirm.agreed_commands(), now);
        }
        Response::REDRAW
    }

    /// As [`Self::agree`], with the pointer. The second press of a double click does not count.
    pub(super) fn agree_by_click(&mut self, now: Instant) -> Response {
        if matches!(&self.modal, Some(Modal::Confirm(one)) if one.was_readable(now)) {
            self.agree(now)
        } else {
            Response::REDRAW
        }
    }
}

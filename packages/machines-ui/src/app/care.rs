//! What a machine needs in its life besides work, and the account at its provider: names, files,
//! snapshots, being brought back, and signing in.
use std::{cell::Cell, sync::Arc, time::Instant};

use bcode_machines_ui_models::{
    Ability, Choice, Choices, Command, Credential, ProviderState, Snapshot,
};

use super::{Completion, MachinesUi, Response, Tone};
use crate::{
    form::{Control, Field, Form},
    keymap::Action,
    modal::{ConfirmItem, Deed, Losses, Modal, NotesView, Offer, Purpose},
};

/// The value of the choice to copy files from a machine to this computer.
pub(super) const HERE: &str = "here";

/// What can be done with a credential.
const REPLACE: &str = "replace";
const REVOKE: &str = "revoke";
const ENDED: &str = "ended";
const GIVE: &str = "give";

/// Say what can be done with the credential that is chosen now, which its kind decides.
pub(super) fn suit_deeds(form: &mut Form<Purpose>) {
    super::start::suit_work(form);
    let Purpose::Credentials(credentials) = &form.purpose else {
        return;
    };
    let chosen = form.value("credential");
    let by_hand = (credentials.iter())
        .find(|one| Some(&one.fingerprint) == chosen.as_ref())
        .is_some_and(|one| one.by_hand);
    let about = if by_hand {
        "Only you can end it, on a page of its service. This tells which one. Choose “I ended it” afterwards"
    } else {
        "Ends it at its service at once, as when somebody else may have seen it"
    };
    let deed = form.fields.iter_mut().find(|field| field.id == "deed");
    if let Some(Control::Pick { options, .. }) = deed.map(|field| &mut field.control)
        && let Some(revoke) = options.iter_mut().find(|option| option.value == REVOKE)
    {
        revoke.about = Some(about.to_owned());
    }
}

impl MachinesUi {
    /// The copies of disks that are known.
    pub(super) fn snapshots(&self) -> &[Snapshot] {
        match &self.choices {
            Some(Ok(choices)) => &choices.snapshots,
            _ => &[],
        }
    }

    /// The form for one of these actions, when there is a machine for it.
    pub(super) fn care_form(&self, action: Action, choices: &Choices) -> Option<Form<Purpose>> {
        Some(match action {
            Action::Rename | Action::SaveSnapshot => {
                let [machine] = self.aimed()[..] else {
                    return None;
                };
                let (key, name) = (machine.key.clone(), machine.name.clone());
                let keeps = self.limits(std::slice::from_ref(&key), Ability::Snapshots);
                if action == Action::Rename {
                    Form {
                        title: format!("Rename {name}"),
                        purpose: Purpose::Rename(key),
                        fields: vec![Field::text("name", "Name", &name, 1).required()],
                        focus: 0,
                        button: "Rename".to_owned(),
                    }
                } else {
                    let about = "It holds everything on the disk, sign-ins too, and stays when \
                                 the machine is deleted.";
                    Form {
                        title: format!("Keep a snapshot of {name}"),
                        purpose: Purpose::SaveSnapshot(key),
                        fields: vec![
                            Field::text("name", "Name of the snapshot", &name, 1)
                                .required()
                                .help(keeps.map_or_else(
                                    || about.to_owned(),
                                    |keeps| format!("{about} Here: {keeps}"),
                                )),
                        ],
                        focus: 0,
                        button: "Save".to_owned(),
                    }
                }
            }
            Action::DeleteSnapshot => Form {
                title: "Delete a snapshot".to_owned(),
                purpose: Purpose::DeleteSnapshot,
                fields: vec![Field::pick(
                    "snapshot",
                    "Snapshot",
                    (choices.snapshots.iter())
                        .map(|one| Choice {
                            value: format!("{}/{}", one.provider, one.name),
                            label: format!("{} ({})", one.name, one.about),
                            about: None,
                        })
                        .collect(),
                    None,
                )],
                focus: 0,
                button: "Delete…".to_owned(),
            },
            _ => {
                let keys = self.those(Self::can_use);
                let mut ways = vec![Choice {
                    value: "there".to_owned(),
                    label: "to the machine".to_owned(),
                    about: None,
                }];
                // Files of several would get into each other's way here.
                if keys.len() == 1 {
                    ways.push(Choice {
                        value: HERE.to_owned(),
                        label: "from the machine".to_owned(),
                        about: None,
                    });
                }
                Form {
                    title: format!("Copy files: {}", self.names(&keys)),
                    purpose: Purpose::Files(keys),
                    fields: vec![
                        Field::pick("way", "Which way", ways, None),
                        Field::text("from", "File or directory", "", 1)
                            .required()
                            .help("On a machine it begins at the home directory there"),
                        Field::text("to", "Where to put it", "", 1)
                            .help("Empty: the home directory there, or the current one here"),
                    ],
                    focus: 0,
                    button: "Copy".to_owned(),
                }
            }
        })
    }

    /// Show what is known about the past of a machine, once its provider told it.
    pub(super) fn look_up_notes(&mut self) {
        let [machine] = self.aimed()[..] else {
            return;
        };
        let (key, name) = (machine.key.clone(), machine.name.clone());
        let notes = self.host.notes(key.clone());
        let sender = self.completions.0.clone();
        let host = Arc::clone(&self.host);
        self.show(Modal::Notes(NotesView {
            machine: key.clone(),
            name,
            notes: None,
            scroll: Cell::default(),
        }));
        self.host.spawn(Box::pin(async move {
            let _ = sender.send(Completion::Notes(key, notes.await));
            host.request_redraw();
        }));
    }

    /// Ask the machines which credentials they have, to show all of them then.
    pub(super) fn look_up_credentials(&mut self, now: Instant) {
        let credentials = self.host.credentials();
        let sender = self.completions.0.clone();
        let host = Arc::clone(&self.host);
        self.say(
            "Looking which machines have which credentials…".to_owned(),
            Tone::Note,
            now,
        );
        self.host.spawn(Box::pin(async move {
            let _ = sender.send(Completion::Credentials(credentials.await));
            host.request_redraw();
        }));
    }

    pub(super) fn show_credentials(
        &mut self,
        told: Result<Vec<Credential>, crate::HostError>,
        now: Instant,
    ) {
        let credentials = match told {
            Ok(credentials) if credentials.is_empty() => {
                return self.refuse("no credential was made for machines", now);
            }
            Ok(credentials) => credentials,
            Err(error) => return self.say(error.message, Tone::Failed, now),
        };
        // Whoever does something else by now does not want it any more.
        if self.modal.is_some() {
            return;
        }
        let each = credentials.iter().map(|one| Choice {
            value: one.fingerprint.clone(),
            label: format!("{}, {}", one.name, one.state),
            about: Some(one.about.clone()),
        });
        let deeds = [
            (
                REPLACE,
                "replace it",
                "Makes a new one, gives it to the machines, tries it there, and then ends this one. This goes on in the terminal",
            ),
            // It depends on the credential.
            (REVOKE, "revoke it now", ""),
            (
                ENDED,
                "I ended it",
                "You ended it on the page of its service. It is checked, and deleted here and on machines",
            ),
            (
                GIVE,
                "give it out",
                "Machines with an older one get the one in use, which is tested first. The older one stays valid. This goes on in the terminal",
            ),
        ];
        let deeds = deeds.map(|(value, label, about)| Choice {
            value: value.to_owned(),
            label: label.to_owned(),
            about: Some(about.to_owned()),
        });
        let mut form = Form {
            title: "Credentials of machines".to_owned(),
            fields: vec![
                Field::pick("credential", "Credential", each.collect(), None),
                Field::pick("deed", "What to do", deeds.to_vec(), None),
            ],
            purpose: Purpose::Credentials(credentials),
            focus: 0,
            button: "Go on…".to_owned(),
        };
        suit_deeds(&mut form);
        self.show(Modal::Form(Box::new(form), Cell::default()));
    }

    /// Do what was chosen for a credential, after a question where it ends.
    pub(super) fn act_credential(&mut self, now: Instant) {
        let Some(Modal::Form(form, _)) = &mut self.modal else {
            return;
        };
        let Purpose::Credentials(credentials) = &form.purpose else {
            return;
        };
        let chosen = form.value("credential");
        let chosen = (credentials.iter()).find(|one| Some(&one.fingerprint) == chosen.as_ref());
        let Some(one) = chosen.cloned() else {
            return;
        };
        let deed = form.value("deed").unwrap_or_default();
        if deed == REPLACE {
            self.modal = None;
            return self.leave_for(self.host.replace_credential(one.kind));
        }
        if deed == GIVE {
            self.modal = None;
            return self.leave_for(self.host.give_credential(one.kind));
        }
        if one.ended {
            return form.refuse("credential", "it has ended already".to_owned());
        }
        self.ask_first(
            format!("Revoke {}?", one.name),
            "This cannot be undone.",
            vec![ConfirmItem {
                machine: None,
                name: one.name.clone(),
                losses: Losses::Known(one.loses),
                paths: Vec::new(),
            }],
            "Revoke",
            vec![Command::Revoke {
                fingerprint: one.fingerprint,
                name: one.name,
                done: deed == ENDED,
            }],
            now,
        );
    }

    /// What can be done with the account at each provider.
    pub(super) fn account_offers(&self) -> Vec<Offer> {
        let mut offers = Vec::new();
        for provider in &self.fleet.providers {
            for (ability, title) in [
                (Ability::SignIn, "Sign in"),
                (Ability::Check, "Check whether everything works"),
                (Ability::SignOut, "Sign out…"),
            ] {
                let declared = provider.abilities.refusal(ability).map(str::to_owned);
                let unset = matches!(provider.state, ProviderState::NotSetUp(_));
                offers.push(Offer {
                    id: format!("account.{}.{title}", provider.id),
                    title: format!("{}: {title}", provider.name),
                    refusal: declared.or_else(|| {
                        (unset && ability != Ability::SignIn).then(|| "it is not set up".to_owned())
                    }),
                    deed: Deed::Account(ability, provider.id.clone()),
                });
            }
        }
        offers
    }

    /// Sign in to a provider or out, or check whether everything works there.
    pub(crate) fn act_account(&mut self, ability: Ability, id: String, now: Instant) -> Response {
        let Some(provider) = self.fleet.provider(&id) else {
            return Response::HANDLED;
        };
        if let Some(refusal) = provider.abilities.refusal(ability) {
            let refusal = refusal.to_owned();
            self.refuse(&refusal, now);
            return Response::REDRAW;
        }
        match ability {
            Ability::SignIn => self.leave_for(self.host.sign_in(id)),
            Ability::SignOut => {
                let loses = provider.abilities.loses.get(&ability).cloned();
                let name = provider.name.clone();
                let loses = loses.unwrap_or_else(|| "this computer's sign-in".to_owned());
                self.ask_first(
                    format!("Sign out of {name}?"),
                    "You can sign in again from here.",
                    vec![ConfirmItem::other(name, loses)],
                    "Sign out",
                    vec![Command::SignOut { provider: id }],
                    now,
                );
            }
            _ => self.give(Command::Check { provider: id }, now),
        }
        Response::REDRAW
    }

    /// Ask before a snapshot is deleted, which is named with its provider.
    pub(super) fn confirm_drop(&mut self, chosen: &str, now: Instant) {
        let Some((provider, name)) = chosen.split_once('/') else {
            return;
        };
        let copy = "the copy of the disk with everything on it".to_owned();
        let owner = self.fleet.provider(provider);
        let declared = owner.and_then(|owner| owner.abilities.loses.get(&Ability::Snapshots));
        let lines = std::iter::once(copy).chain(declared.cloned()).collect();
        self.ask_first(
            format!("Delete the snapshot {name}?"),
            "This cannot be undone. Machines that were made from it stay.",
            vec![ConfirmItem {
                machine: None,
                name: name.to_owned(),
                losses: Losses::Known(lines),
                paths: Vec::new(),
            }],
            "Delete",
            vec![Command::DeleteSnapshot {
                provider: provider.to_owned(),
                name: name.to_owned(),
            }],
            now,
        );
    }
}

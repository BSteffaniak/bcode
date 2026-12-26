//! Asking for what an action needs, and doing it with that.
use std::{cell::Cell, collections::BTreeMap, time::Instant};

use bcode_machines_ui_models::{
    Abilities, Ability, Choice, Choices, Command, Fleet, MachineKey, NewMachine, NewTask,
    ProviderState,
};

use super::{MachinesUi, Response};
use crate::{
    form::{Field, Form},
    keymap::Action,
    modal::{Confirm, ConfirmItem, Losses, Modal, Own, Purpose},
    text,
};

/// The option that chooses nothing.
fn nothing(label: &str) -> Choice {
    Choice {
        label: label.to_owned(),
        ..Choice::default()
    }
}

fn task_fields(choices: &Choices, required: bool) -> Vec<Field> {
    let mut harnesses = vec![nothing("as configured")];
    harnesses.extend(choices.harnesses.iter().cloned());
    let text = Field::text("task", "Task", "", 6);
    vec![
        if required {
            text.required()
        } else {
            text.help("May be left empty")
        },
        Field::pick("harness", "Harness", harnesses, None),
        Field::text("model", "Model", "", 1).help("Empty: as configured"),
        Field::text("directory", "Directory", "", 1)
            .help("On the machine. Empty: as configured, else the home directory"),
    ]
}

impl MachinesUi {
    pub(super) fn open_form(&mut self, action: Action) {
        let choices = self
            .choices
            .as_ref()
            .and_then(|choices| choices.as_ref().ok())
            .cloned()
            .unwrap_or_default();
        let names = |keys: &[MachineKey]| match keys {
            [key] => self
                .fleet
                .machine(key)
                .map_or_else(String::new, |machine| machine.name.clone()),
            _ => text::count(keys.len(), "machine"),
        };
        let form = match action {
            Action::Create => Form {
                title: "Create a machine".to_owned(),
                purpose: Purpose::Create,
                fields: self.creation_fields(&choices),
                focus: 0,
                button: "Create".to_owned(),
            },
            Action::Task => {
                let keys = self.those(Self::can_reach);
                Form {
                    title: format!("New task for {}", names(&keys)),
                    purpose: Purpose::Task(keys),
                    fields: task_fields(&choices, true),
                    focus: 0,
                    button: "Give the task".to_owned(),
                }
            }
            Action::Extend => {
                let keys = self.able(Ability::Extend);
                Form {
                    title: format!("Extend {}", names(&keys)),
                    fields: vec![
                        Field::text("hours", "Hours from now", "4", 1)
                            .required()
                            .help(self.limits(&keys, Ability::Extend).unwrap_or_else(|| {
                                "When it stops by itself. It may also be sooner than before"
                                    .to_owned()
                            })),
                    ],
                    purpose: Purpose::Extend(keys),
                    focus: 0,
                    button: "Extend".to_owned(),
                }
            }
            Action::Start => {
                let keys = self.able(Ability::Start);
                Form {
                    title: format!("Start {}", names(&keys)),
                    purpose: Purpose::Start(keys),
                    fields: vec![
                        Field::text("hours", "Hours", "", 1)
                            .help("Until it stops by itself. Empty: as configured, else 2"),
                    ],
                    focus: 0,
                    button: "Start".to_owned(),
                }
            }
            _ => {
                let keys = self.those(Self::can_reach);
                let had = |layer: &Choice| {
                    keys.iter().all(|key| {
                        self.fleet
                            .machine(key)
                            .is_some_and(|one| one.layers.contains(&layer.value))
                    })
                };
                let layers = choices
                    .layers
                    .iter()
                    .filter(|layer| !had(layer))
                    .cloned()
                    .collect();
                Form {
                    title: format!("Add layers to {}", names(&keys)),
                    purpose: Purpose::Apply(keys),
                    fields: vec![Field::many("layers", "Layers", layers).required()],
                    focus: 0,
                    button: "Add".to_owned(),
                }
            }
        };
        self.modal = Some(Modal::Form(Box::new(form), Cell::default()));
    }

    fn creation_fields(&self, choices: &Choices) -> Vec<Field> {
        let mut fields = vec![
            Field::text("name", "Name", "", 1)
                .required()
                .help("What you call it"),
        ];
        if !choices.profiles.is_empty() {
            let mut profiles = choices.profiles.clone();
            if choices.usual_profile.is_none() {
                profiles.insert(0, nothing("none"));
            }
            fields.push(Field::pick(
                "profile",
                "Profile",
                profiles,
                choices.usual_profile.as_deref(),
            ));
        }
        let providers = if choices.providers.len() > 1 {
            choices.providers.clone()
        } else {
            Vec::new()
        };
        for (id, label, mut options) in [
            ("provider", "Provider", providers),
            ("size", "Size", self.declared(|one| &one.sizes)),
            ("place", "Place", self.declared(|one| &one.places)),
        ] {
            if !options.is_empty() {
                options.insert(0, nothing("as configured"));
                fields.push(Field::pick(id, label, options, None));
            }
        }
        fields.push(
            Field::text("hours", "Hours", "", 1)
                .help("Until it stops by itself. Empty: as configured, else 2"),
        );
        fields.extend(task_fields(choices, false));
        fields
    }

    /// The machine that the open form describes, or the field that is wrong and why.
    fn described(
        fleet: &Fleet,
        form: &Form<Purpose>,
        hours: Option<f64>,
        task: Option<NewTask>,
    ) -> Result<NewMachine, (&'static str, String)> {
        let name = form.value("name").unwrap_or_default();
        let fits = name
            .chars()
            .all(|letter| letter.is_ascii_alphanumeric() || "-_.".contains(letter))
            && !name.starts_with('-');
        if !fits {
            let rule = "only letters, digits, and - _ . inside";
            return Err(("name", rule.to_owned()));
        }
        if fleet.machines.iter().any(|one| one.name == name) {
            return Err(("name", "there is one of this name".to_owned()));
        }
        let provider = form.value("provider");
        let chosen = provider.as_ref().and_then(|id| fleet.provider(id));
        let (size, place) = (form.value("size"), form.value("place"));
        if let Some(chosen) = chosen {
            for (id, value, has) in [
                ("size", &size, &chosen.abilities.sizes),
                ("place", &place, &chosen.abilities.places),
            ] {
                if value
                    .as_ref()
                    .is_some_and(|value| has.iter().all(|one| one.value != *value))
                {
                    return Err((id, format!("{} does not have it", chosen.name)));
                }
            }
        }
        Ok(NewMachine {
            name,
            profile: form.value("profile"),
            provider,
            size,
            place,
            hours,
            task,
        })
    }

    /// Do what the open form is for, or show what is wrong in it.
    pub(crate) fn submit(&mut self, now: Instant) {
        let Some(Modal::Form(form, _)) = &mut self.modal else {
            return;
        };
        if !form.check() {
            return;
        }
        let hours = match form.hours("hours") {
            Ok(hours) => hours,
            Err(error) => return form.refuse("hours", error),
        };
        if let (Some(wanted), Purpose::Extend(keys)) = (hours, &form.purpose) {
            let beyond = keys
                .iter()
                .filter_map(|key| self.fleet.provider(&key.provider))
                .find_map(|one| {
                    one.abilities
                        .longest_hours
                        .filter(|longest| wanted > *longest)
                });
            if let Some(longest) = beyond {
                return form.refuse("hours", format!("at most {longest}"));
            }
        }
        if let Purpose::Own(own) = &form.purpose {
            let own = own.clone();
            let arguments = own
                .action
                .parameters
                .iter()
                .filter_map(|one| Some((one.id.clone(), form.value(&one.id)?)))
                .collect();
            self.modal = None;
            return self.confirm_own(&own, &arguments, now);
        }
        let task = form.value("task").map(|text| NewTask {
            text,
            harness: form.value("harness"),
            model: form.value("model"),
            directory: form.value("directory"),
        });
        let commands: Vec<_> = match form.purpose.clone() {
            Purpose::Create => match Self::described(&self.fleet, form, hours, task) {
                Ok(new) => vec![Command::Create(new)],
                Err((id, error)) => return form.refuse(id, error),
            },
            Purpose::Task(machines) => machines
                .into_iter()
                .map(|machine| Command::Task {
                    machine,
                    task: task.clone().unwrap_or_default(),
                })
                .collect(),
            Purpose::Extend(machines) => machines
                .into_iter()
                .map(|machine| Command::Extend {
                    machine,
                    hours: hours.unwrap_or_default(),
                })
                .collect(),
            Purpose::Start(machines) => machines
                .into_iter()
                .map(|machine| Command::Start { machine, hours })
                .collect(),
            // Handled above.
            Purpose::Own(_) => Vec::new(),
            Purpose::Apply(machines) => {
                let layers = form.field("layers").map_or_default(Field::values);
                machines
                    .into_iter()
                    .map(|machine| Command::Apply {
                        machine,
                        layers: layers.clone(),
                    })
                    .collect()
            }
        };
        self.modal = None;
        self.give_all(commands, now);
    }

    /// What the providers that can make a machine have to choose from. Where there are several, each
    /// choice tells whose it is.
    fn declared(&self, all: fn(&Abilities) -> &Vec<Choice>) -> Vec<Choice> {
        let making: Vec<_> = self
            .fleet
            .providers
            .iter()
            .filter(|one| one.state == ProviderState::Ready)
            .filter(|one| one.abilities.refusal(Ability::Create).is_none())
            .collect();
        making
            .iter()
            .flat_map(|provider| {
                all(&provider.abilities).iter().map(|choice| Choice {
                    label: if making.len() > 1 {
                        format!("{} ({})", choice.label, provider.name)
                    } else {
                        choice.label.clone()
                    },
                    ..choice.clone()
                })
            })
            .collect()
    }

    /// Ask for what a declared action needs, then do it.
    pub(crate) fn act_own(&mut self, own: Own, now: Instant) -> Response {
        if own.action.parameters.is_empty() {
            self.confirm_own(&own, &BTreeMap::new(), now);
            return Response::REDRAW;
        }
        let fields = own
            .action
            .parameters
            .iter()
            .map(|parameter| {
                let (id, title) = (&*parameter.id, &*parameter.title);
                let field = if parameter.options.is_empty() {
                    Field::text(id, title, "", 1)
                } else {
                    let mut options = parameter.options.clone();
                    if !parameter.required {
                        options.insert(0, nothing("none"));
                    }
                    Field::pick(id, title, options, None)
                }
                .help(&*parameter.about);
                if parameter.required {
                    field.required()
                } else {
                    field
                }
            })
            .collect();
        self.modal = Some(Modal::Form(
            Box::new(Form {
                title: own.action.title.clone(),
                button: own.action.title.clone(),
                purpose: Purpose::Own(Box::new(own)),
                fields,
                focus: 0,
            }),
            Cell::default(),
        ));
        Response::REDRAW
    }

    /// Do a declared action, after a question when something may be lost by it.
    fn confirm_own(&mut self, own: &Own, arguments: &BTreeMap<String, String>, now: Instant) {
        let command = |machine: Option<MachineKey>| Command::Own {
            provider: own.provider.clone(),
            machine,
            action: own.action.id.clone(),
            arguments: arguments.clone(),
        };
        let commands: Vec<_> = if own.action.of_machine {
            own.machines
                .iter()
                .map(|machine| command(Some(machine.clone())))
                .collect()
        } else {
            vec![command(None)]
        };
        if !own.action.destructive {
            return self.give_all(commands, now);
        }
        let items = own
            .machines
            .iter()
            .filter_map(|key| self.fleet.machine(key))
            .map(|machine| {
                self.look_up_losses(machine.key.clone());
                ConfirmItem {
                    machine: machine.key.clone(),
                    name: machine.name.clone(),
                    losses: Losses::Looking,
                }
            })
            .collect();
        self.modal = Some(Modal::Confirm(Confirm {
            title: format!("{}?", own.action.title),
            text: own.action.about.clone(),
            items,
            button: own.action.title.clone(),
            agreed: false,
            commands,
            scroll: Cell::default(),
        }));
    }
}

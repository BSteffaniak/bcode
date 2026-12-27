//! Asking for what an action needs, and doing it with that.
use std::{cell::Cell, collections::BTreeMap, time::Instant};

use bcode_machines_ui_models::{
    Ability, Choice, Choices, Command, Direction, Fleet, MachineKey, NewTask, ProviderState,
    ProviderStatus,
};

use super::{MachinesUi, Response, care::HERE};
use crate::{
    form::{Field, Form},
    keymap::Action,
    modal::{ConfirmItem, Modal, Own, Purpose},
    text,
};

/// The option that chooses nothing.
pub(super) fn nothing(label: &str) -> Choice {
    Choice {
        label: label.to_owned(),
        ..Choice::default()
    }
}

pub(super) fn task_fields(choices: &Choices) -> Vec<Field> {
    let mut harnesses = vec![nothing("as configured")];
    harnesses.extend(choices.harnesses.iter().cloned());
    vec![
        Field::text("task", "Task", "", 6).required(),
        Field::pick("harness", "Harness", harnesses, None),
        Field::text("model", "Model", "", 1).help("Empty: as configured"),
        Field::text("directory", "Directory", "", 1)
            .help("On the machine. Empty: as configured, else the home directory"),
    ]
}

/// What a form asks for, once everything in it is right. Starting work and declared actions need
/// more than the form.
fn commands(form: &Form<Purpose>, hours: Option<f64>, task: &NewTask) -> Vec<Command> {
    let value = |id: &str| form.value(id).unwrap_or_default();
    let each = |machines: &[MachineKey], command: &dyn Fn(MachineKey) -> Command| {
        machines.iter().cloned().map(command).collect()
    };
    match &form.purpose {
        Purpose::Task(machines) => each(machines, &|machine| Command::Task {
            machine,
            task: task.clone(),
        }),
        Purpose::Extend(machines) => each(machines, &|machine| Command::Extend {
            machine,
            hours: hours.unwrap_or_default(),
        }),
        Purpose::Start(machines) => each(machines, &|machine| Command::Start { machine, hours }),
        Purpose::Apply(machines) => each(machines, &|machine| Command::Apply {
            machine,
            layers: form.field("layers").map_or_default(Field::values),
        }),
        Purpose::Files(machines) => each(machines, &|machine| Command::Copy {
            machine,
            direction: if value("way") == HERE {
                Direction::Here
            } else {
                Direction::There
            },
            from: value("from"),
            to: value("to"),
        }),
        Purpose::Rename(machine) => vec![Command::Rename {
            machine: machine.clone(),
            name: value("name"),
        }],
        Purpose::SaveSnapshot(machine) => vec![Command::SaveSnapshot {
            machine: machine.clone(),
            name: value("name"),
        }],
        Purpose::Work | Purpose::Own(_) | Purpose::DeleteSnapshot | Purpose::Credentials(_) => {
            Vec::new()
        }
    }
}

pub(super) const NAMES: &str = "up to 64 letters and digits, with - _ . inside";

pub(super) fn is_name(name: &str) -> bool {
    let fits = |letter: char| letter.is_ascii_alphanumeric() || "-_.".contains(letter);
    name.len() <= 64
        && name.starts_with(|first: char| first.is_ascii_alphanumeric())
        && name.chars().all(fits)
}

/// The name in the form, once no machine has it.
fn new_name(fleet: &Fleet, form: &Form<Purpose>) -> Result<String, String> {
    let name = form.value("name").unwrap_or_default();
    if !is_name(&name) {
        return Err(NAMES.to_owned());
    }
    if fleet.machines.iter().any(|one| one.name == name) {
        return Err("there is one of this name".to_owned());
    }
    Ok(name)
}

impl MachinesUi {
    pub(super) fn open_form(&mut self, action: Action) {
        let choices = self.choices_now();
        let names = |keys: &[MachineKey]| self.names(keys);
        let form = match action {
            Action::Create => return self.open_work(None, &choices),
            Action::Task => {
                let keys = self.those(Self::can_use);
                if let [key] = &keys[..] {
                    return self.open_work(Some(key), &choices);
                }
                Form {
                    title: format!("New task for {}", names(&keys)),
                    purpose: Purpose::Task(keys),
                    fields: task_fields(&choices),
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
            Action::Rename | Action::SaveSnapshot | Action::DeleteSnapshot | Action::Files => {
                match self.care_form(action, &choices) {
                    Some(form) => form,
                    None => return,
                }
            }
            _ => {
                let keys = self.those(Self::can_use);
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
        self.show(Modal::Form(Box::new(form), Cell::default()));
    }

    /// The name of the only machine, or how many there are.
    pub(super) fn names(&self, keys: &[MachineKey]) -> String {
        match keys {
            [key] => (self.fleet.machine(key)).map_or_else(String::new, |one| one.name.clone()),
            _ => text::count(keys.len(), "machine"),
        }
    }

    /// What can be chosen, as far as it is known, with the harnesses that agents have now.
    pub(super) fn choices_now(&self) -> Choices {
        let mut choices = match &self.choices {
            Some(Ok(choices)) => choices.clone(),
            _ => Choices::default(),
        };
        for machine in &self.fleet.machines {
            for harness in machine.agents.iter().filter_map(|one| one.harness.as_ref()) {
                if choices.harnesses.iter().all(|one| one.value != *harness) {
                    choices.harnesses.push(Choice::plain(harness));
                }
            }
        }
        choices
    }

    /// Do what the open form is for, or show what is wrong in it.
    pub(crate) fn submit(&mut self, now: Instant) {
        let Some(Modal::Form(form, _)) = &mut self.modal else {
            return;
        };
        if !form.check() {
            return;
        }
        if form.purpose == Purpose::Work {
            return self.submit_work(now);
        }
        let hours = match form.hours("hours") {
            Ok(hours) => hours,
            Err(error) => return form.refuse("hours", error),
        };
        let timed = match &form.purpose {
            Purpose::Extend(keys) => Some((Ability::Extend, keys)),
            Purpose::Start(keys) => Some((Ability::Start, keys)),
            _ => None,
        };
        if let (Some(wanted), Some((ability, keys))) = (hours, timed) {
            let beyond = keys
                .iter()
                .filter_map(|key| self.fleet.provider(&key.provider))
                .filter_map(|one| one.abilities.longest_hours.get(&ability))
                .find(|longest| wanted > **longest);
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
        if matches!(form.purpose, Purpose::Credentials(_)) {
            return self.act_credential(now);
        }
        if form.purpose == Purpose::DeleteSnapshot {
            let chosen = form.value("snapshot").unwrap_or_default();
            return self.confirm_drop(&chosen, now);
        }
        if let Purpose::Rename(_) = &form.purpose
            && let Err(error) = new_name(&self.fleet, form)
        {
            return form.refuse("name", error);
        }
        if matches!(form.purpose, Purpose::SaveSnapshot(_))
            && !is_name(&form.value("name").unwrap_or_default())
        {
            return form.refuse("name", NAMES.to_owned());
        }
        let task = form.value("task").map(|text| NewTask {
            text,
            harness: form.value("harness"),
            model: form.value("model"),
            directory: form.value("directory"),
        });
        let commands = commands(form, hours, &task.unwrap_or_default());
        if let Purpose::Files(keys) = &form.purpose {
            let keys = keys.clone();
            let way = match commands.first() {
                Some(Command::Copy {
                    direction: Direction::Here,
                    ..
                }) => "from",
                _ => "to",
            };
            let title = format!("Copy files {way} {}?", self.names(&keys));
            return self.give_or_replace(title, commands, now);
        }
        let title = form.button.clone();
        self.modal = None;
        self.give_or_ask(&title, commands, now);
    }

    /// The providers that can make a machine now.
    pub(super) fn making(&self) -> impl Iterator<Item = &ProviderStatus> {
        (self.fleet.providers.iter())
            .filter(|one| one.state == ProviderState::Ready)
            .filter(|one| one.abilities.refusal(Ability::Create).is_none())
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
        self.show(Modal::Form(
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
        let Some(loses) = &own.action.loses else {
            return self.give_all(commands, now);
        };
        let commands = commands.into_iter().map(Command::agreed).collect();
        let provider = self.fleet.provider(&own.provider);
        let provider = provider.filter(|_| !own.action.of_machine);
        let items = (own.machines.iter())
            .filter_map(|key| self.fleet.machine(key))
            .map(|machine| &machine.name)
            .chain(provider.map(|provider| &provider.name))
            .map(|name| ConfirmItem::other(name.clone(), loses.clone()))
            .collect();
        let title = if own.action.of_machine {
            format!("{}: {}?", own.action.title, self.names(&own.machines))
        } else {
            format!("{}?", own.action.title)
        };
        let action = &own.action;
        self.ask_first(title, &action.about, items, &action.title, commands, now);
    }
}

//! Starting work: what is to be done, and where. One form asks for both, and leads into the session.
use std::{cell::Cell, collections::BTreeSet, time::Instant};

use bcode_machines_ui_models::{
    Ability, Choice, Choices, Command, Configured, Disk, Doing, Fleet, Life, MachineKey,
    MachineStatus, NewMachine, NewTask, OffUntil, ProviderState, ProviderStatus, Reach, SessionKey,
};

use super::{
    Focus, MachinesUi, Tab, Target, Tone,
    forms::{NAMES, is_name, nothing, task_fields},
};
use crate::{
    form::{Control, Field, Form, Place, Spot},
    host::Outcome,
    keymap::Action,
    modal::{Modal, Purpose},
    operation::Operation,
    text,
};

/// Nothing may be made before the settings are known.
const READING: &str = "the settings are still being read. Try again in a moment";
/// No provider declares prices.
const NO_PRICE: &str = "price not known";
/// Of a provider that can be used after a sign-in.
const SIGN_IN: &str = "sign in first";

impl Begun {
    /// What this was to start.
    fn of(operation: &Operation) -> Self {
        let why = operation.failure.as_ref();
        Self {
            text: operation.task().unwrap_or_default().to_owned(),
            machine: match &operation.command {
                Command::Create(new) => Some(new.name.clone()),
                _ => None,
            },
            on: match &operation.command {
                Command::Task { machine, .. } => Some(machine.clone()),
                _ => None,
            },
            why: why.and_then(|why| Some(why.lines().next()?.to_owned())),
            operation: Some(operation.id),
        }
    }
}

/// What belongs to a new machine only, before what a provider has of its own.
const OF_NEW: [&str; 3] = ["name", "profile", "hours"];

/// The field for what this provider has of its own.
fn own(id: &str, provider: &str) -> String {
    format!("{id}.{provider}")
}

/// Work that was described, with where it belongs.
#[derive(Clone, Debug, Default)]
pub struct Begun {
    text: String,
    /// The name of the machine that was to be made for it, which may be there by now.
    machine: Option<String>,
    /// The machine that was there already and was to do it.
    on: Option<MachineKey>,
    /// Why it was not started there.
    why: Option<String>,
    /// The operation that failed.
    pub(super) operation: Option<u64>,
}

/// What the settings say about the new machine that the form describes.
fn configured(form: &Form<Purpose>) -> Option<&Configured> {
    let profile = form.value("profile");
    let spot = form.field("where").and_then(Field::spot)?;
    spot.configured.iter().find(|one| one.profile == profile)
}

/// What the chosen place costs, and when its machine ends.
fn terms(form: &Form<Purpose>) -> Option<String> {
    let spot = form.field("where").and_then(Field::spot)?;
    let Place::New { size, .. } = &spot.place else {
        return Some(spot.terms.clone());
    };
    let known = configured(form);
    let hours = form.hours("hours").ok().flatten();
    let ends = hours
        .or_else(|| known.map(|known| known.hours))
        .map_or_else(
            || "ends by itself as configured".to_owned(),
            |hours| format!("ends by itself after {hours}h"),
        );
    let size = known
        .filter(|_| size.is_none())
        .and_then(|known| known.size.as_ref());
    let size = size.map(|size| format!("size {size}"));
    let parts = [size, Some(spot.terms.clone()), Some(ends)];
    Some(parts.into_iter().flatten().collect::<Vec<_>>().join(" · "))
}

/// Bring everything in line with the chosen place: the title and what is told of it, the fields that
/// count there, and those behind "More" once that is open.
pub(super) fn suit_work(form: &mut Form<Purpose>) {
    if form.purpose != Purpose::Work {
        return;
    }
    for field in &mut form.fields {
        field.forget_other_place();
    }
    let spot = form.field("where").and_then(Field::spot);
    let place = spot.map(|spot| spot.place.clone());
    form.title = match (spot, &place) {
        (Some(spot), Some(Place::On(_))) => format!("Start work on {}", spot.name),
        (Some(spot), _) => format!("Start work at {}", spot.name),
        (None, _) => "Start work".to_owned(),
    };
    let about = match (form.value("task"), &place) {
        // Below a text it would only take room.
        (Some(_), _) => "",
        (None, Some(Place::New { .. })) => "Empty: makes a machine, and Bcode opens there",
        (None, Some(Place::On(_))) => "Empty: Bcode opens there",
        (None, None) => "What an agent is to do",
    };
    let terms = terms(form);
    let hours = configured(form).map(|known| known.hours);
    for field in &mut form.fields {
        match &*field.id {
            "task" => about.clone_into(&mut field.help),
            "where" => {
                field.help = terms.clone().unwrap_or_else(|| "Choose a place".to_owned());
            }
            _ => {}
        }
    }
    let counts = |id: &str| match (&place, id) {
        (_, "harness" | "model" | "directory") => true,
        (Some(Place::New { provider, .. }), id) => {
            OF_NEW.contains(&id)
                || [own("disk", provider), own("place", provider)].contains(&id.to_owned())
        }
        _ => false,
    };
    let Some(more) = form.fields.iter().position(|field| field.id == "more") else {
        return;
    };
    let open = form.fields[more].is_open();
    let (mut set, mut unset) = (Vec::new(), Vec::new());
    for field in &mut form.fields[more + 1..] {
        let counts = counts(&field.id);
        field.hidden = !open || !counts;
        if counts {
            let label = field.label.to_lowercase();
            match (field.value(), hours) {
                (Some(_), _) => {
                    set.push(format!("{label} {}", field.shown().unwrap_or_default()));
                }
                (None, Some(hours)) if field.id == "hours" => set.push(format!("{label} {hours}")),
                (None, _) => unset.push(label),
            }
        }
    }
    let unset = (!unset.is_empty()).then(|| format!("{} as configured", unset.join(", ")));
    let set = (!set.is_empty()).then(|| set.join(", "));
    form.fields[more].help = [set, unset]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join("; ");
}

/// A name for a machine that got none, which no other has: what the work is on, with a number.
fn free_name(project: Option<&str>, taken: &BTreeSet<&str>) -> String {
    let fits = |letter: &char| letter.is_ascii_alphanumeric() || "-_.".contains(*letter);
    let base: String = project
        .unwrap_or_default()
        .chars()
        .filter(fits)
        .take(50)
        .collect();
    let base = base.trim_matches(|letter: char| !letter.is_ascii_alphanumeric());
    let base = if base.is_empty() { "work" } else { base };
    let mut names = (1_u32..).map(|number| format!("{base}-{number}"));
    names
        .find(|name| !taken.contains(&**name))
        .unwrap_or_default()
}

/// What a machine does now, and how good that is for more work: the lower, the better.
fn at_work(machine: &MachineStatus) -> (u8, &'static str) {
    let does = |what: fn(Doing) -> bool| machine.agents.iter().any(|agent| what(agent.doing));
    if machine.life == Life::Asleep {
        (3, "asleep")
    } else if machine.off_until == Some(OffUntil::Used) {
        (3, "off, starts for it")
    } else if does(Doing::is_busy) {
        (2, "an agent works there")
    } else if machine.reach == Reach::Unasked || does(|doing| doing == Doing::Unknown) {
        (1, "not known what it does")
    } else {
        (0, "idle")
    }
}

/// New machines of one provider: as configured, and in each of its sizes.
fn new_spots(provider: &ProviderStatus, choices: &Choices) -> Vec<Spot> {
    let refusal = match &provider.state {
        ProviderState::NotSetUp(why) | ProviderState::Failing(why) if !provider.lacks_sign_in => {
            Some(why.clone())
        }
        _ => (provider.abilities.refusal(Ability::Create)).map(str::to_owned),
    };
    let configured = choices.configured.iter();
    let configured: Vec<_> = configured
        .filter(|one| one.provider == provider.id)
        .cloned()
        .collect();
    let terms = if provider.lacks_sign_in {
        SIGN_IN
    } else {
        NO_PRICE
    };
    let spot = |size: Option<&Choice>, name: String, label: String| Spot {
        place: Place::New {
            provider: provider.id.clone(),
            size: size.map(|size| size.value.clone()),
        },
        group: "A new machine",
        name,
        label,
        // It is the same for all of its sizes.
        room: size.is_none().then(|| {
            let left = provider.allowance.as_ref().map(text::left);
            left.unwrap_or_else(|| terms.to_owned())
        }),
        refusal: refusal.clone(),
        terms: terms.to_owned(),
        configured: configured.clone(),
    };
    let sizes = match &refusal {
        None => &provider.abilities.sizes[..],
        Some(_) => &[],
    };
    let usual = if sizes.is_empty() {
        provider.name.clone()
    } else {
        format!("{} · as configured", provider.name)
    };
    let mut spots = vec![spot(None, provider.name.clone(), usual)];
    spots.extend(sizes.iter().map(|size| {
        let name = format!("{} · {}", provider.name, size.label);
        let about = size.about.as_ref();
        let about = about.map_or_else(String::new, |about| format!(", {about}"));
        spot(Some(size), name.clone(), format!("{name}{about}"))
    }));
    spots
}

impl MachinesUi {
    /// Why nothing is known yet of what the settings say, without which nothing may be made.
    pub(super) fn no_choices(&self) -> Option<String> {
        match &self.choices {
            Some(Ok(_)) => None,
            Some(Err(why)) => Some(format!("the settings could not be read: {why}")),
            None => Some(READING.to_owned()),
        }
    }

    /// The form, with this machine chosen or else a new one.
    pub(super) fn open_work(&mut self, on: Option<&MachineKey>, choices: &Choices) {
        let begun = self.take_begun();
        // It may have been made before the start failed. Another one would cost once more.
        let made = begun.machine.as_ref().and_then(|name| {
            let mut machines = self.fleet.machines.iter();
            let made = machines.find(|one| one.name == *name && Self::can_use(one))?;
            Some(made.key.clone())
        });
        // Why it failed there says nothing about another place.
        let failed_on = made.clone().or_else(|| begun.on.clone());
        let on = on.cloned().or(made);
        let place = on.map(Place::On).or_else(|| self.usual_place(choices));
        let mut form = self.work_form(choices, place.as_ref(), &[]);
        for field in &mut form.fields {
            match &*field.id {
                "task" => *field = Field::text("task", "What is to be done?", &begun.text, 6),
                "where" if matches!(field.place(), Some(Place::On(key)) if Some(key) == failed_on.as_ref()) =>
                {
                    field.error =
                        (begun.why.as_ref()).map(|why| format!("It failed before: {why}"));
                }
                _ => {}
            }
        }
        suit_work(&mut form);
        self.work = Some(begun);
        self.show(Modal::Form(Box::new(form), Cell::default()));
    }

    /// Where new machines are made: at the provider that is configured, else the only one, else the
    /// one that was chosen last. Nowhere when nobody said which of several.
    fn usual_place(&self, choices: &Choices) -> Option<Place> {
        let making: Vec<_> = self.making().map(|one| &one.id).collect();
        let provider = match (&choices.usual_provider, &making[..]) {
            (Some(usual), _) => usual,
            (None, [only]) => *only,
            (None, _) => choices.last_provider.as_ref()?,
        };
        Some(Place::New {
            provider: provider.clone(),
            size: None,
        })
    }

    /// The form as everything is now. Machines that were shown `before` keep their order.
    fn work_form(
        &self,
        choices: &Choices,
        place: Option<&Place>,
        before: &[Place],
    ) -> Form<Purpose> {
        let spots = self.spots(choices, before);
        let mut each = spots.iter();
        let chosen = each.position(|spot| spot.refusal.is_none() && Some(&spot.place) == place);
        let mut fields = vec![
            Field::text("task", "What is to be done?", "", 6),
            Field::places("where", "Where", spots, chosen),
            Field::fold("more", "More"),
        ];
        fields.extend(self.more_fields(choices));
        Form {
            title: String::new(),
            purpose: Purpose::Work,
            fields,
            focus: 0,
            button: "Start".to_owned(),
        }
    }

    /// Show in the open form what changed meanwhile. Whatever was typed and chosen stays, and what
    /// cannot be chosen any more is not replaced by anything else.
    pub(super) fn renew_work(&mut self) {
        if !matches!(&self.modal, Some(Modal::Form(form, _)) if form.purpose == Purpose::Work) {
            return;
        }
        let choices = self.choices_now();
        let Some(Modal::Form(old, scroll)) = self.modal.take() else {
            return;
        };
        let spot = old.field("where").and_then(Field::spot);
        let (place, name) = (
            spot.map(|spot| spot.place.clone()),
            spot.map(|spot| spot.name.clone()),
        );
        let shown = old.field("where").map(|field| match &field.control {
            Control::Places { spots, .. } => spots.iter().map(|spot| spot.place.clone()).collect(),
            _ => Vec::new(),
        });
        let mut form = self.work_form(&choices, place.as_ref(), &shown.unwrap_or_default());
        let focus = old.focused().map(|field| field.id.clone());
        for field in old.fields {
            if let Some(new) = form.fields.iter_mut().find(|one| one.id == field.id) {
                new.take_over(field);
            }
        }
        if let Some(name) = name
            && form.field("where").and_then(Field::spot).is_none()
            && let Some(field) = form.fields.iter_mut().find(|one| one.id == "where")
        {
            field.error = Some(format!("{name} cannot take work any more"));
        }
        form.focus = match focus {
            // One that is gone belonged to the place.
            Some(id) => (form.fields.iter().position(|one| one.id == id)).unwrap_or(1),
            None => form.fields.len(),
        };
        suit_work(&mut form);
        self.modal = Some(Modal::Form(Box::new(form), scroll));
    }

    /// Where work can go: new machines of every provider in each size, and those that run, idle ones
    /// first.
    fn spots(&self, choices: &Choices, before: &[Place]) -> Vec<Spot> {
        let mut makers: Vec<_> = (self.fleet.providers.iter())
            .filter(|one| !one.existing)
            .collect();
        makers.sort_by_key(|one| {
            (
                one.state != ProviderState::Ready,
                choices.usual_provider.as_ref() != Some(&one.id),
            )
        });
        let makers = makers.into_iter();
        let mut spots: Vec<_> = makers.flat_map(|one| new_spots(one, choices)).collect();
        let mut running: Vec<_> = (self.fleet.machines.iter())
            .filter(|one| Self::can_use(one))
            .map(|one| self.running_spot(one))
            .collect();
        running.sort_by(|(one, a), (other, b)| (one, &a.name).cmp(&(other, &b.name)));
        // Nothing moves while somebody chooses.
        running.sort_by_key(|(_, spot)| {
            let shown = before.iter().position(|place| *place == spot.place);
            shown.unwrap_or(before.len())
        });
        spots.extend(running.into_iter().map(|(_, spot)| spot));
        spots
    }

    /// A machine that is there, with how good it is for more work.
    fn running_spot(&self, machine: &MachineStatus) -> (u8, Spot) {
        let provider = self.fleet.provider(&machine.key.provider);
        let provider = provider.map_or(&machine.key.provider, |provider| &provider.name);
        let left = (machine.stops_at).map(|ends| text::span(ends.saturating_sub(self.host.now())));
        let terms = match (&left, machine.existing) {
            (_, true) => "a computer of your own".to_owned(),
            (Some(left), _) => format!("{NO_PRICE} · ends in {left}"),
            (None, _) => format!("{NO_PRICE} · no end is known"),
        };
        let (rank, does) = at_work(machine);
        let spot = Spot {
            place: Place::On(machine.key.clone()),
            group: "A machine that you have",
            name: machine.name.clone(),
            label: format!("{} · {provider}, {does}", machine.name),
            room: left.map(|left| format!("{left} left")),
            refusal: None,
            terms,
            configured: Vec::new(),
        };
        (rank, spot)
    }

    /// Everything else, which is as configured unless somebody says otherwise.
    fn more_fields(&self, choices: &Choices) -> Vec<Field> {
        let taken = self.taken();
        let name = free_name(choices.project.as_deref(), &taken);
        let mut fields = vec![Field::text("name", "Name", "", 1).help(format!("Empty: {name}"))];
        if !choices.profiles.is_empty() {
            let mut profiles = choices.profiles.clone();
            if choices.usual_profile.is_none() {
                profiles.insert(0, nothing("none"));
            }
            let usual = choices.usual_profile.as_deref();
            fields.push(Field::pick("profile", "Profile", profiles, usual));
        }
        fields.push(
            Field::text("hours", "Hours", "", 1)
                .help("Until it stops by itself. Empty: as configured, else 2"),
        );
        for provider in self.making() {
            for (id, label, mut options) in [
                ("disk", "Disk", self.disks(provider, choices)),
                ("place", "Place", provider.abilities.places.clone()),
            ] {
                if !options.is_empty() {
                    options.insert(0, nothing("as configured"));
                    fields.push(Field::pick(own(id, &provider.id), label, options, None));
                }
            }
        }
        fields.extend(task_fields(choices).into_iter().skip(1));
        fields
    }

    /// The names of machines, also of those that are being made.
    fn taken(&self) -> BTreeSet<&str> {
        let made = self.fleet.machines.iter().map(|one| &*one.name);
        let making = self.operations.iter().filter(|one| one.runs());
        let making = making.filter_map(|one| match &one.command {
            Command::Create(new) => Some(&*new.name),
            _ => None,
        });
        made.chain(making).collect()
    }

    /// The disks that a new machine of this provider can begin with.
    fn disks(&self, provider: &ProviderStatus, choices: &Choices) -> Vec<Choice> {
        let choice = |kind: &str, name: &str, label: String| Choice {
            value: format!("{kind}:{}/{name}", provider.id),
            label,
            about: None,
        };
        let kept = choices.snapshots.iter();
        let kept = kept.filter(|one| one.ready && one.provider == provider.id);
        let kept = kept.map(|one| choice("snapshot", &one.name, format!("snapshot {}", one.name)));
        let copies = provider.abilities.refusal(Ability::Copy).is_none();
        let machines = (self.fleet.machines.iter())
            .filter(|one| copies && !one.existing && one.key.provider == provider.id);
        let of_machines =
            machines.map(|one| choice("machine", &one.name, format!("copy of {}", one.name)));
        kept.chain(of_machines).collect()
    }

    /// What to begin with: the last text that was not started, or else the last start that failed.
    fn take_begun(&mut self) -> Begun {
        // The question before it was answered with no.
        let asked = self.work.take().filter(|work| !work.text.is_empty());
        self.begun.extend(asked);
        self.begun.pop().unwrap_or_else(|| {
            let mut operations = self.operations.iter().rev().filter(|one| one.enters);
            let failed = operations.find(|one| one.failure.is_some());
            failed.map_or_else(Begun::default, Begun::of)
        })
    }

    /// Keep what an operation was to start, when that goes away without having started it.
    pub(super) fn keep_task(&mut self, operation: &Operation) {
        let known = |one: &Begun| one.operation == Some(operation.id);
        if operation.enters && operation.task().is_some() && !self.begun.iter().any(known) {
            self.begun.push(Begun {
                operation: None,
                ..Begun::of(operation)
            });
        }
    }

    /// Keep what was written for when the form is opened again.
    pub(super) fn leave_work(&mut self) {
        self.write_work();
        if let Some(Modal::Form(form, _)) = &self.modal
            && form.purpose == Purpose::Work
            && let Some(work) = self.work.take()
        {
            let failed = self
                .operations
                .iter()
                .find(|one| Some(one.id) == work.operation);
            let same = failed.is_some_and(|one| one.task() == Some(&*work.text));
            // An operation that failed keeps its own.
            if !work.text.is_empty() && !same {
                self.begun.push(work);
            }
        }
    }

    /// Note what is written now.
    fn write_work(&mut self) {
        if let Some(Modal::Form(form, _)) = &self.modal
            && form.purpose == Purpose::Work
            && let Some(work) = &mut self.work
        {
            work.text = form.value("task").unwrap_or_default();
        }
    }

    /// Start what the form says, or show what is wrong in it.
    pub(super) fn submit_work(&mut self, now: Instant) {
        let unread = self.no_choices();
        let project = match &self.choices {
            Some(Ok(choices)) => choices.project.clone(),
            _ => None,
        };
        let free = free_name(project.as_deref(), &self.taken());
        let Some(Modal::Form(form, _)) = &mut self.modal else {
            return;
        };
        let Some(place) = form.field("where").and_then(Field::place).cloned() else {
            return form.refuse("where", "choose one: a place is needed");
        };
        let task = form.value("task").map(|text| NewTask {
            text,
            harness: form.value("harness"),
            model: form.value("model"),
            directory: form.value("directory"),
        });
        let command = match place {
            Place::On(machine) => {
                if !self.fleet.machine(&machine).is_some_and(Self::can_use) {
                    return form.refuse("where", "it cannot be reached now");
                }
                let Some(task) = task else {
                    self.work = None;
                    self.modal = None;
                    return self.leave_for(self.host.open_machine(machine));
                };
                Command::Task { machine, task }
            }
            Place::New { provider, size } => {
                if let Some(why) = unread {
                    return form.refuse("where", why);
                }
                // The form stays as it is, for when the user comes back.
                if (self.fleet.provider(&provider)).is_some_and(|one| one.lacks_sign_in) {
                    return self.leave_for(self.host.sign_in(provider));
                }
                match new_machine(&self.fleet, form, provider, size, free, task) {
                    Ok(new) => Command::Create(new),
                    Err((id, error)) => return form.refuse(&id, error),
                }
            }
        };
        // A question may come first, and what was written is not lost with a "no".
        self.write_work();
        self.modal = None;
        if let (Command::Create(NewMachine { provider, .. }), Some(Ok(choices))) =
            (&command, &mut self.choices)
            && provider.is_some()
        {
            choices.last_provider.clone_from(provider);
        }
        self.give_or_ask("Start work", vec![command], now);
    }

    /// Whether the user still looks at what this is about, and does nothing else.
    pub(super) fn looks_at(&self, operation: &Operation) -> bool {
        let is_it = self.selected == Some(Target::New(operation.id))
            || (self.selected_machine()).is_some_and(|machine| operation.is_about(machine));
        is_it && self.modal.is_none() && matches!(self.focus, Focus::List | Focus::Detail)
    }

    /// Lead into what was started, when the user waits for it, and otherwise tell that it is ready.
    pub(super) fn enter(
        &mut self,
        operation: &Operation,
        outcome: &Outcome,
        waits: bool,
        now: Instant,
    ) {
        let name = &operation.name;
        let key = operation.machine().cloned().or_else(|| {
            let made = (self.fleet.machines.iter()).find(|one| operation.is_about(one));
            made.map(|one| one.key.clone())
        });
        let has_task = operation.task().is_some();
        let (ready, next, then) = if has_task {
            ("the agent has the task", Action::Open, "opens it")
        } else {
            ("it is ready", Action::Task, "starts work")
        };
        let Some(machine) = key.clone().filter(|_| waits) else {
            // Where the user is at this machine, another agent of it may be shown, and stays.
            let here = has_task && self.selected_machine().map(|one| &one.key) == key.as_ref();
            let next = self.keys.get(&next).filter(|_| !here);
            let next = next.map_or_else(String::new, |key| format!(". There, {key} {then}"));
            if let (false, Some(machine), Some(session)) = (here, key, &outcome.session) {
                self.tasked.insert(machine, session.clone());
            }
            return self.say(format!("{name}: {ready}{next}"), Tone::Done, now);
        };
        self.say(format!("{name}: {ready}"), Tone::Done, now);
        if let Some(session) = &outcome.session {
            // Not another agent there, which may have been shown before.
            self.selected = Some(Target::Agent(machine.clone(), session.clone()));
            self.led = Some(session.clone());
        }
        match &outcome.session {
            Some(session) if self.host.can_open() => {
                let session = session.clone();
                self.leave_for(self.host.open_session(SessionKey { machine, session }));
            }
            None if !has_task => self.leave_for(self.host.open_machine(machine)),
            // Its conversation is beside the list.
            _ => {
                self.tab = Tab::Conversation;
                self.focus = Focus::Detail;
            }
        }
    }
}

/// The new machine that the form describes, or the field that is wrong and why.
fn new_machine(
    fleet: &Fleet,
    form: &Form<Purpose>,
    provider: String,
    size: Option<String>,
    free: String,
    task: Option<NewTask>,
) -> Result<NewMachine, (String, String)> {
    let wrong = |id: &str, why: String| (id.to_owned(), why);
    let name = match form.value("name") {
        None => free,
        Some(name) if !is_name(&name) => return Err(wrong("name", NAMES.to_owned())),
        Some(name) if fleet.machines.iter().any(|one| one.name == name) => {
            return Err(wrong("name", "there is one of this name".to_owned()));
        }
        Some(name) => name,
    };
    let Some(known) = configured(form) else {
        // This provider has only just been found.
        return Err(wrong("where", READING.to_owned()));
    };
    let hours = form.hours("hours").map_err(|why| wrong("hours", why))?;
    let longest = fleet.provider(&provider).and_then(|one| {
        let longest = one.abilities.longest_hours.get(&Ability::Create);
        longest.copied()
    });
    if let (Some(hours), Some(longest)) = (hours, longest)
        && hours > longest
    {
        return Err(wrong("hours", format!("at most {longest}")));
    }
    let disk = form.value(&own("disk", &provider)).and_then(|value| {
        let (kind, named) = value.split_once(':')?;
        Some(if kind == "snapshot" {
            Disk::Snapshot(named.to_owned())
        } else {
            Disk::Machine(named.to_owned())
        })
    });
    Ok(NewMachine {
        name,
        profile: form.value("profile"),
        size,
        place: form.value(&own("place", &provider)),
        // Without its name, a size and a project of the settings count too.
        provider: known.named.then_some(provider),
        disk,
        hours,
        task,
    })
}

#[cfg(test)]
mod tests {
    use super::free_name;

    #[test]
    fn a_name_is_of_the_project_and_free() {
        let taken = ["web-1", "web-2", "work-1"].into();
        assert_eq!(free_name(Some("web"), &taken), "web-3");
        assert_eq!(free_name(None, &taken), "work-2");
        assert_eq!(free_name(Some("買い物"), &taken), "work-2");
        assert_eq!(free_name(Some(".github"), &taken), "github-1");
        let long = "a".repeat(200);
        assert!(super::is_name(&free_name(Some(&long), &taken)));
    }
}

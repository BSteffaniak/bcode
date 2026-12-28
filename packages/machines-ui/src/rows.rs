//! Which rows the list has: filtered, grouped and with the most urgent first.
use std::collections::BTreeMap;

use bcode_machines_ui_models::{
    Command, Fleet, Life, MachineKey, MachineStatus, MachineUse, Relevance, Standing,
};

use crate::operation::Operation;

/// What the machines are grouped by.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Grouping {
    /// How urgent they are.
    #[default]
    State,
    /// Who runs them.
    Provider,
    /// Kind of machine.
    Profile,
    /// The repository they were made for.
    Repository,
}

impl Grouping {
    /// The one after this.
    #[must_use]
    pub const fn next(self) -> Self {
        match self {
            Self::State => Self::Provider,
            Self::Provider => Self::Profile,
            Self::Profile => Self::Repository,
            Self::Repository => Self::State,
        }
    }

    /// What it is called.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::State => "state",
            Self::Provider => "provider",
            Self::Profile => "profile",
            Self::Repository => "repository",
        }
    }
}

/// Head of the machines that somebody should look at.
pub const NEEDING: &str = "needs somebody";

/// One row of the list. The numbers are positions in the fleet.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Row {
    /// The head of a group.
    Group { label: String, count: usize },
    /// A machine that is being created and that its provider does not list yet, or something else
    /// that is done with no machine.
    New { operation: u64 },
    /// A machine, with its agent when it has one.
    Machine { machine: usize },
    /// One of several agents of the machine above.
    Agent { machine: usize, agent: usize },
    /// The agents of the machine above that are history. The first of them is what the row is about,
    /// and once that is selected, each has a row of its own.
    Older {
        machine: usize,
        agent: usize,
        count: usize,
    },
}

/// What a row is about, which stays the same while rows move.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum Target {
    New(u64),
    Machine(MachineKey),
    Agent(MachineKey, String),
}

impl Row {
    pub fn target(&self, fleet: &Fleet) -> Option<Target> {
        match self {
            Self::Group { .. } => None,
            Self::New { operation } => Some(Target::New(*operation)),
            Self::Machine { machine } => {
                Some(Target::Machine(fleet.machines.get(*machine)?.key.clone()))
            }
            Self::Agent { machine, agent } | Self::Older { machine, agent, .. } => {
                let machine = fleet.machines.get(*machine)?;
                let agent = machine.agents.get(*agent)?;
                Some(Target::Agent(machine.key.clone(), agent.id.clone()))
            }
        }
    }
}

/// What a count in the head is of.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Only {
    /// Machines in this state, or with an agent in it that is not history.
    Standing(Standing),
    /// Machines that are used like this.
    Used(MachineUse),
}

impl Only {
    fn admits(self, machine: &MachineStatus) -> bool {
        match self {
            Self::Used(used) => machine.used() == used,
            Self::Standing(only) => {
                machine.standing() == only
                    || (machine.standing() <= Standing::Working
                        && machine
                            .present_agents()
                            .any(|agent| Standing::of_agent(agent) == only))
            }
        }
    }
}

/// Which machines are shown.
#[derive(Clone, Debug, Default)]
pub struct Filter {
    /// Words that must all occur.
    pub text: String,
    /// Only those that a count in the head is of.
    pub only: Option<Only>,
}

impl Filter {
    /// Whether something is searched for, which history may be as well.
    fn searches(&self) -> bool {
        !self.text.trim().is_empty()
    }

    fn admits(&self, fleet: &Fleet, machine: &MachineStatus) -> bool {
        self.only.is_none_or(|only| only.admits(machine)) && self.finds(fleet, machine)
    }

    fn finds(&self, fleet: &Fleet, machine: &MachineStatus) -> bool {
        let text = self.text.to_lowercase();
        let mut words = text.split_whitespace().peekable();
        if words.peek().is_none() {
            return true;
        }
        let mut about = vec![
            machine.name.as_str(),
            machine.standing().label(),
            provider_name(fleet, machine),
        ];
        about.extend(
            [
                &machine.profile,
                &machine.project,
                &machine.repository,
                &machine.detail,
            ]
            .into_iter()
            .flatten()
            .map(String::as_str),
        );
        about.extend(machine.layers.iter().map(String::as_str));
        for agent in &machine.agents {
            about.push(&agent.title);
            // Nobody who looks for what failed means what is history.
            if !agent.is_past() {
                about.push(Standing::of_agent(agent).label());
            }
            about.extend(
                [
                    &agent.branch,
                    &agent.harness,
                    &agent.model,
                    &agent.directory,
                    &agent.activity,
                ]
                .into_iter()
                .flatten()
                .map(String::as_str),
            );
        }
        let about = about.join("\n").to_lowercase();
        words.all(|word| about.contains(word))
    }
}

/// How a machine's provider is called.
pub fn provider_name<'a>(fleet: &'a Fleet, machine: &'a MachineStatus) -> &'a str {
    fleet
        .providers
        .iter()
        .find(|provider| provider.id == machine.key.provider)
        .map_or(&machine.key.provider, |provider| &provider.name)
}

/// The rows to show.
pub fn rows(
    fleet: &Fleet,
    operations: &[Operation],
    grouping: Grouping,
    filter: &Filter,
    selected: Option<&Target>,
) -> Vec<Row> {
    let mut rows = Vec::new();
    let new: Vec<_> = operations
        .iter()
        .filter(|operation| operation.machine().is_none())
        .filter(|operation| {
            !fleet
                .machines
                .iter()
                .any(|machine| operation.is_about(machine))
        })
        .collect();
    if !new.is_empty() {
        let creates = |operation: &&Operation| matches!(operation.command, Command::Create(_));
        let label = if new.iter().all(creates) {
            "being created"
        } else {
            "being done"
        };
        rows.push(Row::Group {
            label: label.to_owned(),
            count: new.len(),
        });
        rows.extend(new.iter().map(|operation| Row::New {
            operation: operation.id,
        }));
    }
    // The first part keeps groups in order: urgent states first, and machines without a value last.
    let mut groups: BTreeMap<(usize, String), Vec<usize>> = BTreeMap::new();
    for (index, machine) in fleet.machines.iter().enumerate() {
        if !filter.admits(fleet, machine) {
            continue;
        }
        let named = |value: Option<&String>, none: &str| {
            value.map_or_else(|| (1, none.to_owned()), |value| (0, value.clone()))
        };
        let group = match grouping {
            Grouping::State => {
                // Each row has its own state, so the heads only tell what to look at.
                let leads = machine.leading_agent().map(|agent| agent.relevance);
                if machine.needs_somebody() {
                    (0, NEEDING.to_owned())
                } else if machine.life == Life::Running && leads == Some(Relevance::Works) {
                    (1, "working".to_owned())
                } else if machine.life.is_off() {
                    (3, "off".to_owned())
                } else {
                    (2, "without work".to_owned())
                }
            }
            Grouping::Provider => (0, provider_name(fleet, machine).to_owned()),
            Grouping::Profile => named(machine.profile.as_ref(), "no profile"),
            Grouping::Repository => named(machine.repository.as_ref(), "no repository"),
        };
        groups.entry(group).or_default().push(index);
    }
    for ((_, label), mut machines) in groups {
        machines.sort_by_key(|index| {
            let machine = &fleet.machines[*index];
            // One that waits for a limit goes on by itself, whatever its state is called.
            let rests = !machine.needs_somebody();
            let standing = machine.needs().unwrap_or_else(|| machine.standing());
            (rests, standing, machine.name.clone())
        });
        rows.push(Row::Group {
            label,
            count: machines.len(),
        });
        for machine in machines {
            rows.push(Row::Machine { machine });
            push_agents(&mut rows, fleet, machine, filter, selected);
        }
    }
    rows
}

/// The rows of the agents of a machine, below its own. An only one that is not history is told of in
/// the row of the machine.
fn push_agents(
    rows: &mut Vec<Row>,
    fleet: &Fleet,
    index: usize,
    filter: &Filter,
    selected: Option<&Target>,
) {
    let machine = &fleet.machines[index];
    let agents = &machine.agents;
    if agents.len() < 2 || machine.standing() >= Standing::Changing {
        return;
    }
    let row = |agent: usize| Row::Agent {
        machine: index,
        agent,
    };
    let mut order: Vec<_> = (0..agents.len()).collect();
    order.sort_by_key(|agent| agents[*agent].relevance);
    let (past, present): (Vec<_>, Vec<_>) =
        (order.into_iter()).partition(|at| agents[*at].is_past());
    let is_open = matches!(selected, Some(Target::Agent(key, session))
        if *key == machine.key && past.iter().any(|agent| agents[*agent].id == *session));
    if present.len() > 1 || filter.searches() {
        rows.extend(present.into_iter().map(row));
    }
    if is_open || filter.searches() {
        rows.extend(past.into_iter().map(row));
    } else if let Some(newest) = past.first() {
        // They would push the other machines off the screen.
        rows.push(Row::Older {
            machine: index,
            agent: *newest,
            count: past.len(),
        });
    }
}

/// How many machines are used, and how many are not.
pub fn uses(fleet: &Fleet) -> Vec<(MachineUse, usize)> {
    let count = |used| {
        let machines = fleet.machines.iter();
        machines.filter(|machine| machine.used() == used).count()
    };
    MachineUse::ALL
        .into_iter()
        .map(|used| (used, count(used)))
        // That nothing works is worth telling.
        .filter(|(used, count)| *count > 0 || *used == MachineUse::Works)
        .filter(|_| !fleet.machines.is_empty())
        .collect()
}

/// How many machines need somebody, by the most urgent reason of each.
pub fn needing(fleet: &Fleet) -> Vec<(Standing, usize)> {
    Standing::ALL
        .into_iter()
        .map(|standing| {
            let machines = fleet.machines.iter();
            let such = machines.filter(|machine| machine.needs() == Some(standing));
            (standing, such.count())
        })
        .filter(|(_, count)| *count > 0)
        .collect()
}

/// The machine that a target means.
pub fn machine_of<'a>(fleet: &'a Fleet, target: &Target) -> Option<&'a MachineStatus> {
    match target {
        Target::New(_) => None,
        Target::Machine(key) | Target::Agent(key, _) => fleet.machine(key),
    }
}

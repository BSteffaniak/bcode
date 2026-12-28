//! Which rows the list has: filtered, grouped and with the most urgent first.
use std::{collections::BTreeMap, ops::Range};

use bcode_machines_ui_models::{AgentStatus, Command, Fleet, MachineKey, MachineStatus, Standing};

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
    /// Older agents of the machine above that are done. The first of them is what the row is about,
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

/// Which machines are shown.
#[derive(Clone, Debug, Default)]
pub struct Filter {
    /// Words that must all occur.
    pub text: String,
    /// Only machines in this state, or with an agent in it.
    pub only: Option<Standing>,
}

impl Filter {
    fn is_empty(&self) -> bool {
        self.only.is_none() && self.text.trim().is_empty()
    }

    fn admits(&self, fleet: &Fleet, machine: &MachineStatus) -> bool {
        let standing = self.only.is_none_or(|only| {
            machine.standing() == only
                || (machine.standing() <= Standing::Working
                    && machine
                        .agents
                        .iter()
                        .any(|agent| Standing::of_agent(agent) == only))
        });
        standing && self.finds(fleet, machine)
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
            about.push(Standing::of_agent(agent).label());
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
                let standing = machine.standing();
                if standing.needs_somebody() {
                    (0, NEEDING.to_owned())
                } else if standing == Standing::Working {
                    (1, "working".to_owned())
                } else if machine.life.is_off() {
                    (3, "off".to_owned())
                } else {
                    (2, "on, without work".to_owned())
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
            (machine.standing(), machine.name.clone())
        });
        rows.push(Row::Group {
            label,
            count: machines.len(),
        });
        for machine in machines {
            rows.push(Row::Machine { machine });
            let agents = &fleet.machines[machine].agents;
            if agents.len() < 2 || fleet.machines[machine].standing() >= Standing::Changing {
                continue;
            }
            let mut order: Vec<_> = (0..agents.len()).collect();
            order.sort_by_key(|agent| Standing::of_agent(&agents[*agent]));
            let shared = if filter.is_empty() {
                older(agents, &order, &fleet.machines[machine].key, selected)
            } else {
                0..0
            };
            let folded = (!shared.is_empty()).then(|| Row::Older {
                machine,
                agent: order[shared.start],
                count: shared.len(),
            });
            let row = |agent: &usize| Row::Agent {
                machine,
                agent: *agent,
            };
            rows.extend(order[..shared.start].iter().map(row));
            rows.extend(folded);
            rows.extend(order[shared.end..].iter().map(row));
        }
    }
    rows
}

/// Which agents, by their place in `order`, share one row: those that are done, but not the newest of
/// them. They would push the other machines off the screen.
fn older(
    agents: &[AgentStatus],
    order: &[usize],
    machine: &MachineKey,
    selected: Option<&Target>,
) -> Range<usize> {
    let is_done = |place: &usize| Standing::of_agent(&agents[order[*place]]) == Standing::Finished;
    let Some(newest) = (0..order.len()).find(is_done) else {
        return 0..0;
    };
    let start = newest + 1;
    let end = (start..order.len())
        .find(|place| !is_done(place))
        .unwrap_or(order.len());
    let is_open = matches!(selected, Some(Target::Agent(key, session))
        if key == machine && order[start..end].iter().any(|agent| agents[*agent].id == *session));
    // One row for one agent would save nothing.
    if is_open || end - start < 2 {
        0..0
    } else {
        start..end
    }
}

/// How many machines are in each state.
pub fn counts(fleet: &Fleet) -> Vec<(Standing, usize)> {
    Standing::ALL
        .into_iter()
        .map(|standing| {
            let machines = fleet
                .machines
                .iter()
                .filter(|machine| machine.standing() == standing);
            (standing, machines.count())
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

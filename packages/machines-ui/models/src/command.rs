//! What can be asked for.
use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::{MachineKey, SessionKey};

/// One thing to do on one machine.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "snake_case", tag = "command")]
pub enum Command {
    /// Answer what an agent asked.
    Answer {
        /// The agent.
        session: SessionKey,
        /// Identifier of the request.
        ask: String,
        /// The answer.
        answer: Answer,
    },
    /// Write to an agent.
    Message {
        /// The agent.
        session: SessionKey,
        /// The message.
        text: String,
    },
    /// End what an agent does now.
    Interrupt {
        /// The agent.
        session: SessionKey,
    },
    /// Give a machine a new task, in a new session.
    Task {
        /// The machine.
        machine: MachineKey,
        /// The task.
        task: NewTask,
    },
    /// Create a machine.
    Create(NewMachine),
    /// Set how long a machine stays on from now.
    Extend {
        /// The machine.
        machine: MachineKey,
        /// Hours from now.
        hours: f64,
    },
    /// Stop a machine. Its disk is kept.
    Stop {
        /// The machine.
        machine: MachineKey,
    },
    /// Start a stopped machine.
    Start {
        /// The machine.
        machine: MachineKey,
        /// Hours until it stops by itself, unless it is as configured.
        hours: Option<f64>,
    },
    /// Send the user's settings and sign-ins again.
    Sync {
        /// The machine.
        machine: MachineKey,
    },
    /// Add layers.
    Apply {
        /// The machine.
        machine: MachineKey,
        /// The layers.
        layers: Vec<String>,
    },
    /// Delete a machine with everything on it.
    Delete {
        /// The machine.
        machine: MachineKey,
    },
    /// Do what only one provider has.
    Own {
        /// The provider that declares it.
        provider: String,
        /// The machine it is done with, unless it is about the provider as a whole.
        machine: Option<MachineKey>,
        /// Identifier of the declared action.
        action: String,
        /// What was entered, by the identifiers of its parameters.
        arguments: BTreeMap<String, String>,
    },
}

impl Command {
    /// The machine it is for. One that is to be created has none yet.
    #[must_use]
    pub const fn machine(&self) -> Option<&MachineKey> {
        match self {
            Self::Answer { session, .. }
            | Self::Message { session, .. }
            | Self::Interrupt { session } => Some(&session.machine),
            Self::Task { machine, .. }
            | Self::Extend { machine, .. }
            | Self::Stop { machine }
            | Self::Start { machine, .. }
            | Self::Sync { machine }
            | Self::Apply { machine, .. }
            | Self::Delete { machine } => Some(machine),
            Self::Own { machine, .. } => machine.as_ref(),
            Self::Create(_) => None,
        }
    }

    /// What is going on while it is carried out.
    #[must_use]
    pub const fn progress(&self) -> &'static str {
        match self {
            Self::Answer { .. } => "Answering",
            Self::Message { .. } => "Sending",
            Self::Interrupt { .. } => "Interrupting",
            Self::Task { .. } => "Giving the task",
            Self::Create(_) => "Creating",
            Self::Extend { .. } => "Extending",
            Self::Stop { .. } => "Stopping",
            Self::Start { .. } => "Starting",
            Self::Sync { .. } => "Syncing",
            Self::Apply { .. } => "Adding layers",
            Self::Delete { .. } => "Deleting",
            Self::Own { .. } => "Working",
        }
    }

    /// What was achieved once it is done.
    #[must_use]
    pub const fn done(&self) -> &'static str {
        match self {
            Self::Answer { .. } => "answered",
            Self::Message { .. } => "message sent",
            Self::Interrupt { .. } => "interrupted",
            Self::Task { .. } => "task given",
            Self::Create(_) => "created",
            Self::Extend { .. } => "extended",
            Self::Stop { .. } => "stopped",
            Self::Start { .. } => "started",
            Self::Sync { .. } => "synced",
            Self::Apply { .. } => "layers added",
            Self::Delete { .. } => "deleted",
            Self::Own { .. } => "done",
        }
    }
}

/// An answer to an agent.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case", tag = "answer")]
pub enum Answer {
    /// Permit it.
    Allow {
        /// Also from now on.
        remember: bool,
    },
    /// Refuse it.
    Deny,
    /// Answers to its questions, one for each.
    Questions {
        /// In the order of the questions.
        answers: Vec<QuestionAnswer>,
    },
}

/// The answer to one question.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct QuestionAnswer {
    /// Values of the chosen options.
    pub chosen: Vec<String>,
    /// An answer in one's own words.
    pub text: Option<String>,
}

/// Work for an agent.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct NewTask {
    /// What to do.
    pub text: String,
    /// Harness, unless it is as configured.
    pub harness: Option<String>,
    /// Model, unless it is as configured.
    pub model: Option<String>,
    /// Directory on the machine, unless it is as configured.
    pub directory: Option<String>,
}

/// A machine to create.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub struct NewMachine {
    /// Its name.
    pub name: String,
    /// Kind of machine, unless it is the usual one.
    pub profile: Option<String>,
    /// Provider, unless there is only one.
    pub provider: Option<String>,
    /// Size, by the provider's name for it, unless it is as configured.
    pub size: Option<String>,
    /// Place, by the provider's name for it, unless it is as configured.
    pub place: Option<String>,
    /// Hours until it stops by itself, unless it is as configured.
    pub hours: Option<f64>,
    /// Its first task.
    pub task: Option<NewTask>,
}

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
        /// Whether the user knows what is lost. Otherwise nothing may be lost by it.
        agreed: bool,
    },
    /// Start a stopped machine.
    Start {
        /// The machine.
        machine: MachineKey,
        /// Hours until it stops by itself, unless it is as configured.
        hours: Option<f64>,
    },
    /// Let the agents go on that a usage limit stopped.
    GoOn {
        /// The machine.
        machine: MachineKey,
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
    /// Give a machine another name.
    Rename {
        /// The machine.
        machine: MachineKey,
        /// Its new name.
        name: String,
    },
    /// Bring back a machine that does not answer. Whoever asks for it knows what may be lost.
    Recover {
        /// The machine.
        machine: MachineKey,
    },
    /// Copy a file or directory to a machine or from it.
    Copy {
        /// The machine.
        machine: MachineKey,
        /// Which way.
        direction: Direction,
        /// What to copy. A path on a machine begins at the home directory there.
        from: String,
        /// Where to put it.
        to: String,
    },
    /// Keep a copy of a machine's disk apart from it.
    SaveSnapshot {
        /// The machine.
        machine: MachineKey,
        /// What to call the copy.
        name: String,
    },
    /// Delete such a copy. Machines that were made from it stay.
    DeleteSnapshot {
        /// The provider that keeps it.
        provider: String,
        /// Its name.
        name: String,
    },
    /// Ask a provider whether everything works.
    Check {
        /// The provider.
        provider: String,
    },
    /// End a credential of machines at its service, for good. Whoever asks for it knows what stops
    /// working.
    Revoke {
        /// Its fingerprint.
        fingerprint: String,
        /// What it is called.
        name: String,
        /// Whether the user says that they ended it on the page of its service.
        done: bool,
    },
    /// End the sign-in to a provider.
    SignOut {
        /// The provider.
        provider: String,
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
    /// One by which something is lost, as its provider declares, after the user agreed to that.
    Agreed {
        /// What they agreed to.
        to: Box<Self>,
        /// The files that may be replaced by it, where the user was told all of them. Another one that
        /// came since then stays.
        #[serde(default)]
        only: Option<Vec<String>>,
    },
}

impl Command {
    /// The same, after the user agreed to what is lost by it.
    #[must_use]
    pub fn agreed(self) -> Self {
        Self::Agreed {
            to: Box::new(self),
            only: None,
        }
    }

    /// The same, after the user agreed that these files are replaced, and no others.
    #[must_use]
    pub fn agreed_to(self, paths: Vec<String>) -> Self {
        Self::Agreed {
            to: Box::new(self),
            only: Some(paths),
        }
    }

    /// What is to be done, and whether the user agreed to what is lost by it.
    #[must_use]
    pub fn plain(self) -> (Self, bool) {
        match self {
            Self::Agreed { to, .. } => (to.plain().0, true),
            plain => (plain, false),
        }
    }

    /// The machine it is for. One that is to be created has none yet.
    #[must_use]
    pub fn machine(&self) -> Option<&MachineKey> {
        match self {
            Self::Agreed { to, .. } => to.machine(),
            Self::Answer { session, .. }
            | Self::Message { session, .. }
            | Self::Interrupt { session } => Some(&session.machine),
            Self::Task { machine, .. }
            | Self::Extend { machine, .. }
            | Self::Stop { machine, .. }
            | Self::Start { machine, .. }
            | Self::GoOn { machine }
            | Self::Sync { machine }
            | Self::Apply { machine, .. }
            | Self::Delete { machine }
            | Self::Rename { machine, .. }
            | Self::Recover { machine }
            | Self::Copy { machine, .. }
            | Self::SaveSnapshot { machine, .. } => Some(machine),
            Self::Own { machine, .. } => machine.as_ref(),
            Self::Create(_)
            | Self::DeleteSnapshot { .. }
            | Self::Check { .. }
            | Self::Revoke { .. }
            | Self::SignOut { .. } => None,
        }
    }

    /// The provider that it is for as a whole, and not for a machine there.
    #[must_use]
    pub fn provider(&self) -> Option<&str> {
        match self {
            Self::Agreed { to, .. } => to.provider(),
            Self::DeleteSnapshot { provider, .. }
            | Self::Check { provider }
            | Self::SignOut { provider }
            | Self::Own {
                provider,
                machine: None,
                ..
            } => Some(provider),
            _ => None,
        }
    }

    /// What is going on while it is carried out.
    #[must_use]
    pub fn progress(&self) -> &'static str {
        match self {
            Self::Agreed { to, .. } => to.progress(),
            Self::Answer { .. } => "Answering",
            Self::Message { .. } => "Sending",
            Self::Interrupt { .. } => "Interrupting",
            Self::Task { .. } => "Giving the task",
            Self::Create(_) => "Creating",
            Self::Extend { .. } => "Extending",
            Self::Stop { .. } => "Stopping",
            Self::Start { .. } => "Starting",
            Self::GoOn { .. } => "Letting agents go on",
            Self::Sync { .. } => "Syncing",
            Self::Apply { .. } => "Adding layers",
            Self::Delete { .. } => "Deleting",
            Self::Rename { .. } => "Renaming",
            Self::Recover { .. } => "Bringing back",
            Self::Copy { .. } => "Copying",
            Self::SaveSnapshot { .. } => "Saving a snapshot",
            Self::DeleteSnapshot { .. } => "Deleting the snapshot",
            Self::Check { .. } => "Checking",
            Self::Revoke { .. } => "Revoking",
            Self::SignOut { .. } => "Signing out",
            Self::Own { .. } => "Working",
        }
    }

    /// What was achieved once it is done.
    #[must_use]
    pub fn done(&self) -> &'static str {
        match self {
            Self::Agreed { to, .. } => to.done(),
            Self::Answer { .. } => "answered",
            Self::Message { .. } => "message sent",
            Self::Interrupt { .. } => "interrupted",
            Self::Task { .. } => "task given",
            Self::Create(_) => "created",
            Self::Extend { .. } => "extended",
            Self::Stop { .. } => "stopped",
            Self::Start { .. } => "started",
            Self::GoOn { .. } => "agents go on",
            Self::Sync { .. } => "synced",
            Self::Apply { .. } => "layers added",
            Self::Delete { .. } => "deleted",
            Self::Rename { .. } => "renamed",
            Self::Recover { .. } => "is being brought back",
            Self::Copy { .. } => "copied",
            Self::SaveSnapshot { .. } => "snapshot saved",
            Self::DeleteSnapshot { .. } => "snapshot deleted",
            Self::Check { .. } => "everything works",
            Self::Revoke { .. } => "revoked",
            Self::SignOut { .. } => "signed out",
            Self::Own { .. } => "done",
        }
    }
}

/// What a command would replace, or take away for something new.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct Replaced {
    /// For people, one line each. They may name less than all of it.
    pub lines: Vec<String>,
    /// All of it, as [`Command::agreed_to`] takes it.
    pub paths: Vec<String>,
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
    /// What its disk is copied from, unless it is as configured.
    #[serde(default)]
    pub disk: Option<Disk>,
    /// Hours until it stops by itself, unless it is as configured.
    pub hours: Option<f64>,
    /// Its first task.
    pub task: Option<NewTask>,
}

/// Where the disk of a new machine comes from. Both are named as `PROVIDER/NAME`.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case", tag = "from", content = "name")]
pub enum Disk {
    /// Another machine.
    Machine(String),
    /// A snapshot.
    Snapshot(String),
}

/// Which way something is copied.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Direction {
    /// From this computer to the machine.
    There,
    /// From the machine to this computer.
    Here,
}

/// Something that ends a machine, by which something may be lost.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Ending {
    /// It is turned off.
    Stop,
    /// It is deleted.
    Delete,
    /// It does not answer and is brought back.
    Recover,
}

//! Things that are being done.
use std::time::Instant;

use bcode_machines_ui_models::{Command, MachineKey, MachineStatus};
use tokio::sync::oneshot;

/// One command that was given, until it is done or its failure was seen.
#[derive(Debug)]
pub struct Operation {
    pub id: u64,
    pub command: Command,
    /// Name of its machine.
    pub name: String,
    /// What it is doing right now.
    pub step: Option<String>,
    pub started: Instant,
    /// Why it failed.
    pub failure: Option<String>,
    /// Dropping it or sending cancels the command.
    pub cancel: Option<oneshot::Sender<()>>,
}

impl Operation {
    pub const fn runs(&self) -> bool {
        self.failure.is_none()
    }

    /// Whether it is about this machine. One that is being created is known by its name.
    pub fn is_about(&self, machine: &MachineStatus) -> bool {
        match &self.command {
            Command::Create(new) => new.name == machine.name,
            command => command.machine() == Some(&machine.key),
        }
    }

    pub const fn machine(&self) -> Option<&MachineKey> {
        self.command.machine()
    }

    /// What is going on, or what went wrong.
    pub fn text(&self) -> String {
        let what = self.command.progress();
        match (&self.failure, &self.step) {
            (Some(failure), _) => format!("{what} failed: {failure}"),
            (None, Some(step)) => format!("{what}: {step}"),
            (None, None) => format!("{what}…"),
        }
    }
}

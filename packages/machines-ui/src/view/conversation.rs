//! The one place for what a conversation panel shows.
//!
//! Everything around it is the same for the panel that follows the selection and for those of one
//! agent: its title, how the agent is, what it asks, and where the user writes. What was said is
//! made here, from the conversation of exactly that panel.
use bcode_machines_ui_models::{AgentStatus, MachineStatus};

use super::detail::{Page, conversation};
use crate::{app::MachinesUi, panels::Pane};

/// What was said, for this conversation panel.
pub fn page(
    ui: &MachinesUi,
    pane: &Pane,
    machine: &MachineStatus,
    agent: Option<&AgentStatus>,
    spin: &str,
) -> Page {
    let talk = ui.talks.of(ui.session_of(pane).as_ref());
    conversation(ui, talk, machine, agent, spin)
}

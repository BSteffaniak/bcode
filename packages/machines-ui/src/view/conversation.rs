//! The one place for what a conversation panel shows.
//!
//! Everything around it is the same for the panel that follows the selection and for those of one
//! agent: its title, how the agent is, what it asks, and where the user writes. What was said is
//! made here, from the conversation of exactly that panel.
use std::{cell::RefCell, time::Instant};

use bcode_machines_ui_models::{AgentStatus, Life, MachineStatus};

use super::detail::{Page, conversation, styled};
use crate::{app::MachinesUi, host::TranscriptState, panels::Pane};

/// What was said, for this conversation panel.
pub fn page(
    ui: &MachinesUi,
    pane: &Pane,
    machine: &MachineStatus,
    agent: Option<&AgentStatus>,
    spin: &str,
    now: Instant,
) -> Page {
    let drawn = agent.and_then(|_| transcript(ui, pane, machine, now));
    drawn.unwrap_or_else(|| conversation(ui, pane, machine, agent, spin))
}

/// The conversation as Bcode draws sessions, unless there is only plain text.
fn transcript(ui: &MachinesUi, pane: &Pane, machine: &MachineStatus, now: Instant) -> Option<Page> {
    let styles = &ui.styles;
    let transcript = ui.talks.transcript(pane).map(RefCell::borrow)?;
    if transcript.is_empty() {
        // Plain text that is known already is better than nothing.
        let known = ui.talks.of(ui.session_of(pane).as_ref()).snapshot();
        if known.is_some() || !MachinesUi::can_reach(machine) {
            return None;
        }
    }
    let note = match transcript.state() {
        _ if machine.life != Life::Running => Some(styled(
            "It goes on when the machine runs again.",
            styles.muted(),
        )),
        TranscriptState::Waiting(why) => {
            Some(styled(format!("! not followed now: {why}"), styles.error()))
        }
        _ => None,
    };
    Some(Page::Transcript { note, now })
}

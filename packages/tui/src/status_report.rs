//! Tells the program that shows this terminal what the session in it is doing, through the
//! status reporters of enabled plugins.
//!
//! The status is compared after each update of the root program. Only a change reaches the
//! reporters, and their output waits for the next frame, so nothing here waits for a listener.
//! Nor does it wait for a dynamically loaded frontend: its answer comes with a later update.

use std::sync::{Arc, Weak};

use bcode_plugin_sdk::tui::{PluginTuiSessionState, PluginTuiSessionStatus};
use bcode_session_models::ModelTurnOutcome;

use super::activity::{ActivityState, model_turn_outcome_label};
use super::chat_loop::ChatLoopState;
use super::plugin_tui::{PluginTuiPresentation, status::StatusReporter};
use super::session_flow::{ActiveChat, ChatSessionAttachment};

/// What was last reported, and the output that still has to be written.
#[derive(Default)]
pub struct StatusReport {
    /// The loaded plugins that `reporters` come from; a configuration reload replaces them.
    plugins: Weak<PluginTuiPresentation>,
    reporters: Vec<StatusReporter>,
    reported: Option<PluginTuiSessionStatus>,
    output: Vec<u8>,
}

impl StatusReport {
    /// Report the status of `chat` if it changed.
    pub fn observe(&mut self, chat: &ActiveChat, loop_state: &ChatLoopState) {
        if let Some(plugins) = chat.app.shared_plugin_presentation()
            && !std::ptr::eq(self.plugins.as_ptr(), Arc::as_ptr(&plugins))
        {
            self.leave();
            self.reporters = plugins.status_reporters();
            self.plugins = Arc::downgrade(&plugins);
        }
        for reporter in &self.reporters {
            self.output.extend(reporter.take_answer());
        }
        // Until a session is open, its state is not known; the last report stays.
        if self.reporters.is_empty()
            || matches!(chat.attachment, ChatSessionAttachment::Opening { .. })
        {
            return;
        }
        let status = PluginTuiSessionStatus {
            title: chat.app.display_session_title(),
            state: session_state(chat, loop_state),
        };
        if self.reported.as_ref() != Some(&status) {
            for reporter in &self.reporters {
                self.output.extend(reporter.report(&status));
            }
            self.reported = Some(status);
        }
    }

    /// Report that the session leaves the terminal, if anything was reported.
    pub fn leave(&mut self) {
        if self.reported.take().is_some() {
            for reporter in &self.reporters {
                self.output.extend(reporter.leave());
            }
        }
    }

    /// Whether output waits for the next frame.
    pub const fn has_output(&self) -> bool {
        !self.output.is_empty()
    }

    /// The output to write now, once.
    pub fn take_output(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.output)
    }
}

/// An answer that is needed comes first: the work it holds up also counts as running.
fn session_state(chat: &ActiveChat, loop_state: &ChatLoopState) -> PluginTuiSessionState {
    if let Some(reason) = pending_answer(chat, loop_state) {
        return PluginTuiSessionState::Waiting { reason };
    }
    if *chat.app.activity() != ActivityState::Idle {
        return PluginTuiSessionState::Working;
    }
    let runtime = &chat.app.session_view_snapshot().runtime;
    match runtime.last_turn_outcome {
        None | Some(ModelTurnOutcome::Completed | ModelTurnOutcome::Cancelled) => {
            PluginTuiSessionState::Idle
        }
        Some(outcome) => PluginTuiSessionState::Failed {
            reason: runtime
                .last_turn_message
                .clone()
                .unwrap_or_else(|| model_turn_outcome_label(outcome).to_owned()),
        },
    }
}

/// What the shown session asks the user, its own requests before those routed to it.
///
/// A question that running work does not wait for is none: reported as one, it would hide a
/// later request that does stop the work.
fn pending_answer(chat: &ActiveChat, loop_state: &ChatLoopState) -> Option<String> {
    let snapshot = chat.app.session_view_snapshot();
    if let Some(permission) = snapshot
        .permissions
        .iter()
        .find(|permission| !permission.resolved)
    {
        return Some(format!("Approval needed: {}", permission.tool_name));
    }
    let idle = *chat.app.activity() == ActivityState::Idle;
    // While work runs, only the open surface tells whether the work waits for the answer.
    let shown = loop_state
        .active_interactive_surface_id()
        .filter(|_| idle || !loop_state.session_owned_surface());
    let question = snapshot
        .interactions
        .iter()
        .filter(|interaction| !interaction.resolved)
        .find(|interaction| {
            shown.map_or(idle && interaction.required, |shown| {
                interaction.interaction_id == shown
            })
        });
    if shown.is_some() || question.is_some() || !chat.app.pending_external_interactions().is_empty()
    {
        return Some(
            question
                .and_then(|question| question.title.clone())
                .unwrap_or_else(|| "Question waiting".to_owned()),
        );
    }
    loop_state
        .permission_dialog
        .is_some()
        .then(|| "Approval needed".to_owned())
}

#[cfg(test)]
#[path = "status_report_tests.rs"]
pub mod tests;

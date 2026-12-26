//! Reasoning of models behind Chat Completions.
//!
//! Compatible servers stream reasoning beside the answer as `reasoning_content` or `reasoning`.
//! [`ReasoningStream`] turns either form into the normal reasoning activity events.

use super::TurnState;
use bcode_model::ProviderTurnEvent;
use bcode_session_models::{
    ReasoningActivityEvent, ReasoningActivityStatus, ReasoningContentKind, ReasoningContentRole,
};

/// Reports streamed reasoning text as reasoning activities.
///
/// One activity spans the reasoning between two other kinds of output.
#[derive(Default)]
pub struct ReasoningStream {
    /// Text of the open activity; empty when none is open.
    open: String,
    /// Order of the open or next activity.
    order: u32,
}

impl ReasoningStream {
    /// Report streamed reasoning text.
    pub fn delta(&mut self, turn: &TurnState, text: String) {
        if text.is_empty() {
            return;
        }
        if self.open.is_empty() {
            push(
                turn,
                ReasoningActivityEvent::Started {
                    activity_id: self.activity_id(),
                    order: self.order,
                },
            );
        }
        self.open.push_str(&text);
        push(
            turn,
            ReasoningActivityEvent::PartDelta {
                activity_id: self.activity_id(),
                activity_order: self.order,
                part_id: "raw-0".to_owned(),
                kind: ReasoningContentKind::Raw,
                role: ReasoningContentRole::Detail,
                part_order: 0,
                text,
            },
        );
    }

    /// Complete the open activity, because other output or the end of the response follows it.
    pub fn finish(&mut self, turn: &TurnState) {
        if self.open.is_empty() {
            return;
        }
        push(
            turn,
            ReasoningActivityEvent::PartCompleted {
                activity_id: self.activity_id(),
                activity_order: self.order,
                part_id: "raw-0".to_owned(),
                kind: ReasoningContentKind::Raw,
                role: ReasoningContentRole::Detail,
                part_order: 0,
                text: std::mem::take(&mut self.open),
            },
        );
        push(
            turn,
            ReasoningActivityEvent::Finished {
                activity_id: self.activity_id(),
                activity_order: self.order,
                status: ReasoningActivityStatus::Completed,
            },
        );
        self.order = self.order.saturating_add(1);
    }

    fn activity_id(&self) -> String {
        format!("chat-reasoning-{}", self.order)
    }
}

fn push(turn: &TurnState, event: ReasoningActivityEvent) {
    turn.push(ProviderTurnEvent::ReasoningActivity { event });
}

#[cfg(test)]
mod tests;

//! Independent foreground outcomes, associated work, and native continuations.
//!
//! Adapter identities identify observations, never native execution authority. A terminal
//! foreground outcome does not imply that associated work or continuations have ended.
use crate::{HarnessAttemptIdentity, HarnessExecutionEvent, HarnessWorkState};

use crate::{HarnessContractError, MAX_HARNESS_ITEMS, id, text};

impl HarnessAttemptIdentity {
    /// Check identity shape, without granting delivery or execution authority.
    /// # Errors
    /// Returns an error for malformed or oversized identities.
    pub fn validate(&self) -> Result<(), HarnessContractError> {
        id(&self.submission_id)?;
        id(&self.attempt_id)
    }
}

impl HarnessWorkState {
    /// Whether this individual work item has an authoritative terminal outcome.
    #[must_use]
    pub const fn is_terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Failed | Self::Interrupted)
    }
}

impl HarnessExecutionEvent {
    /// Validate portable bounds and required native evidence shape.
    /// # Errors
    /// Rejects invalid identities, excessive text, missing native terminal references,
    /// and self-referential work relationships.
    pub fn validate(&self) -> Result<(), HarnessContractError> {
        match self {
            Self::SubmissionTerminal {
                attempt,
                native_turn_id,
                native_frame_id,
                output,
                ..
            } => {
                attempt.validate()?;
                if native_turn_id.is_none() && native_frame_id.is_none() {
                    return Err(HarnessContractError::InvalidShape);
                }
                optional_id(native_turn_id.as_deref())?;
                optional_id(native_frame_id.as_deref())?;
                optional_text(output.as_deref())
            }
            Self::BackgroundWork {
                work_id,
                native_task_id,
                origin,
                parent_work_id,
                label,
                ..
            } => {
                id(work_id)?;
                optional_id(native_task_id.as_deref())?;
                optional_attempt(origin.as_ref())?;
                optional_id(parent_work_id.as_deref())?;
                if parent_work_id.as_ref() == Some(work_id) {
                    return Err(HarnessContractError::InvalidShape);
                }
                text(label)
            }
            Self::Continuation {
                continuation_id,
                origin,
                source_work_id,
                native_turn_id,
                output,
                ..
            } => {
                id(continuation_id)?;
                optional_attempt(origin.as_ref())?;
                optional_id(source_work_id.as_deref())?;
                optional_id(native_turn_id.as_deref())?;
                optional_text(output.as_deref())
            }
            Self::Coverage { attempt, .. } => attempt.validate(),
        }
    }
}

/// Maximum retained lifecycle entries per indexed execution snapshot.
///
/// This limits a bounded read or outstanding responsibility set, not conversation
/// lifetime. Terminal entries must remain incrementally accessible through canonical
/// indexes without forcing adapters to retain every historical task in memory.
pub const MAX_HARNESS_EXECUTION_ITEMS: usize = MAX_HARNESS_ITEMS;

fn optional_id(value: Option<&str>) -> Result<(), HarnessContractError> {
    value.map_or(Ok(()), id)
}
fn optional_text(value: Option<&str>) -> Result<(), HarnessContractError> {
    value.map_or(Ok(()), text)
}
fn optional_attempt(value: Option<&HarnessAttemptIdentity>) -> Result<(), HarnessContractError> {
    value.map_or(Ok(()), HarnessAttemptIdentity::validate)
}

impl PartialOrd for HarnessAttemptIdentity {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for HarnessAttemptIdentity {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        (&self.submission_id, &self.attempt_id).cmp(&(&other.submission_id, &other.attempt_id))
    }
}

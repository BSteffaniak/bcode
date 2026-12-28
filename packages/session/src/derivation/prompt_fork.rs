//! What a derivation that starts before one selected prompt copies.
//!
//! The copied prefix can end in the middle of the source's work: input still waiting, a turn
//! still running, a tool still open. The source owns that work. A fork carries the conversation,
//! never an obligation to run the source's input again, so undelivered input is left out and
//! interrupted work is recorded as ended.

use crate::{SessionError, SessionManager, db};
use bcode_harness_models::{HarnessObservation, HarnessObservationKind};
use bcode_session_models::external_harness::{
    ExternalHarnessOperationRecord, ExternalHarnessRequestKind, split_agent_block, split_host_note,
};
use bcode_session_models::managed_tool::ManagedToolClaimEvent;
use bcode_session_models::{
    ClientId, ModelTurnOutcome, RuntimeWorkStatus, SessionDerivationPromptPosition,
    SessionDerivationRequest, SessionEvent, SessionEventKind, SessionId, SubmissionId,
    SubmissionStatus, ToolInvocationResult, ToolInvocationResultRecord, ToolResultContent,
    TurnAdmissionMetadata,
};
use std::collections::BTreeSet;

const INTERRUPTED: &str = "The fork starts before this work ended.";

/// The prompt text one event offers for selection, as its author wrote it.
///
/// Every kind input history indexes is covered, including producer submissions, which a session
/// without a current user-input projection lists too.
fn prompt_text(kind: &SessionEventKind) -> Option<&str> {
    match kind {
        SessionEventKind::UserMessage { text, .. } => Some(text),
        SessionEventKind::SubmissionAccepted { submission } => Some(&submission.text),
        kind => crate::managed_submission_text(kind).map(authored_text),
    }
}

/// Managed input without the blocks the host put before it for the native agent.
pub fn authored_text(text: &str) -> &str {
    split_agent_block(split_host_note(text)).1
}

impl SessionManager {
    /// Return one listed prompt and where a session starting right before it cuts the source.
    ///
    /// A submission's place in the conversation is its delivery, not its acceptance: a queued
    /// prompt follows the answer it waited for. A prompt that was never delivered is placed where
    /// it was accepted.
    ///
    /// # Errors
    ///
    /// Returns an error when the generation changed or the selected sequence is not a prompt.
    pub async fn session_derivation_prompt_position(
        &self,
        session_id: SessionId,
        generation: u64,
        sequence: u64,
    ) -> Result<SessionDerivationPromptPosition, SessionError> {
        self.ensure_derivation_generation(session_id, generation)
            .await?;
        let event = self
            .session_events_range(session_id, sequence, sequence, 1)
            .await?
            .into_iter()
            .next();
        let not_found = || SessionError::DerivationPromptNotFound {
            session_id,
            sequence,
        };
        let event = event.ok_or_else(not_found)?;
        let text = prompt_text(&event.kind).ok_or_else(not_found)?.to_owned();
        let position = if let SessionEventKind::SubmissionAccepted { submission } = &event.kind
            && let Some(record) = self.submission(session_id, submission.id.clone()).await?
            && let SubmissionStatus::Activated {
                conversation_sequence,
                ..
            } = record.status
        {
            conversation_sequence
        } else {
            sequence
        };
        self.ensure_derivation_generation(session_id, generation)
            .await?;
        Ok(SessionDerivationPromptPosition {
            text,
            cutoff_sequence: position.saturating_sub(1),
        })
    }

    async fn ensure_derivation_generation(
        &self,
        session_id: SessionId,
        expected: u64,
    ) -> Result<(), SessionError> {
        let current = self.current_session_generation(session_id).await?;
        if current == expected {
            Ok(())
        } else {
            Err(SessionError::DerivationGenerationChanged {
                session_id,
                expected,
                current,
            })
        }
    }
}

/// Selects and adapts the source events of one derivation.
///
/// Without a selected prompt every event passes unchanged, except those of a native agent.
pub struct PromptFork {
    source: SessionId,
    cutoff: u64,
    selected: bool,
    /// Input not delivered within the copied prefix.
    undelivered: BTreeSet<SubmissionId>,
    /// Turns the copied prefix starts but does not end, in order.
    open_turns: Vec<String>,
    /// Permission requests the copied prefix leaves unanswered, whoever asks, in order.
    open_permissions: Vec<String>,
    /// Latest native text, which a native result usually repeats.
    native_text: Option<String>,
}

/// Whether an event belongs to a native agent's session, which has only one owner.
const fn is_native(kind: &SessionEventKind) -> bool {
    matches!(
        kind,
        SessionEventKind::ExternalHarnessOperation { .. }
            | SessionEventKind::ExternalBackendBound { .. }
            | SessionEventKind::ExternalSubmissionAccepted { .. }
            | SessionEventKind::ExternalDeliveryObserved { .. }
            | SessionEventKind::ExternalObservationRecorded { .. }
            | SessionEventKind::ExternalInteractionResponded { .. }
    )
}

impl PromptFork {
    pub const fn new(request: &SessionDerivationRequest) -> Self {
        Self {
            source: request.source.session_id,
            cutoff: request.cutoff_sequence,
            selected: request.lineage.selected_source_sequence.is_some(),
            undelivered: BTreeSet::new(),
            open_turns: Vec::new(),
            open_permissions: Vec::new(),
            native_text: None,
        }
    }

    /// The events the destination records for one source event.
    pub async fn adapt(
        &mut self,
        manager: &SessionManager,
        event: &SessionEvent,
    ) -> Result<Vec<SessionEventKind>, SessionError> {
        // Queued work is the source's to run, exactly once. What it did is in the other events.
        if matches!(event.kind, SessionEventKind::WorkSubmissionChanged { .. }) {
            return Ok(Vec::new());
        }
        // The native session stays with the source, also when all of it is copied.
        if is_native(&event.kind) {
            return Ok(self.native_conversation(&event.kind));
        }
        if !self.selected {
            return Ok(vec![event.kind.clone()]);
        }
        if is_source_operation(event) {
            return Ok(Vec::new());
        }
        match &event.kind {
            SessionEventKind::SubmissionAccepted { submission } => {
                if !self.settled_in_prefix(manager, &submission.id).await? {
                    self.undelivered.insert(submission.id.clone());
                    return Ok(Vec::new());
                }
                let mut submission = submission.clone();
                // The steering a kept follow-up carries forward may itself be left out.
                if submission
                    .redirected_from
                    .as_ref()
                    .is_some_and(|source| self.undelivered.contains(source))
                {
                    submission.redirected_from = None;
                }
                return Ok(vec![SessionEventKind::SubmissionAccepted { submission }]);
            }
            SessionEventKind::SubmissionActivated {
                submission_id,
                turn_id,
                ..
            } if !self.undelivered.contains(submission_id) => self.open_turn(&turn_id.0),
            SessionEventKind::SubmissionActivated { submission_id, .. }
            | SessionEventKind::SubmissionCancelled { submission_id }
            | SessionEventKind::SubmissionRecoveryAuthorized { submission_id, .. }
            | SessionEventKind::SubmissionPendingCancelled { submission_id, .. }
            | SessionEventKind::SubmissionContextObserved { submission_id, .. }
                if self.undelivered.contains(submission_id) =>
            {
                return Ok(Vec::new());
            }
            SessionEventKind::ModelTurnStarted { turn_id, .. } => self.open_turn(turn_id),
            SessionEventKind::ModelTurnFinished { turn_id, .. } => {
                self.open_turns.retain(|open| open != turn_id);
            }
            SessionEventKind::PermissionRequested { permission_id, .. } => {
                self.open_permissions.push(permission_id.clone());
            }
            SessionEventKind::PermissionResolved { permission_id, .. } => {
                self.open_permissions.retain(|open| open != permission_id);
            }
            _ => {}
        }
        Ok(vec![event.kind.clone()])
    }

    fn open_turn(&mut self, turn_id: &str) {
        if !self.open_turns.iter().any(|open| open == turn_id) {
            self.open_turns.push(turn_id.to_owned());
        }
    }

    /// Whether the copied prefix already delivers or cancels the submission.
    async fn settled_in_prefix(
        &self,
        manager: &SessionManager,
        id: &SubmissionId,
    ) -> Result<bool, SessionError> {
        Ok(manager
            .submission(self.source, id.clone())
            .await?
            .is_some_and(|record| match record.status {
                SubmissionStatus::Pending => false,
                SubmissionStatus::Activated {
                    conversation_sequence: settled,
                    ..
                }
                | SubmissionStatus::Cancelled {
                    event_sequence: settled,
                } => settled <= self.cutoff,
            }))
    }

    /// The text exchanged with a native agent.
    ///
    /// The native session and its operations belong to the source, which stays its only owner, so
    /// the destination continues as an ordinary session from what was said.
    fn native_conversation(&mut self, kind: &SessionEventKind) -> Vec<SessionEventKind> {
        match kind {
            SessionEventKind::ExternalHarnessOperation { operation } => match &operation.record {
                ExternalHarnessOperationRecord::DeliveryClaimed { request } => {
                    match &request.kind {
                        ExternalHarnessRequestKind::Submit { submission, .. } => {
                            self.native_prompt(&submission.text)
                        }
                        _ => Vec::new(),
                    }
                }
                ExternalHarnessOperationRecord::ObservationPage { page, .. } => page
                    .observations
                    .iter()
                    .filter_map(|observation| self.native_answer(observation))
                    .collect(),
                _ => Vec::new(),
            },
            SessionEventKind::ExternalSubmissionAccepted { submission, .. } => {
                self.native_prompt(&submission.text)
            }
            SessionEventKind::ExternalObservationRecorded { observation, .. } => {
                self.native_answer(observation).into_iter().collect()
            }
            _ => Vec::new(),
        }
    }

    fn native_prompt(&mut self, text: &str) -> Vec<SessionEventKind> {
        self.native_text = None;
        let text = authored_text(text);
        if text.trim().is_empty() {
            return Vec::new();
        }
        vec![SessionEventKind::UserMessage {
            client_id: ClientId::new(),
            text: text.to_owned(),
            admission: TurnAdmissionMetadata::default(),
        }]
    }

    fn native_answer(&mut self, observation: &HarnessObservation) -> Option<SessionEventKind> {
        let text = match &observation.kind {
            HarnessObservationKind::Text { text, .. } => text,
            HarnessObservationKind::Result { text }
                if self.native_text.as_deref().map(str::trim) != Some(text.trim()) =>
            {
                text
            }
            _ => return None,
        };
        if text.trim().is_empty() {
            return None;
        }
        self.native_text = Some(text.clone());
        Some(SessionEventKind::AssistantMessage { text: text.clone() })
    }

    /// The events that end the work the copied prefix left open in `destination`.
    pub async fn settle(
        self,
        destination: &db::SessionDb,
        now_ms: u64,
    ) -> Result<Vec<SessionEventKind>, SessionError> {
        if !self.selected {
            return Ok(Vec::new());
        }
        // Only the source can still answer its requests: a permission is resolved by an ID that the
        // copy shares with it.
        let mut events = self
            .open_permissions
            .into_iter()
            .map(|permission_id| SessionEventKind::PermissionResolved {
                permission_id,
                approved: false,
            })
            .collect::<Vec<_>>();
        for tool in destination.active_tool_runs().await? {
            events.push(SessionEventKind::ToolInvocationResultRecorded {
                record: ToolInvocationResultRecord {
                    invocation_id: tool.tool_call_id,
                    model_output: INTERRUPTED.to_owned(),
                    is_error: true,
                    content: vec![ToolResultContent::Text {
                        text: INTERRUPTED.to_owned(),
                    }],
                    presentation: None,
                    result: Some(ToolInvocationResult::Text {
                        text: INTERRUPTED.to_owned(),
                    }),
                },
            });
        }
        for work in destination.active_runtime_work().await? {
            events.push(SessionEventKind::RuntimeWorkFinished {
                work_id: work.work_id,
                status: RuntimeWorkStatus::Cancelled,
                finished_at_ms: Some(now_ms),
                message: Some(INTERRUPTED.to_owned()),
            });
        }
        for turn_id in self.open_turns {
            events.push(SessionEventKind::ModelTurnFinished {
                turn_id,
                outcome: ModelTurnOutcome::Cancelled,
                message: Some(INTERRUPTED.to_owned()),
            });
        }
        Ok(events)
    }
}

/// Whether an event records an operation only the source session can own or continue.
///
/// These name the source's identity and sequences, so the destination could neither validate nor
/// act on them; delegated and awaited work reports back to the source.
fn is_source_operation(event: &SessionEvent) -> bool {
    matches!(
        event.kind,
        SessionEventKind::TurnContinuationCommitted { .. }
            | SessionEventKind::DurableInteractionCommitted { .. }
            | SessionEventKind::DelegationQueueChanged { .. }
            | SessionEventKind::OutcomeLedgerChanged { .. }
            | SessionEventKind::TurnRoundChanged { .. }
            | SessionEventKind::MilestoneEvaluationRequested { .. }
            | SessionEventKind::MilestonePublicationRequested { .. }
            | SessionEventKind::MilestonePublished { .. }
            | SessionEventKind::MilestoneEvaluationCompleted { .. }
            | SessionEventKind::AutomaticTitleUpdated { .. }
    ) || !matches!(ManagedToolClaimEvent::from_event(event), Ok(None))
}

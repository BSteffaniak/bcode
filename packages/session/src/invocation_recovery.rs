//! Bounded canonical observations used to decide whether an invocation can be recovered.

use crate::{SessionError, SessionManager};
use bcode_session_models::{SessionEvent, SessionEventKind, SessionId};

/// Canonical authorization observation, not permission to execute or retry a tool.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InvocationRecoveryObservation {
    /// The complete observed interval ends with an unresolved permission request.
    WaitingForPermission { permission_id: String },
    /// A decision is recorded but no invocation lifecycle is observed. This alone does not
    /// prove absence of side effects and is not a dispatch permit.
    PermissionDecided {
        permission_id: String,
        approved: bool,
    },
    /// A positioned request with no permission or dispatch marker in the complete interval.
    /// This describes recorded evidence only and never authorizes a retry.
    NoDispatchRecorded,
    /// A canonical result already exists. Recovery must not invoke the tool again.
    Terminal,
    /// The bounded interval is incomplete, inconsistent, or cannot prove an authorization wait.
    Unverifiable,
}

/// Canonical records needed to reconstruct an authorization wait.
///
/// This is an observation at `generation`, not a dispatch permit. A caller must acquire
/// current execution ownership and revalidate generation, policy, and plugin preparation
/// before registering or resolving a recovered request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvocationRecoveryCheckpoint {
    generation: u64,
    turn: SessionEvent,
    request: SessionEvent,
    permission: SessionEvent,
    decision: Option<bool>,
}

impl InvocationRecoveryCheckpoint {
    /// Whether an approval is recorded; `false` means denied or still undecided.
    ///
    /// This does not grant dispatch authority.
    #[must_use]
    pub const fn is_approved(&self) -> bool {
        matches!(self.decision, Some(true))
    }

    /// Canonical session that owns this checkpoint.
    #[must_use]
    pub const fn session_id(&self) -> SessionId {
        self.request.session_id
    }

    /// Canonical history generation observed during validation.
    #[must_use]
    pub const fn generation(&self) -> u64 {
        self.generation
    }

    /// Original admitted user turn.
    #[must_use]
    pub const fn turn(&self) -> &SessionEvent {
        &self.turn
    }

    /// Original positioned tool request.
    #[must_use]
    pub const fn request(&self) -> &SessionEvent {
        &self.request
    }

    /// Original permission request, which may have a decision already.
    #[must_use]
    pub const fn permission(&self) -> &SessionEvent {
        &self.permission
    }
}

impl SessionManager {
    /// Record a recovered permission decision only if canonical history is unchanged.
    ///
    /// The caller must hold current execution authority and authorize the decision. This
    /// method grants neither authority nor dispatch permission. Conflicts must be re-read;
    /// they must not be retried with a silently updated generation.
    ///
    /// # Errors
    /// Returns ownership/storage errors or [`SessionError::AppendGenerationChanged`].
    pub async fn append_recovered_permission_decision(
        &self,
        checkpoint: &InvocationRecoveryCheckpoint,
        approved: bool,
    ) -> Result<SessionEvent, SessionError> {
        let session_id = checkpoint.session_id();
        if checkpoint.decision.is_some() {
            return Err(SessionError::EventSerialization(
                "recovered permission already has a decision".into(),
            ));
        }
        let SessionEventKind::PermissionRequested { permission_id, .. } =
            &checkpoint.permission.kind
        else {
            unreachable!("checkpoints are constructed only from canonical permission requests");
        };
        let handle = self.session_handle(session_id).await?;
        let event = handle
            .append_event_at_generation(
                SessionEventKind::PermissionResolved {
                    permission_id: permission_id.clone(),
                    approved,
                },
                checkpoint.generation,
                self.next_activity_timestamp_ms(),
            )
            .await?;
        let summary = handle.summary().await?;
        self.release_persistent_idle_session_resources(session_id)
            .await;
        self.publish_committed_mutation(event.clone(), summary);
        Ok(event)
    }

    /// Persist a one-time dispatch marker for an approved recovered invocation.
    ///
    /// The caller must first verify current execution authority, plugin preparation, and
    /// applicable policy. This only consumes the checkpoint; it does not execute a tool.
    /// A crash after this marker is an ambiguous execution, never an automatic retry.
    ///
    /// # Errors
    /// Rejects unresolved/denied decisions, stale generations, and ownership/storage failures.
    pub async fn claim_recovered_invocation_dispatch(
        &self,
        checkpoint: &InvocationRecoveryCheckpoint,
    ) -> Result<SessionEvent, SessionError> {
        if checkpoint.decision != Some(true) {
            return Err(SessionError::EventSerialization(
                "recovered invocation is not approved".into(),
            ));
        }
        let SessionEventKind::PositionedToolCallRequested { tool_call_id, .. } =
            &checkpoint.request.kind
        else {
            unreachable!("checkpoints require positioned requests");
        };
        let session_id = checkpoint.session_id();
        let handle = self.session_handle(session_id).await?;
        let event = handle.append_event_at_generation(
            SessionEventKind::ToolInvocationLifecycle { event: bcode_session_models::ToolInvocationLifecycleEvent {
                invocation_id: tool_call_id.clone(), sequence: 0,
                stage: bcode_session_models::ToolInvocationLifecycleStage::Started,
                message: None,
                metadata: serde_json::json!({"dispatch_boundary_version":1,"recovered":true}),
            } },
            checkpoint.generation, self.next_activity_timestamp_ms(),
        ).await?;
        let summary = handle.summary().await?;
        self.release_persistent_idle_session_resources(session_id)
            .await;
        self.publish_committed_mutation(event.clone(), summary);
        Ok(event)
    }

    /// Read the canonical turn and invocation records for an authorization wait or decision.
    ///
    /// Only positioned requests with an exact canonical user-turn identity are accepted.
    /// Unpositioned requests, changed generations, incomplete reads, and request-only context
    /// cannot establish a recoverable continuation and return `None`.
    ///
    /// The session may have moved to another directory since the request. That does not matter to
    /// a decision, but a caller that dispatches the call must compare the two itself.
    ///
    /// # Errors
    /// Returns session ownership, storage, and bounded history-read errors.
    pub async fn invocation_recovery_checkpoint(
        &self,
        session_id: SessionId,
        invocation_id: &str,
        request_sequence: u64,
        max_events: usize,
    ) -> Result<Option<InvocationRecoveryCheckpoint>, SessionError> {
        let generation = self.current_session_generation(session_id).await?;
        if max_events == 0 || request_sequence > generation {
            return Ok(None);
        }
        let events = self
            .session_events_range(
                session_id,
                request_sequence,
                generation,
                max_events.min(1024),
            )
            .await?;
        let (permission_id, decision) =
            match observe(&events, invocation_id, request_sequence, generation) {
                InvocationRecoveryObservation::WaitingForPermission { permission_id } => {
                    (permission_id, None)
                }
                InvocationRecoveryObservation::PermissionDecided {
                    permission_id,
                    approved,
                } => (permission_id, Some(approved)),
                _ => return Ok(None),
            };
        let Some(request) = events.first() else {
            return Ok(None);
        };
        let SessionEventKind::PositionedToolCallRequested {
            turn_id,
            producer_plugin_id: Some(producer),
            working_directory: Some(working_directory),
            ..
        } = &request.kind
        else {
            return Ok(None);
        };
        if producer.trim().is_empty() || !working_directory.is_absolute() {
            return Ok(None);
        }
        let Some(turn) = self
            .recovery_turn_event(session_id, turn_id, request_sequence)
            .await?
        else {
            return Ok(None);
        };
        let (SessionEventKind::UserMessage { admission, .. }
        | SessionEventKind::SubmissionActivated { admission, .. }) = &turn.kind
        else {
            return Ok(None);
        };
        // Request-only context lives in daemon memory and does not survive recovery.
        if admission.validate().is_err()
            || admission.execution.request_context_id.is_some()
            || admission.context.request_only_handle.is_some()
        {
            return Ok(None);
        }
        let permission = events.iter().find(|event| matches!(&event.kind,
            SessionEventKind::PermissionRequested { permission_id: id, .. } if id == &permission_id
        )).cloned();
        if events.iter().any(|event| {
            matches!(&event.kind,
                SessionEventKind::ModelTurnFinished { turn_id: finished, .. } if finished == turn_id
            )
        }) {
            return Ok(None);
        }
        if self.current_session_generation(session_id).await? != generation {
            return Ok(None);
        }
        Ok(permission.map(|permission| InvocationRecoveryCheckpoint {
            generation,
            turn,
            request: request.clone(),
            permission,
            decision,
        }))
    }

    /// Resolve a receipt-backed turn without treating acceptance as execution evidence.
    async fn recovery_turn_event(
        &self,
        session_id: SessionId,
        turn_id: &str,
        request_sequence: u64,
    ) -> Result<Option<SessionEvent>, SessionError> {
        let Some(sequence) = turn_id
            .strip_prefix(&format!("{session_id}-"))
            .and_then(|value| value.parse::<u64>().ok())
        else {
            return Ok(None);
        };
        if sequence >= request_sequence || turn_id != format!("{session_id}-{sequence}") {
            return Ok(None);
        }
        let Some(turn) = self
            .session_events_range(session_id, sequence, sequence, 1)
            .await?
            .pop()
        else {
            return Ok(None);
        };
        let SessionEventKind::SubmissionAccepted { submission } = &turn.kind else {
            return Ok(matches!(turn.kind, SessionEventKind::UserMessage { .. }).then_some(turn));
        };
        if submission.target.turn_id().0 != turn_id {
            return Ok(None);
        }
        let Some(record) = self.submission(session_id, submission.id.clone()).await? else {
            return Ok(None);
        };
        let bcode_session_models::SubmissionStatus::Activated {
            turn_id: bound,
            conversation_sequence,
        } = record.status
        else {
            return Ok(None);
        };
        if bound.0 != turn_id
            || record.receipt.accepted_event_sequence != sequence
            || record.submission != *submission
            || conversation_sequence <= sequence
            || conversation_sequence >= request_sequence
        {
            return Ok(None);
        }
        let activation = self
            .session_events_range(session_id, conversation_sequence, conversation_sequence, 1)
            .await?
            .pop();
        Ok(activation.filter(|event| matches!(&event.kind, SessionEventKind::SubmissionActivated { submission_id, turn_id: bound, client_id, text, admission } if *submission_id == submission.id && bound.0 == turn_id && *client_id == submission.client_id && *text == submission.text && *admission == submission.admission)))
    }

    /// Observe one invocation from its canonical request through a pinned session generation.
    ///
    /// Reads at most `max_events` events. Missing history, concurrent changes, and exhausted
    /// bounds produce `Unverifiable`, never an inferred permission or safe retry.
    ///
    /// # Errors
    /// Returns session ownership, storage, and bounded history-read errors.
    pub async fn invocation_recovery_observation(
        &self,
        session_id: SessionId,
        invocation_id: &str,
        request_sequence: u64,
        max_events: usize,
    ) -> Result<InvocationRecoveryObservation, SessionError> {
        let generation = self.current_session_generation(session_id).await?;
        if max_events == 0 || request_sequence > generation {
            return Ok(InvocationRecoveryObservation::Unverifiable);
        }
        let events = self
            .session_events_range(
                session_id,
                request_sequence,
                generation,
                max_events.min(1024),
            )
            .await?;
        if self.current_session_generation(session_id).await? != generation {
            return Ok(InvocationRecoveryObservation::Unverifiable);
        }
        Ok(observe(
            &events,
            invocation_id,
            request_sequence,
            generation,
        ))
    }
}

// Older histories can contain tool output or exchanges without a dispatch marker.
// They still rule out inferring an authorization wait or an unstarted call.
const fn execution_evidence(kind: &SessionEventKind) -> Option<&str> {
    match kind {
        SessionEventKind::ToolInvocationLifecycle { event } => Some(event.invocation_id.as_str()),
        SessionEventKind::ToolContribution { event } => Some(event.invocation_id.as_str()),
        SessionEventKind::ToolContributionPlaced { envelope } => {
            Some(envelope.contribution.invocation_id.as_str())
        }
        SessionEventKind::ToolExchangeRequested { request } => Some(request.invocation_id.as_str()),
        SessionEventKind::ToolExchangeResolved { event } => Some(event.invocation_id.as_str()),
        _ => None,
    }
}

fn observe(
    events: &[SessionEvent],
    invocation: &str,
    first: u64,
    last: u64,
) -> InvocationRecoveryObservation {
    use InvocationRecoveryObservation::{Terminal, Unverifiable, WaitingForPermission};
    if events.first().is_none_or(|event| event.sequence != first)
        || events.last().is_none_or(|event| event.sequence != last)
        || events
            .windows(2)
            .any(|pair| pair[0].sequence.checked_add(1) != Some(pair[1].sequence))
    {
        return Unverifiable;
    }
    let request = match &events[0].kind {
        SessionEventKind::ToolCallRequested {
            tool_call_id,
            tool_name,
            arguments_json,
            producer_plugin_id,
            ..
        }
        | SessionEventKind::PositionedToolCallRequested {
            tool_call_id,
            tool_name,
            arguments_json,
            producer_plugin_id,
            ..
        } if tool_call_id == invocation => (tool_name, arguments_json, producer_plugin_id),
        _ => return Unverifiable,
    };
    let mut permission = None;
    let mut resolved = None;
    for event in &events[1..] {
        match &event.kind {
            SessionEventKind::PositionedToolCallRequested { tool_call_id, .. }
            | SessionEventKind::ToolCallRequested { tool_call_id, .. }
                if tool_call_id == invocation =>
            {
                return Unverifiable;
            }
            SessionEventKind::PermissionRequested {
                tool_call_id,
                permission_id,
                tool_name,
                arguments_json,
                producer_plugin_id,
                ..
            } if tool_call_id == invocation => {
                if permission.is_some()
                    || (tool_name, arguments_json, producer_plugin_id) != request
                {
                    return Unverifiable;
                }
                permission = Some(permission_id.clone());
            }
            SessionEventKind::PermissionResolved {
                permission_id,
                approved,
            } if permission.as_ref() == Some(permission_id) => {
                if resolved.is_some_and(|previous| previous != *approved) {
                    return Unverifiable;
                }
                resolved = Some(*approved);
            }
            SessionEventKind::ToolInvocationResultRecorded { record }
                if record.invocation_id == invocation =>
            {
                return Terminal;
            }
            kind if execution_evidence(kind) == Some(invocation) => return Unverifiable,
            _ => {}
        }
    }
    match (permission, resolved) {
        (Some(permission_id), None) => WaitingForPermission { permission_id },
        (Some(permission_id), Some(approved)) => InvocationRecoveryObservation::PermissionDecided {
            permission_id,
            approved,
        },
        (None, None)
            if matches!(
                events[0].kind,
                SessionEventKind::PositionedToolCallRequested { .. }
            ) =>
        {
            InvocationRecoveryObservation::NoDispatchRecorded
        }
        _ => Unverifiable,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn positioned_request() -> SessionEvent {
        SessionEvent {
            schema_version: bcode_session_models::CURRENT_SESSION_EVENT_SCHEMA_VERSION,
            sequence: 1,
            timestamp_ms: 1,
            session_id: SessionId::new(),
            provenance: None,
            kind: SessionEventKind::PositionedToolCallRequested {
                turn_id: "turn".into(),
                output_position: bcode_session_models::TurnOutputPosition::new(0),
                tool_call_id: "call".into(),
                producer_plugin_id: None,
                tool_name: "write".into(),
                arguments_json: "{}".into(),
                working_directory: None,
            },
        }
    }

    #[test]
    fn a_missing_dispatch_requires_an_unbroken_interval_for_one_request() {
        let request = positioned_request();
        let mut events = vec![request.clone()];
        assert_eq!(
            observe(&events, "call", 1, 1),
            InvocationRecoveryObservation::NoDispatchRecorded
        );
        assert_eq!(
            observe(&events, "call", 1, 2),
            InvocationRecoveryObservation::Unverifiable
        );
        events.push(SessionEvent {
            sequence: 2,
            ..request
        });
        assert_eq!(
            observe(&events, "call", 1, 2),
            InvocationRecoveryObservation::Unverifiable
        );
    }

    #[test]
    fn execution_evidence_without_a_start_marker_is_ambiguous_for_that_call_only() {
        use bcode_session_models::{
            ToolContributionEnvelope, ToolContributionEvent, ToolContributionOperation,
            ToolContributionPersistence, ToolContributionPlacement, ToolExchangeRequest,
            ToolExchangeResolution, ToolExchangeResolutionEvent, ToolExchangeResponsePolicy,
        };
        for id in ["call", "sibling"] {
            let contribution = ToolContributionEvent {
                invocation_id: id.into(),
                contribution_id: "progress".into(),
                sequence: 1,
                producer_id: "example".into(),
                schema: "output".into(),
                schema_version: 1,
                operation: ToolContributionOperation::Upsert,
                persistence: ToolContributionPersistence::Durable,
                artifact: None,
                payload: serde_json::Value::Null,
            };
            for kind in [
                SessionEventKind::ToolContribution {
                    event: contribution.clone(),
                },
                SessionEventKind::ToolContributionPlaced {
                    envelope: ToolContributionEnvelope::new(
                        ToolContributionPlacement::Progress,
                        contribution,
                    ),
                },
                SessionEventKind::ToolExchangeRequested {
                    request: ToolExchangeRequest {
                        invocation_id: id.into(),
                        exchange_id: "question".into(),
                        producer_id: "example".into(),
                        schema: "question".into(),
                        schema_version: 1,
                        payload: serde_json::Value::Null,
                        response_policy: ToolExchangeResponsePolicy::Required,
                    },
                },
                SessionEventKind::ToolExchangeResolved {
                    event: ToolExchangeResolutionEvent {
                        invocation_id: id.into(),
                        exchange_id: "question".into(),
                        resolution: ToolExchangeResolution::Cancelled,
                    },
                },
            ] {
                let request = positioned_request();
                let evidence = SessionEvent {
                    sequence: 2,
                    kind,
                    ..request.clone()
                };
                let expected = if id == "call" {
                    InvocationRecoveryObservation::Unverifiable
                } else {
                    InvocationRecoveryObservation::NoDispatchRecorded
                };
                assert_eq!(observe(&[request, evidence], "call", 1, 2), expected);
            }
        }
    }

    #[test]
    fn mismatched_permission_producer_is_not_recoverable() {
        let session_id = SessionId::new();
        let event = |sequence, kind| SessionEvent {
            schema_version: bcode_session_models::CURRENT_SESSION_EVENT_SCHEMA_VERSION,
            sequence,
            timestamp_ms: sequence,
            session_id,
            provenance: None,
            kind,
        };
        let events = vec![
            event(
                1,
                SessionEventKind::ToolCallRequested {
                    tool_call_id: "call".into(),
                    producer_plugin_id: Some("original".into()),
                    tool_name: "write".into(),
                    arguments_json: "{}".into(),
                    working_directory: None,
                },
            ),
            event(
                2,
                SessionEventKind::PermissionRequested {
                    permission_id: "permission".into(),
                    tool_call_id: "call".into(),
                    producer_plugin_id: Some("other".into()),
                    tool_name: "write".into(),
                    arguments_json: "{}".into(),
                    batch: None,
                    policy_source: None,
                    policy_reason: None,
                    owner: None,
                },
            ),
        ];
        assert_eq!(
            observe(&events, "call", 1, 2),
            InvocationRecoveryObservation::Unverifiable
        );
    }

    #[tokio::test]
    async fn positioned_checkpoint_reopens_exact_turn_request_and_permission() {
        Box::pin(verify_positioned_checkpoint(false, false)).await;
    }

    #[tokio::test]
    async fn approved_checkpoint_dispatch_is_claimed_once_across_reopen() {
        Box::pin(verify_positioned_checkpoint(true, false)).await;
    }

    #[tokio::test]
    async fn activated_checkpoint_preserves_acceptance_turn_id_across_reopen() {
        Box::pin(verify_positioned_checkpoint(true, true)).await;
    }

    async fn checkpoint_turn(
        manager: &SessionManager,
        session_id: SessionId,
        queued: bool,
    ) -> (SessionEvent, String) {
        if queued {
            let (admission, _) = manager
                .admit_queued_turn_with_events(
                    session_id,
                    bcode_session_models::ClientId::new(),
                    "implement".into(),
                    bcode_session_models::TurnAdmissionMetadata::default(),
                )
                .await
                .unwrap();
            let bcode_session_models::TurnAdmission::Accepted(receipt) = admission else {
                panic!("receipt")
            };
            let id = receipt.turn_id.to_string();
            assert!(
                manager
                    .recovery_turn_event(session_id, &id, receipt.accepted_event_sequence + 10)
                    .await
                    .unwrap()
                    .is_none()
            );
            let record = manager
                .activate_submission(
                    session_id,
                    bcode_session_models::SubmissionId::for_queued_turn(&receipt.turn_id),
                )
                .await
                .unwrap();
            let bcode_session_models::SubmissionStatus::Activated {
                conversation_sequence,
                ..
            } = record.status
            else {
                panic!("activation")
            };
            assert_ne!(conversation_sequence, receipt.accepted_event_sequence);
            let event = manager
                .session_events_range(session_id, conversation_sequence, conversation_sequence, 1)
                .await
                .unwrap()
                .pop()
                .unwrap();
            assert!(
                manager
                    .recovery_turn_event(
                        session_id,
                        &format!("{session_id}-{conversation_sequence}"),
                        conversation_sequence + 10
                    )
                    .await
                    .unwrap()
                    .is_none()
            );
            return (event, id);
        }
        let turn = manager
            .append_event(
                session_id,
                SessionEventKind::UserMessage {
                    client_id: bcode_session_models::ClientId::new(),
                    text: "implement".into(),
                    admission: bcode_session_models::TurnAdmissionMetadata::default(),
                },
            )
            .await
            .unwrap();
        let id = format!("{session_id}-{}", turn.sequence);
        (turn, id)
    }

    async fn verify_positioned_checkpoint(approved: bool, queued: bool) {
        let root = tempfile::tempdir().unwrap();
        let manager = SessionManager::persistent(root.path()).unwrap();
        let session = manager
            .create_session(None, root.path().to_path_buf())
            .await
            .unwrap();
        let (turn, turn_id) = checkpoint_turn(&manager, session.id, queued).await;
        let request = manager
            .append_event(
                session.id,
                SessionEventKind::PositionedToolCallRequested {
                    turn_id,
                    output_position: bcode_session_models::TurnOutputPosition::new(0),
                    tool_call_id: "call".into(),
                    producer_plugin_id: Some("example.tool".into()),
                    tool_name: "example.write".into(),
                    arguments_json: "{}".into(),
                    working_directory: Some(session.working_directory.clone()),
                },
            )
            .await
            .unwrap();
        let permission = manager
            .append_permission_requested(
                session.id,
                SessionEventKind::PermissionRequested {
                    permission_id: "permission".into(),
                    tool_call_id: "call".into(),
                    producer_plugin_id: Some("example.tool".into()),
                    tool_name: "example.write".into(),
                    arguments_json: "{}".into(),
                    batch: None,
                    policy_source: None,
                    policy_reason: None,
                    owner: None,
                },
            )
            .await
            .unwrap();
        let checkpoint = manager
            .invocation_recovery_checkpoint(session.id, "call", request.sequence, 16)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(checkpoint.turn, turn);
        assert_eq!(checkpoint.request, request);
        assert_eq!(checkpoint.permission, permission);
        manager.release_session_ownership(session.id).await.unwrap();
        drop(manager);
        let restored = SessionManager::persistent(root.path()).unwrap();
        assert_eq!(
            restored
                .invocation_recovery_checkpoint(session.id, "call", request.sequence, 16)
                .await
                .unwrap(),
            Some(checkpoint.clone())
        );
        restored
            .append_recovered_permission_decision(&checkpoint, approved)
            .await
            .unwrap();
        assert!(matches!(
            restored
                .append_recovered_permission_decision(&checkpoint, true)
                .await,
            Err(SessionError::AppendGenerationChanged { .. })
        ));
        assert_eq!(
            restored
                .current_session_generation(session.id)
                .await
                .unwrap(),
            checkpoint.generation() + 1
        );
        let decided = restored
            .invocation_recovery_checkpoint(session.id, "call", request.sequence, 16)
            .await
            .unwrap()
            .unwrap();
        if approved {
            assert_approved_checkpoint(restored, &decided, root.path()).await;
        } else {
            assert_denied_checkpoint(&restored, &decided).await;
        }
    }

    async fn assert_approved_checkpoint(
        restored: SessionManager,
        decided: &InvocationRecoveryCheckpoint,
        root: &std::path::Path,
    ) {
        assert!(decided.is_approved());
        let event = restored
            .claim_recovered_invocation_dispatch(decided)
            .await
            .unwrap();
        assert_eq!(event.sequence, decided.generation() + 1);
        assert!(matches!(
            restored.claim_recovered_invocation_dispatch(decided).await,
            Err(SessionError::AppendGenerationChanged { .. })
        ));
        let session_id = decided.session_id();
        let request_sequence = decided.request().sequence;
        restored
            .release_session_ownership(session_id)
            .await
            .unwrap();
        drop(restored);
        let reopened = SessionManager::persistent(root).unwrap();
        assert!(
            reopened
                .invocation_recovery_checkpoint(session_id, "call", request_sequence, 32)
                .await
                .unwrap()
                .is_none()
        );
        assert!(matches!(
            reopened.claim_recovered_invocation_dispatch(decided).await,
            Err(SessionError::AppendGenerationChanged { .. })
        ));
        assert_eq!(
            reopened
                .current_session_generation(session_id)
                .await
                .unwrap(),
            event.sequence
        );
    }

    async fn assert_denied_checkpoint(
        restored: &SessionManager,
        decided: &InvocationRecoveryCheckpoint,
    ) {
        assert!(!decided.is_approved());
        assert!(
            restored
                .claim_recovered_invocation_dispatch(decided)
                .await
                .is_err()
        );
        assert!(
            restored
                .append_recovered_permission_decision(decided, true)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn canonical_wait_observation_survives_reopen_and_rejects_incomplete_history() {
        let root = tempfile::tempdir().unwrap();
        let manager = SessionManager::persistent(root.path()).unwrap();
        let session = manager
            .create_session(None, root.path().to_path_buf())
            .await
            .unwrap();
        let request = manager
            .append_tool_call_requested(
                session.id,
                crate::AppendToolCallRequestedInput {
                    tool_call_id: "call".into(),
                    producer_plugin_id: Some("example.tool".into()),
                    tool_name: "example.write".into(),
                    arguments_json: "{}".into(),
                    working_directory: None,
                },
            )
            .await
            .unwrap();
        manager
            .append_permission_requested(
                session.id,
                SessionEventKind::PermissionRequested {
                    permission_id: "permission".into(),
                    tool_call_id: "call".into(),
                    producer_plugin_id: Some("example.tool".into()),
                    tool_name: "example.write".into(),
                    arguments_json: "{}".into(),
                    batch: None,
                    policy_source: None,
                    policy_reason: None,
                    owner: None,
                },
            )
            .await
            .unwrap();
        assert_eq!(
            manager
                .invocation_recovery_observation(session.id, "call", request.sequence, 1)
                .await
                .unwrap(),
            InvocationRecoveryObservation::Unverifiable
        );
        assert_eq!(
            manager
                .invocation_recovery_observation(session.id, "other", request.sequence, 16)
                .await
                .unwrap(),
            InvocationRecoveryObservation::Unverifiable
        );
        assert_eq!(
            manager
                .invocation_recovery_observation(session.id, "call", request.sequence, 16)
                .await
                .unwrap(),
            InvocationRecoveryObservation::WaitingForPermission {
                permission_id: "permission".into()
            }
        );
        manager.release_session_ownership(session.id).await.unwrap();
        drop(manager);
        let restored = SessionManager::persistent(root.path()).unwrap();
        assert_eq!(
            restored
                .invocation_recovery_observation(session.id, "call", request.sequence, 16)
                .await
                .unwrap(),
            InvocationRecoveryObservation::WaitingForPermission {
                permission_id: "permission".into()
            }
        );
        restored
            .append_permission_resolved(session.id, "permission".into(), true)
            .await
            .unwrap();
        assert_eq!(
            restored
                .invocation_recovery_observation(session.id, "call", request.sequence, 16)
                .await
                .unwrap(),
            InvocationRecoveryObservation::PermissionDecided {
                permission_id: "permission".into(),
                approved: true
            }
        );
        restored
            .release_session_ownership(session.id)
            .await
            .unwrap();
        drop(restored);
        let restored = SessionManager::persistent(root.path()).unwrap();
        assert_decided_and_conflicting_history(&restored, session.id, request.sequence).await;
    }

    async fn assert_decided_and_conflicting_history(
        restored: &SessionManager,
        session_id: SessionId,
        request_sequence: u64,
    ) {
        assert_eq!(
            restored
                .invocation_recovery_observation(session_id, "call", request_sequence, 16)
                .await
                .unwrap(),
            InvocationRecoveryObservation::PermissionDecided {
                permission_id: "permission".into(),
                approved: true
            }
        );
        restored
            .append_permission_resolved(session_id, "permission".into(), false)
            .await
            .unwrap();
        assert_eq!(
            restored
                .invocation_recovery_observation(session_id, "call", request_sequence, 16)
                .await
                .unwrap(),
            InvocationRecoveryObservation::Unverifiable
        );
    }
}

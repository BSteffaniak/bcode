//! Daemon-backed execution for renderer-neutral session actions.

use bcode_client::{BcodeClient, ClientError};
use bcode_session_models::{ComposerDraftScope, MessageAcceptance, SessionId};
use bcode_session_view_models::{
    ComposerDraftViewScope, PromptPlacementView, SessionViewAction, SessionViewActionOutcome,
};
use bcode_skill_models::SkillId;

/// Read the bounded application-owned queue state into the shared runtime projection.
///
/// # Errors
/// Returns transport, compatibility, or authoritative queue-read errors without scanning history.
pub async fn hydrate_submission_queue(
    client: &BcodeClient,
    session_id: SessionId,
    view: &mut crate::SessionView,
) -> Result<(), ClientError> {
    view.set_submission_queue(client.queue_status(session_id).await?);
    Ok(())
}

/// Read the session's bounded background-job list into the shared runtime projection.
///
/// # Errors
/// Returns the transport or read error; the view then keeps the list it had.
pub async fn hydrate_background_jobs(
    client: &BcodeClient,
    session_id: SessionId,
    view: &mut crate::SessionView,
) -> Result<(), ClientError> {
    view.set_background_jobs(client.list_background_jobs(session_id).await?);
    Ok(())
}

/// Execute one renderer-neutral session action through the daemon client.
///
/// # Errors
///
/// Returns an error when the daemon cannot be reached, rejects the request, or the action requires
/// data that was not supplied by the renderer. Also returns an error for session switching and
/// history loading actions, which are not daemon effects, and for message submission to a session
/// managed by an external harness.
///
/// A message submission without a session creates one first. When it then fails, that session
/// remains, and a retry creates another one and can submit the prompt twice.
#[allow(clippy::too_many_lines)]
pub async fn execute_session_view_action(
    client: &BcodeClient,
    action: SessionViewAction,
) -> Result<SessionViewActionOutcome, ClientError> {
    match action {
        SessionViewAction::PrepareComposerSubmission {
            session_id,
            submission_id,
            attempt_id,
            text,
            placement,
            expected_native_turn_id,
        } => {
            let managed = client
                .prepare_managed_composer_submission(
                    session_id,
                    (submission_id, attempt_id),
                    text,
                    placement == PromptPlacementView::Steering,
                    expected_native_turn_id,
                )
                .await?;
            Ok(SessionViewActionOutcome::SubmissionPrepared {
                managed: managed.map(Box::new),
            })
        }
        SessionViewAction::SubmitManagedMessage { request } => {
            let response = client.submit_managed_composer_request(*request).await?;
            Ok(SessionViewActionOutcome::ManagedSubmissionRecorded {
                response: Box::new(response),
            })
        }
        SessionViewAction::SubmitMessage {
            submission_id,
            session_id,
            launch_working_directory,
            text,
            placement,
            execution,
        } => {
            execute_submit_message(
                client,
                submission_id,
                session_id,
                launch_working_directory,
                text,
                placement,
                *execution,
            )
            .await
        }
        SessionViewAction::InvokeSkill {
            session_id,
            skill_id,
            arguments,
            display_text,
            execution,
        } => {
            execute_invoke_skill(
                client,
                session_id,
                skill_id,
                arguments,
                display_text,
                *execution,
            )
            .await
        }
        SessionViewAction::PrepareSubmissionResume {
            session_id,
            submission_id,
            expected_accepted_sequence,
        } => Ok(SessionViewActionOutcome::SubmissionResumePrepared {
            confirmation: Box::new(
                client
                    .prepare_submission_resume(
                        session_id,
                        submission_id,
                        expected_accepted_sequence,
                    )
                    .await?,
            ),
        }),
        SessionViewAction::ResumeSubmission {
            session_id,
            confirmation,
            operation_id,
        } => Ok(SessionViewActionOutcome::SubmissionRecovered {
            result: Box::new(
                client
                    .resume_submission(session_id, confirmation, operation_id)
                    .await?,
            ),
        }),
        SessionViewAction::CancelPendingSubmission {
            session_id,
            submission_id,
            expected_accepted_sequence,
            operation_id,
        } => Ok(SessionViewActionOutcome::SubmissionRecovered {
            result: Box::new(
                client
                    .cancel_pending_submission(
                        session_id,
                        submission_id,
                        expected_accepted_sequence,
                        operation_id,
                    )
                    .await?,
            ),
        }),
        SessionViewAction::EndInterruptedTurn {
            session_id,
            turn_id,
        } => Ok(SessionViewActionOutcome::Cancelled {
            cancelled: client
                .cancel_exact_session_turn(session_id, turn_id)
                .await?,
        }),
        SessionViewAction::CancelTurn {
            session_id,
            clear_queue,
        } => execute_cancel_turn(client, session_id, clear_queue).await,
        SessionViewAction::ResolvePermission {
            permission_id,
            approved,
            remember,
            remember_scope,
        } => {
            execute_resolve_permission(client, permission_id, approved, remember, remember_scope)
                .await
        }
        SessionViewAction::ResolvePermissionBatch { batch_id, approved } => {
            Ok(SessionViewActionOutcome::PermissionBatchResolved {
                resolved_count: client.resolve_permission_batch(batch_id, approved).await?,
            })
        }
        SessionViewAction::ResolveExchange {
            interaction_id,
            resolution,
        } => execute_resolve_interaction(client, interaction_id, resolution).await,
        SessionViewAction::UpdateDraft { scope, text } => {
            execute_update_draft(client, scope, text).await
        }
        SessionViewAction::SetModel {
            session_id,
            provider_plugin_id,
            model_id,
            external_auth_binding,
        } => {
            execute_set_model(
                client,
                session_id,
                provider_plugin_id,
                model_id,
                external_auth_binding,
            )
            .await
        }
        SessionViewAction::SetReasoning {
            session_id,
            effort,
            summary,
        } => execute_set_reasoning(client, session_id, effort, summary).await,
        SessionViewAction::RenameSession { session_id, name } => {
            execute_rename_session(client, session_id, name).await
        }
        SessionViewAction::DeleteSession { session_id } => {
            execute_delete_session(client, session_id).await
        }
        SessionViewAction::ChangeWorkingDirectory { session_id, path } => {
            execute_change_working_directory(client, session_id, path).await
        }
        SessionViewAction::CancelRuntimeWork {
            session_id,
            work_id,
        } => execute_cancel_runtime_work(client, session_id, work_id).await,
        SessionViewAction::StopBackgroundJob { session_id, job } => {
            Ok(SessionViewActionOutcome::BackgroundJobStopped {
                result: Box::new(client.stop_background_job(session_id, job).await?),
            })
        }
        SessionViewAction::LeaveBackgroundJobRunning { session_id, job } => {
            client.leave_background_job_running(session_id, job).await?;
            Ok(SessionViewActionOutcome::None)
        }
        SessionViewAction::CompactContext { session_id } => {
            execute_compact_context(client, session_id).await
        }
        SessionViewAction::SetAgent {
            session_id,
            agent_id,
        } => execute_set_agent(client, session_id, agent_id).await,
        SessionViewAction::ActivateSkill {
            session_id,
            skill_id,
        } => execute_activate_skill(client, session_id, skill_id).await,
        SessionViewAction::DeactivateSkill {
            session_id,
            skill_id,
        } => execute_deactivate_skill(client, session_id, skill_id).await,
        SessionViewAction::SwitchSession { .. }
        | SessionViewAction::LoadOlderHistory { .. }
        | SessionViewAction::LoadNewerHistory { .. } => Err(ClientError::Server {
            code: "renderer_action_not_daemon_effect".to_owned(),
            message: "session switching and history window loading are renderer state-flow actions"
                .to_owned(),
        }),
    }
}

async fn execute_set_agent(
    client: &BcodeClient,
    session_id: SessionId,
    agent_id: String,
) -> Result<SessionViewActionOutcome, ClientError> {
    client.set_session_agent(session_id, agent_id).await?;
    Ok(SessionViewActionOutcome::None)
}

async fn execute_activate_skill(
    client: &BcodeClient,
    session_id: SessionId,
    skill_id: String,
) -> Result<SessionViewActionOutcome, ClientError> {
    client
        .activate_skill(session_id, SkillId::new(skill_id))
        .await?;
    Ok(SessionViewActionOutcome::None)
}

async fn execute_deactivate_skill(
    client: &BcodeClient,
    session_id: SessionId,
    skill_id: String,
) -> Result<SessionViewActionOutcome, ClientError> {
    client
        .deactivate_skill(session_id, SkillId::new(skill_id))
        .await?;
    Ok(SessionViewActionOutcome::None)
}

async fn execute_update_draft(
    client: &BcodeClient,
    scope: ComposerDraftViewScope,
    text: String,
) -> Result<SessionViewActionOutcome, ClientError> {
    client
        .set_composer_draft(composer_draft_scope(scope), text)
        .await?;
    Ok(SessionViewActionOutcome::None)
}

async fn execute_set_model(
    client: &BcodeClient,
    session_id: SessionId,
    provider_plugin_id: Option<String>,
    model_id: String,
    external_auth_binding: Option<String>,
) -> Result<SessionViewActionOutcome, ClientError> {
    client
        .set_session_model_with_connection(
            session_id,
            provider_plugin_id,
            model_id,
            external_auth_binding,
        )
        .await?;
    Ok(SessionViewActionOutcome::None)
}

async fn execute_set_reasoning(
    client: &BcodeClient,
    session_id: SessionId,
    effort: Option<String>,
    summary: Option<String>,
) -> Result<SessionViewActionOutcome, ClientError> {
    client
        .set_session_reasoning(session_id, effort, summary)
        .await?;
    Ok(SessionViewActionOutcome::None)
}

async fn execute_rename_session(
    client: &BcodeClient,
    session_id: SessionId,
    name: Option<String>,
) -> Result<SessionViewActionOutcome, ClientError> {
    Ok(SessionViewActionOutcome::SessionRenamed {
        session: Box::new(client.rename_session(session_id, name).await?),
    })
}

async fn execute_delete_session(
    client: &BcodeClient,
    session_id: SessionId,
) -> Result<SessionViewActionOutcome, ClientError> {
    Ok(SessionViewActionOutcome::SessionDeleted {
        session: Box::new(client.delete_session(session_id).await?),
    })
}

async fn execute_change_working_directory(
    client: &BcodeClient,
    session_id: SessionId,
    path: std::path::PathBuf,
) -> Result<SessionViewActionOutcome, ClientError> {
    Ok(SessionViewActionOutcome::WorkingDirectoryChanged {
        session: Box::new(
            client
                .change_session_working_directory(session_id, path)
                .await?,
        ),
    })
}

async fn execute_cancel_runtime_work(
    client: &BcodeClient,
    session_id: SessionId,
    work_id: bcode_session_models::WorkId,
) -> Result<SessionViewActionOutcome, ClientError> {
    Ok(SessionViewActionOutcome::RuntimeWorkCancellationRequested {
        cancelled: client.cancel_runtime_work(session_id, work_id).await?,
    })
}

async fn execute_compact_context(
    client: &BcodeClient,
    session_id: SessionId,
) -> Result<SessionViewActionOutcome, ClientError> {
    Ok(SessionViewActionOutcome::ContextCompacted {
        message: client.compact_session(session_id).await?,
    })
}

async fn execute_resolve_interaction(
    client: &BcodeClient,
    interaction_id: String,
    resolution: bcode_session_models::ToolExchangeResolution,
) -> Result<SessionViewActionOutcome, ClientError> {
    Ok(SessionViewActionOutcome::InteractionResolved {
        resolved: client
            .resolve_tool_exchange(interaction_id, resolution)
            .await?,
    })
}

async fn execute_submit_message(
    client: &BcodeClient,
    submission_id: bcode_session_models::SubmissionId,
    session_id: Option<SessionId>,
    launch_working_directory: Option<std::path::PathBuf>,
    text: String,
    placement: PromptPlacementView,
    execution: bcode_session_models::TurnExecutionOptions,
) -> Result<SessionViewActionOutcome, ClientError> {
    let session_id = if let Some(session_id) = session_id {
        session_id
    } else {
        let working_directory = launch_working_directory.ok_or_else(|| ClientError::Server {
            code: "invalid_renderer_action".to_owned(),
            message: "submit message without a session requires launch_working_directory"
                .to_owned(),
        })?;
        client
            .create_session_in_working_directory(None, working_directory)
            .await?
            .id
    };
    if client.managed_session_binding(session_id).await?.is_some() {
        return Err(ClientError::Protocol(
            "This session is managed by an external harness. Send messages from its session composer, which delivers them to the native harness; Bcode model execution is never used as a fallback".into(),
        ));
    }
    let receipt = client
        .submit_prompt(
            session_id,
            submission_id,
            text,
            match placement {
                PromptPlacementView::Steering => bcode_session_models::SubmissionPlacement::Steer,
                PromptPlacementView::FollowUp => {
                    bcode_session_models::SubmissionPlacement::FollowUp
                }
            },
            bcode_session_models::TurnAdmissionMetadata {
                execution,
                ..Default::default()
            },
        )
        .await?;
    Ok(SessionViewActionOutcome::SubmissionAccepted {
        session_id,
        receipt,
    })
}

async fn execute_invoke_skill(
    client: &BcodeClient,
    session_id: SessionId,
    skill_id: String,
    arguments: String,
    display_text: String,
    execution: bcode_session_models::TurnExecutionOptions,
) -> Result<SessionViewActionOutcome, ClientError> {
    let acceptance = client
        .invoke_skill_with_execution(
            session_id,
            SkillId::new(skill_id),
            arguments,
            display_text,
            execution,
        )
        .await?;
    Ok(message_accepted_outcome(session_id, acceptance))
}

async fn execute_cancel_turn(
    client: &BcodeClient,
    session_id: SessionId,
    clear_queue: bool,
) -> Result<SessionViewActionOutcome, ClientError> {
    Ok(SessionViewActionOutcome::Cancelled {
        cancelled: client
            .cancel_session_turn_with_options(session_id, clear_queue)
            .await?,
    })
}

async fn execute_resolve_permission(
    client: &BcodeClient,
    permission_id: String,
    approved: bool,
    remember: bool,
    remember_scope: Option<bcode_session_models::PermissionRememberScope>,
) -> Result<SessionViewActionOutcome, ClientError> {
    Ok(SessionViewActionOutcome::PermissionResolved {
        resolved: client
            .resolve_permission_choice(permission_id, approved, remember, remember_scope)
            .await?,
    })
}

fn message_accepted_outcome(
    session_id: SessionId,
    acceptance: MessageAcceptance,
) -> SessionViewActionOutcome {
    SessionViewActionOutcome::MessageAccepted {
        session_id,
        queued: acceptance.queued,
        queue_position: acceptance
            .queue_position
            .and_then(|position| usize::try_from(position).ok()),
        disposition: acceptance.disposition,
    }
}

fn composer_draft_scope(value: ComposerDraftViewScope) -> ComposerDraftScope {
    match value {
        ComposerDraftViewScope::Session { session_id } => {
            ComposerDraftScope::Session { session_id }
        }
        ComposerDraftViewScope::DraftSession {
            launch_working_directory,
        } => ComposerDraftScope::DraftSession {
            launch_working_directory,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use bcode_session_view_models::MessageAcceptanceDispositionView;

    #[test]
    fn draft_scope_preserves_domain_identity_and_distinct_wire_formats() {
        let session_id = SessionId::new();
        for (view, domain, wire_name) in [
            (
                ComposerDraftViewScope::Session { session_id },
                ComposerDraftScope::Session { session_id },
                "session",
            ),
            (
                ComposerDraftViewScope::DraftSession {
                    launch_working_directory: "/workspace/project with spaces".into(),
                },
                ComposerDraftScope::DraftSession {
                    launch_working_directory: "/workspace/project with spaces".into(),
                },
                "draft_session",
            ),
        ] {
            assert_eq!(composer_draft_scope(view.clone()), domain);
            let view_json = serde_json::to_value(&view).expect("view encoding");
            let domain_json = serde_json::to_value(&domain).expect("domain encoding");
            assert_eq!(view_json["type"], wire_name);
            assert_eq!(domain_json.as_object().unwrap().len(), 1);
            assert!(domain_json.get(wire_name).is_some());
            assert_eq!(
                serde_json::from_value::<ComposerDraftViewScope>(view_json).unwrap(),
                view
            );
            assert_eq!(
                serde_json::from_value::<ComposerDraftScope>(domain_json).unwrap(),
                domain
            );
        }
        assert!(
            serde_json::from_value::<ComposerDraftViewScope>(serde_json::json!({
                "type": "future_scope"
            }))
            .is_err()
        );
        assert!(
            serde_json::from_value::<ComposerDraftScope>(serde_json::json!({
                "future_scope": {}
            }))
            .is_err()
        );
    }

    #[test]
    fn message_acceptance_outcome_preserves_all_dispositions() {
        let session_id = SessionId::new();
        for (ipc, view) in [
            (
                bcode_session_models::MessageAcceptanceDisposition::AppliedSteering,
                MessageAcceptanceDispositionView::AppliedSteering,
            ),
            (
                bcode_session_models::MessageAcceptanceDisposition::QueuedFollowUp,
                MessageAcceptanceDispositionView::QueuedFollowUp,
            ),
            (
                bcode_session_models::MessageAcceptanceDisposition::QueuedTurn,
                MessageAcceptanceDispositionView::QueuedTurn,
            ),
            (
                bcode_session_models::MessageAcceptanceDisposition::StartedTurn,
                MessageAcceptanceDispositionView::StartedTurn,
            ),
        ] {
            assert!(matches!(
                message_accepted_outcome(
                    session_id,
                    MessageAcceptance {
                        queued: !matches!(
                            ipc,
                            bcode_session_models::MessageAcceptanceDisposition::StartedTurn
                                | bcode_session_models::MessageAcceptanceDisposition::AppliedSteering
                        ),
                        queue_position: None,
                        disposition: ipc,
                    },
                ),
                SessionViewActionOutcome::MessageAccepted { disposition, .. }
                    if disposition == view
            ));
        }
    }

    #[test]
    fn message_acceptance_outcome_preserves_queue_state() {
        let session_id = SessionId::new();
        assert_eq!(
            message_accepted_outcome(
                session_id,
                MessageAcceptance {
                    queued: true,
                    queue_position: Some(3),
                    disposition: bcode_session_models::MessageAcceptanceDisposition::QueuedFollowUp,
                },
            ),
            SessionViewActionOutcome::MessageAccepted {
                session_id,
                queued: true,
                queue_position: Some(3),
                disposition: MessageAcceptanceDispositionView::QueuedFollowUp,
            }
        );
    }
}

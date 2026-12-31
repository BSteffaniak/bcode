//! Queue and background-job observation invalidation shared by every renderer host.

/// Whether a canonical lifecycle event invalidates the independently loaded queue observation.
#[must_use]
pub const fn submission_queue_needs_refresh(kind: &bcode_session_models::SessionEventKind) -> bool {
    use bcode_session_models::SessionEventKind as Event;
    matches!(
        kind,
        Event::SubmissionAccepted { .. }
            | Event::SubmissionActivated { .. }
            | Event::SubmissionCancelled { .. }
            | Event::SubmissionPendingCancelled { .. }
            | Event::SubmissionRecoveryAuthorized { .. }
            | Event::SubmissionContextObserved { .. }
            | Event::WorkSubmissionChanged { .. }
            | Event::ModelTurnStarted { .. }
            | Event::ModelTurnFinished { .. }
    )
}

/// The submission whose stored record a renderer needs beside `kind`, because the event does not
/// say everything that is shown about it.
#[must_use]
pub fn submission_needing_record(
    kind: &bcode_session_models::SessionEventKind,
) -> Option<&bcode_session_models::SubmissionId> {
    use bcode_session_models::{SessionEventKind as Event, WorkSubmissionChange as Change};
    match kind {
        Event::SubmissionCancelled { submission_id }
        | Event::SubmissionPendingCancelled { submission_id, .. }
        | Event::SubmissionRecoveryAuthorized { submission_id, .. }
        | Event::SubmissionContextObserved { submission_id, .. } => Some(submission_id),
        Event::WorkSubmissionChanged {
            submission_id,
            change,
        } => match change.as_ref() {
            Change::Cancelled
            | Change::PendingCancelled { .. }
            | Change::RecoveryAuthorized { .. }
            | Change::ContextObserved { .. } => Some(submission_id),
            Change::Accepted { .. } | Change::Started | Change::Finished { .. } => None,
        },
        _ => None,
    }
}

/// Whether a canonical lifecycle event may have started or ended a background job, which is
/// listed independently.
#[must_use]
pub const fn background_jobs_need_refresh(kind: &bcode_session_models::SessionEventKind) -> bool {
    use bcode_session_models::SessionEventKind as Event;
    matches!(
        kind,
        Event::ToolInvocationResultRecorded { .. }
            | Event::SubmissionAccepted { .. }
            | Event::WorkSubmissionChanged { .. }
            | Event::ModelTurnFinished { .. }
    )
}

#[cfg(test)]
mod tests {
    use bcode_session_models::{
        ClientId, PromptSubmission, SessionEventKind, SessionId, SubmissionContextIssue,
        SubmissionId, SubmissionPlacement, SubmissionTarget, SubmissionWork, TurnAdmissionMetadata,
        TurnId, WorkSubmissionChange as Change, WorkSubmissionOutcome,
    };

    fn work_submission(work: SubmissionWork) -> PromptSubmission {
        PromptSubmission {
            id: SubmissionId("work".to_owned()),
            client_id: ClientId::new(),
            text: "/work".to_owned(),
            admission: TurnAdmissionMetadata::default(),
            requested_placement: SubmissionPlacement::FollowUp,
            target: SubmissionTarget::OwnTurn {
                turn_id: TurnId::from_accepted_event(SessionId::new(), 1),
            },
            execution_descriptor: None,
            redirected_from: None,
            steering_refusal: None,
            work: Some(Box::new(work)),
        }
    }

    #[test]
    fn background_jobs_refresh_on_queued_skill_and_compaction_changes() {
        let id = SubmissionId("work".to_owned());
        let skill = work_submission(SubmissionWork::Skill {
            skill_id: bcode_skill_models::SkillId::new("review"),
            arguments: String::new(),
            source: None,
        });
        let compaction = work_submission(SubmissionWork::Compaction);
        for change in [
            Change::Accepted {
                submission: Box::new(skill),
            },
            Change::Accepted {
                submission: Box::new(compaction),
            },
            Change::Started,
            Change::Finished {
                outcome: WorkSubmissionOutcome::Ended,
            },
            Change::Cancelled,
            Change::PendingCancelled {
                expected_accepted_sequence: 1,
                operation_id: "cancel".to_owned(),
            },
            Change::ContextObserved {
                issue: SubmissionContextIssue::Unavailable,
            },
        ] {
            let kind = SessionEventKind::WorkSubmissionChanged {
                submission_id: id.clone(),
                change: Box::new(change),
            };
            assert!(super::background_jobs_need_refresh(&kind), "{kind:?}");
        }
        assert!(super::background_jobs_need_refresh(
            &SessionEventKind::SubmissionAccepted {
                submission: work_submission(SubmissionWork::Compaction),
            }
        ));
        assert!(!super::background_jobs_need_refresh(
            &SessionEventKind::SystemMessage {
                text: "unrelated".to_owned(),
            }
        ));
    }

    #[test]
    fn queued_work_needs_its_record_where_a_message_does() {
        let id = SubmissionId("work".to_owned());
        for (change, needed) in [
            (Change::Cancelled, true),
            (
                Change::PendingCancelled {
                    expected_accepted_sequence: 1,
                    operation_id: "cancel".to_owned(),
                },
                true,
            ),
            (
                Change::ContextObserved {
                    issue: SubmissionContextIssue::Unavailable,
                },
                true,
            ),
            // The queued item goes away; what the work does has events of its own.
            (Change::Started, false),
            (
                Change::Finished {
                    outcome: WorkSubmissionOutcome::Ended,
                },
                false,
            ),
        ] {
            let kind = SessionEventKind::WorkSubmissionChanged {
                submission_id: id.clone(),
                change: Box::new(change),
            };
            assert_eq!(
                super::submission_needing_record(&kind),
                needed.then_some(&id)
            );
        }
    }
}
